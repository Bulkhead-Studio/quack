// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Resolve exact, declared media and timer requests, local lookups and verified receipts
//! inside an existing delegation. Nothing executes here. The dispatcher still
//! checks permissions, availability, ownership and interruption before acting.

pub(super) mod timer;

use super::{BrainFunctionCall, BrainStepOutput, RECOVERY_BRAIN_NOTE, normalize_utterance_key};
use crate::voice::spoken::final_sound;
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Language {
    English,
    Hebrew,
    Russian,
}

impl Language {
    fn select(self, options: [&'static str; 3]) -> &'static str {
        options[match self {
            Self::English => 0,
            Self::Hebrew => 1,
            Self::Russian => 2,
        }]
    }

    fn reply_language(self, data: &Value) -> Option<Self> {
        match data.get("reply_lang") {
            None => Some(self),
            Some(tag) => match tag.as_str()? {
                "en" => Some(Self::English),
                "he" => Some(Self::Hebrew),
                "ru" => Some(Self::Russian),
                _ => None,
            },
        }
    }
}

fn user_text(item: &Value) -> Option<&str> {
    if item["role"] != "user" {
        return None;
    }
    let [content] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    (content["type"] == "input_text").then(|| content["text"].as_str())?
}

fn strip_polite_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    let lower = trimmed.to_lowercase();
    if lower.len() != trimmed.len() {
        return trimmed;
    }
    [
        "please, ",
        "please ",
        "בבקשה, ",
        "בבקשה ",
        "пожалуйста, ",
        "пожалуйста ",
    ]
    .iter()
    .find_map(|p| {
        lower
            .starts_with(p)
            .then(|| trimmed.get(p.len()..))
            .flatten()
    })
    .unwrap_or(trimmed)
    .trim_start()
}

/// A leading verb and an entire title/performer pair are both required.
/// Leave requests with extra commands, qualifiers or routing to the model.
fn recording(request: &str) -> Option<Value> {
    if request.contains(['?', ';', '\n', ':', '/', '"', '“', '”', '«', '»']) {
        return None;
    }
    let intent = crate::music_cache::extract_play_intent(request)
        .or_else(|| crate::music_cache::extract_play_intent(strip_polite_prefix(request)))?;
    // Guard English phrasal "play with ..." (e.g. activities/objects, not a song title).
    if intent.query.to_lowercase().starts_with("with ") {
        return None;
    }
    let (title, link, artist) = crate::music::requested_pair(&intent.query)?;
    // An explicit request for "the song" with two complete credits
    // in the local script is a literal catalogue request. A bare phonetic
    // pair or a mixed-script pair still needs canonical spelling first.
    let script = crate::classify_transcript_script(&format!("{title} {artist}"));
    let local = match script {
        crate::TranscriptClass::He => request
            .split_whitespace()
            .any(|w| matches!(w, "השיר" | "שיר")),
        crate::TranscriptClass::Ru => request
            .split_whitespace()
            .any(|w| matches!(w, "песню" | "песни")),
        _ => false,
    };
    if script != crate::TranscriptClass::En && !local {
        return None;
    }
    let query = format!("{title}{link}{artist}");
    if query.contains([',', '.', '!', '(', ')', '[', ']']) || query.split_whitespace().count() > 12
    {
        return None;
    }
    let key = normalize_utterance_key(&query);
    if key.split_whitespace().any(|word| {
        matches!(
            word,
            "then"
                | "and"
                | "also"
                | "instead"
                | "not"
                | "no"
                | "without"
                | "except"
                | "from"
                | "play"
                | "on"
                | "in"
                | "for"
                | "cover"
                | "karaoke"
                | "sound"
                | "sounds"
                | "volume"
                | "playlist"
                | "podcast"
                | "podcasts"
                | "audiobook"
                | "video"
                | "videos"
                | "timer"
                | "timers"
                | "alarm"
                | "alarms"
                | "youtube"
                | "spotify"
                | "ואז"
                | "וגם"
                | "אבל"
                | "לא"
                | "בלי"
                | "במקום"
                | "ותנגן"
                | "ותפעיל"
                | "שירים"
                | "סרטון"
                | "קאבר"
                | "и"
                | "или"
                | "не"
                | "без"
                | "а"
                | "потом"
                | "кавер"
                | "видео"
                | "на"
                | "для"
        )
    }) {
        return None;
    }
    let mut args = json!({"action":"play","query":query});
    if let Some(provider) = intent.provider_hint {
        args["provider"] = json!(provider);
    }
    Some(args)
}

pub(super) fn exact_media(request: &str) -> bool {
    crate::voice::spoken::transport(request).is_some() || recording(request).is_some()
}

/// A verified device action can finish before its ASR. Only an independently
/// streamed playback request may replace a cumulative final, and the two
/// streams must account for every word in that final.
#[derive(Default)]
pub(super) struct PlaybackBoundary(Option<(std::time::Instant, String)>);

impl PlaybackBoundary {
    pub fn settle(&mut self, calls: &[(String, String, Value)], asr: &str) -> bool {
        self.0 = None;
        let [(_, name, result)] = calls else {
            return false;
        };
        if !matches!(
            name.as_str(),
            "music" | "music.play" | "music.control" | "media_stop" | "media.stop"
        ) || result["ok"] == false
            || result.get("error").is_some_and(|x| !x.is_null())
            || result["superseded"] == true
            || result["deduplicated"] == true
            || !crate::voice::is_silent_tool_response_payload(result)
            || (result["ok"] != true
                && !matches!(
                    result["status"].as_str(),
                    Some("playing" | "applied" | "paused" | "resumed" | "stopped" | "started")
                ))
        {
            return false;
        }
        self.remember(asr);
        true
    }

    pub fn remember(&mut self, asr: &str) {
        self.0 = (asr.len() <= 512 && asr.split_whitespace().count() >= 2)
            .then(|| (std::time::Instant::now(), asr.to_owned()));
    }

    pub fn current(&self, cumulative: &str, stream: &str) -> Option<String> {
        let (at, previous) = self.0.as_ref()?;
        if at.elapsed() > std::time::Duration::from_secs(12)
            || cumulative.len() > 1024
            || stream.len() > 512
            || cumulative.contains(['?', '"', '“', '”', '«', '»', ';'])
        {
            return None;
        }
        let full = normalize_utterance_key(cumulative);
        let rest = full.strip_prefix(previous)?.strip_prefix(' ')?;
        let stream = stream.trim();
        if rest != normalize_utterance_key(stream) {
            return None;
        }
        let sound =
            !cumulative.contains(['\'', '‘', '’', '„', '‹', '›']) && final_sound(stream).is_some();
        (sound || exact_media(stream)).then(|| stream.to_owned())
    }
}

fn media_call(request: &str, key: &str, tools: &[Value]) -> Option<(&'static str, Value)> {
    let command_safe = !request.contains(['?', ';', '\n', ':', '/', '"', '“', '”', '«', '»']);
    let (name, args) = match key {
        _ if let Some(control) = crate::voice::spoken::transport(request) => control.call(),
        "that s all goodbye"
        | "goodbye"
        | "bye"
        | "זהו להתראות"
        | "להתראות"
        | "всё до свидания"
        | "все до свидания"
        | "до свидания"
            if command_safe =>
        {
            ("conversation_end", json!({"reason":"done"}))
        }
        _ if let Some(args) = final_sound(request) => ("sounds", args),
        _ => ("music", recording(request)?),
    };
    let tool = tools.iter().find(|t| t["name"] == name)?;
    let properties = tool["parameters"]["properties"].as_object()?;
    for (field, value) in args.as_object()? {
        let schema = properties.get(field)?;
        if schema["type"] != "string"
            || schema["enum"]
                .as_array()
                .is_some_and(|v| !v.contains(value))
        {
            return None;
        }
    }
    Some((name, args))
}

fn simple_lookup(key: &str) -> Option<(&'static str, Language)> {
    let key = ["actually ", "and ", "please ", "רגע ", "подожди ", "а "]
        .iter()
        .find_map(|s| key.strip_prefix(*s))
        .unwrap_or(key);
    let key = key.strip_suffix(" please").unwrap_or(key);
    use Language::*;
    Some(match key {
        "what time is it"
        | "what time is it now"
        | "what s the time"
        | "tell me the time"
        | "what is the time"
        | "what s the time now"
        | "what is the current time"
        | "what time is it right now"
        | "tell me what time it is" => ("clock_now", English),
        "מה השעה" | "מה השעה עכשיו" | "תגיד לי מה השעה" | "כמה השעה" => {
            ("clock_now", Hebrew)
        }
        "который час"
        | "сколько времени"
        | "сколько сейчас времени"
        | "который сейчас час"
        | "скажи сколько времени"
        | "сколько время" => ("clock_now", Russian),
        "what s the temperature"
        | "what is the temperature"
        | "what s the temperature outside"
        | "what is the temperature outside"
        | "how warm is it outside"
        | "how hot is it outside"
        | "how cold is it outside"
        | "what s the current temperature" => ("weather", English),
        "מה הטמפרטורה בחוץ"
        | "מה הטמפרטורה"
        | "כמה מעלות"
        | "כמה מעלות עכשיו"
        | "כמה מעלות בחוץ"
        | "וכמה מעלות בחוץ" => ("weather", Hebrew),
        "сколько градусов на улице"
        | "сколько градусов сейчас"
        | "сколько сейчас градусов"
        | "какая температура на улице"
        | "сколько градусов" => ("weather", Russian),
        _ => return None,
    })
}

fn format_clock(data: &Value, language: Language) -> Option<String> {
    let (hour, minute) = data["time_24h"].as_str()?.split_once(':')?;
    if hour.len() != 2
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|b| b.is_ascii_digit())
        || hour.parse::<u8>().ok()? > 23
        || minute.parse::<u8>().ok()? > 59
    {
        return None;
    }
    let prefix = language.select(["It's", "השעה", "Сейчас"]);
    Some(format!("{prefix} {}:{minute}.", hour.parse::<u8>().ok()?))
}

fn format_temperature(data: &Value, language: Language) -> Option<String> {
    if data["available"] != true || data["is_home"] != true {
        return None;
    }
    let temperature = data["temperature"].as_f64()?;
    if !(-150.0..=180.0).contains(&temperature) {
        return None;
    }
    let unit = match data["unit"].as_str()? {
        "°C" => "°C",
        "°F" => "°F",
        _ => return None,
    };
    let prefix = language.select(["It's", "בחוץ", "На улице"]);
    Some(format!("{prefix} {}{unit}.", temperature.round() as i32))
}

pub(super) fn local_step(input: &[Value], tools: &[Value]) -> Option<BrainStepOutput> {
    let (messages, receipt) = match input {
        [prefix @ .., call, output]
            if call["type"] == "function_call"
                && output["type"] == "function_call_output"
                && call["call_id"].as_str().is_some_and(|s| !s.is_empty())
                && call["call_id"] == output["call_id"] =>
        {
            (prefix, Some((call, output)))
        }
        _ => (input, None),
    };
    let (last, before) = messages.split_last()?;
    let mut request = user_text(last)?;
    if request == RECOVERY_BRAIN_NOTE {
        request = user_text(before.last()?)?;
    }
    let key = normalize_utterance_key(request);
    let declared = |name: &str| tools.iter().any(|t| t["name"] == name);
    if let Some((call, output)) = receipt {
        let name = call["name"].as_str()?;
        if !declared(name) {
            return None;
        }
        let data: Value = serde_json::from_str(output["output"].as_str()?).ok()?;
        if data.get("ok").is_some_and(|ok| ok != true)
            || data.get("error").is_some()
            || data.get("status").is_some()
            || crate::voice::is_silent_tool_response_payload(&data)
        {
            return None;
        }
        let args: Value = serde_json::from_str(call["arguments"].as_str()?).ok()?;
        let text = if name == "timer" {
            timer::set_ack(request, &args, &data)?
        } else {
            let (tool, lang) = simple_lookup(&key)?;
            if name != tool {
                return None;
            }
            let language = lang.reply_language(&data)?;
            match tool {
                "clock_now" if args == json!({}) => format_clock(&data, language)?,
                "weather" if args == json!({"action":"get"}) => {
                    format_temperature(&data, language)?
                }
                _ => return None,
            }
        };
        return Some(BrainStepOutput {
            spoken_text: text,
            ..Default::default()
        });
    }
    let (name, arguments) = if let Some((name, _)) = simple_lookup(&key) {
        if !declared(name) {
            return None;
        }
        (
            name,
            if name == "weather" {
                json!({"action":"get"})
            } else {
                json!({})
            },
        )
    } else {
        media_call(request, &key, tools)?
    };
    Some(single_call(name, arguments))
}

fn single_call(name: &str, arguments: Value) -> BrainStepOutput {
    BrainStepOutput {
        function_calls: vec![BrainFunctionCall {
            call_id: format!("local_{}", uuid::Uuid::new_v4().simple()),
            name: name.into(),
            raw_arguments: arguments.to_string(),
            arguments,
        }],
        ..Default::default()
    }
}

/// Only the pump owns timer identity and handles receipts. The asynchronous
/// first step can wait for final speech, but cannot change session state.
pub(super) struct TimerHandoff {
    pub turn: Option<timer::Turn>,
    pending: Option<tokio::sync::oneshot::Sender<BrainStepOutput>>,
}

pub(super) struct FirstStep {
    native_or_final: Option<BrainStepOutput>,
    revision: Option<tokio::sync::oneshot::Receiver<BrainStepOutput>>,
}

impl TimerHandoff {
    pub fn begin(
        focus: &mut timer::Focus,
        tools: &[Value],
        admitted: Option<&str>,
    ) -> (Self, FirstStep) {
        let turn = admitted.and_then(|request| focus.delegate(request, tools));
        let native_or_final = turn.as_ref().map(|t| t.step.clone());
        (
            Self {
                turn,
                pending: None,
            },
            FirstStep {
                native_or_final,
                revision: None,
            },
        )
    }

    pub fn native(
        focus: &mut timer::Focus,
        tools: &[Value],
        request: &str,
        explicit_request: bool,
        input: &super::PendingUserTranscript,
    ) -> (Self, FirstStep) {
        let admitted = (explicit_request || input.explicit_final).then_some(request);
        let (mut handoff, mut first) = Self::begin(focus, tools, admitted);
        if input.streaming() && timer::is_command(request) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            handoff.pending = Some(tx);
            first.revision = Some(rx);
        }
        (handoff, first)
    }

    pub fn active(&self) -> bool {
        self.turn.is_some() || self.pending.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    pub fn accept_final(&mut self, focus: &mut timer::Focus, tools: &[Value], text: &str) {
        let Some(tx) = self.pending.take() else {
            return;
        };
        // A matching final releases the native proposal by dropping its sender.
        // An ID-only handoff needs affirmative final words to supply a proposal.
        if self.turn.is_none()
            && !tx.is_closed()
            && let Some(turn) = focus.delegate(text, tools)
            && tx.send(turn.step.clone()).is_ok()
        {
            self.turn = Some(turn);
        }
    }
}

/// Only the immediately preceding successful presentation can authorize a
/// short repeat. A new topic, interruption, timeout or attempted handoff
/// consumes this evidence. Never infer a subject from conversation history.
#[derive(Default)]
pub(super) struct SoundFocus {
    since: Option<std::time::Instant>,
    // Only a canonical built-in matched from the last playback receipt.
    subject: Option<&'static str>,
}

fn followup(text: &str, subject: Option<&str>) -> Option<(&'static str, &'static str)> {
    if text.len() > 128 || text.contains(['?', '"', '“', '”', '«', '»']) {
        return None;
    }
    let key = normalize_utterance_key(text);
    Some(match key.as_str() {
        "again" | "again please" | "play it again" | "one more time" | "replay that sound" => {
            ("replay", "en")
        }
        "עוד פעם" | "עוד פעם בבקשה" | "שוב" | "תשמיע שוב" => {
            ("replay", "he")
        }
        "ещё раз" | "еще раз" | "ещё раз пожалуйста" | "еще раз пожалуйста" | "повтори" => {
            ("replay", "ru")
        }
        "a different one" | "a different version" | "try a different one" => ("different", "en"),
        "אחד אחר" | "גרסה אחרת" => ("different", "he"),
        "другой вариант" | "другую версию" => ("different", "ru"),
        _ => {
            // "Same animal" constrains a new recording to the confirmed
            // subject. A changed noun needs ordinary resolution.
            let parts: Vec<_> = key.split_whitespace().collect();
            let (noun, lang) = match parts.as_slice() {
                ["the", "same", noun, rest @ ..] | ["same", noun, rest @ ..]
                    if matches!(
                        rest,
                        ["but", "a", "different", "recording" | "take" | "version"]
                            | ["a", "different", "recording" | "take" | "version"]
                            | ["different", "recording" | "take" | "version"]
                    ) =>
                {
                    (*noun, "en")
                }
                ["אותו" | "אותה", noun, rest @ ..]
                    if matches!(
                        rest,
                        ["אבל", "הקלטה" | "גרסה", "אחרת"]
                            | ["הקלטה" | "גרסה", "אחרת"]
                            | ["אבל", "צליל", "אחר"]
                    ) =>
                {
                    (*noun, "he")
                }
                ["та" | "тот" | "то", "же", noun, rest @ ..]
                    if matches!(
                        rest,
                        ["но", "другая", "запись" | "версия"]
                            | ["другая", "запись" | "версия"]
                            | ["но", "другой", "звук"]
                    ) =>
                {
                    (*noun, "ru")
                }
                _ => return None,
            };
            if crate::sounds_pipeline::builtin_sound_subject(noun)? != subject? {
                return None;
            }
            ("different", lang)
        }
    })
}

impl SoundFocus {
    pub fn confirmed(&mut self, presentation: &Value) {
        self.since = Some(std::time::Instant::now());
        self.subject = presentation["pack_id"]
            .as_str()
            .or_else(|| presentation["subject"].as_str())
            .and_then(crate::sounds_pipeline::builtin_sound_subject);
    }

    pub fn observe(&mut self, request: &str) {
        if self.since.is_some() && !request.is_empty() && followup(request, self.subject).is_none()
        {
            *self = Self::default();
        }
    }

    fn take(&mut self, request: Option<&str>, tools: &[Value]) -> Option<BrainStepOutput> {
        let focus = std::mem::take(self);
        if focus.since?.elapsed() >= super::SOUND_FOLLOWUP_WINDOW {
            return None;
        }
        let (action, lang) = followup(request?, focus.subject)?;
        let schema = &tools
            .iter()
            .find(|t| t["name"] == "sounds" && t["type"] == "function")?["parameters"];
        let permits = |name: &str, value: &str| {
            schema["properties"][name]["enum"]
                .as_array()
                .is_some_and(|list| list.iter().any(|x| x == value))
        };
        if !permits("action", action)
            || !permits("lang", lang)
            || !schema["required"]
                .as_array()?
                .iter()
                .all(|k| k == "action" || k == "lang")
        {
            return None;
        }
        Some(single_call("sounds", json!({"action":action, "lang":lang})))
    }
}

impl FirstStep {
    pub fn with_sound(
        mut self,
        focus: &mut SoundFocus,
        admitted: Option<&str>,
        tools: &[Value],
    ) -> Self {
        let candidate = focus.take(admitted, tools);
        if self.native_or_final.is_none() && self.revision.is_none() {
            self.native_or_final = candidate;
        }
        self
    }

    pub async fn run(
        self,
        client: &super::CodexResponsesClient,
        input: &[Value],
    ) -> Result<BrainStepOutput, super::CodexLiveError> {
        let mut local = self.native_or_final;
        if let Some(rx) = self.revision {
            let wait = std::time::Duration::from_millis(crate::voice::spoken::REVISION_WAIT_MS);
            if let Ok(Ok(final_step)) = tokio::time::timeout(wait, rx).await {
                local = Some(final_step);
            }
        }
        if let Some(step) = local {
            let sound = step.function_calls.iter().any(|call| call.name == "sounds");
            let event = if sound {
                "codex_sound_followup_delegated"
            } else {
                "codex_countdown_delegated"
            };
            log::info!(event = event, clarification = step.function_calls.is_empty();
                "Resolved a verified request inside the current delegation");
            return Ok(step);
        }
        client.run_step(input).await
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    fn message(text: &str) -> Value {
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
    }

    #[test]
    fn fast_sound_followups_need_recent_success_and_a_complete_supported_request() {
        let dir = tempfile::tempdir().unwrap();
        let (_, defs) = build_prod_facade_spike_config(dir.path()).unwrap();
        let tools = to_responses_tools(&defs);
        let mut focus = super::SoundFocus::default();
        for (request, lang, action) in [
            ("Again, please.", "en", "replay"),
            ("עוד פעם", "he", "replay"),
            ("Ещё раз.", "ru", "replay"),
            ("A different one", "en", "different"),
            ("אחד אחר", "he", "different"),
            ("Другой вариант", "ru", "different"),
            ("The same cat, but a different take.", "en", "different"),
            ("אותו חתול אבל גרסה אחרת", "he", "different"),
            ("Та же кошка, но другая запись.", "ru", "different"),
        ] {
            assert!(focus.take(Some(request), &tools).is_none());
            focus.confirmed(&json!({"pack_id":"cat"}));
            focus.observe(request);
            let step = focus.take(Some(request), &tools).unwrap();
            assert_eq!(step.function_calls.len(), 1);
            let call = &step.function_calls[0];
            assert_eq!(call.name, "sounds");
            assert_eq!(call.arguments, json!({"action":action,"lang":lang}));
            assert!(focus.take(Some(request), &tools).is_none());
        }
        for request in [
            "again?",
            "not again",
            "play it again but quieter",
            "what time is it",
            "עוד פעם לא",
            "повтори вопрос",
            "The same dog, a different recording.",
            "אותו ברווז, הקלטה אחרת",
            "Та же утка но другая запись",
            "The same cat, a different album.",
            "The same cat, a different recording and set a timer.",
        ] {
            focus.confirmed(&json!({"pack_id":"cat"}));
            focus.observe(request);
            assert!(focus.take(Some("again"), &tools).is_none());
        }
        focus.confirmed(&json!({"pack_id":"cat"}));
        assert!(focus.take(None, &tools).is_none());
        focus.confirmed(&json!({"pack_id":"cat"}));
        assert!(focus.take(Some("again"), &[]).is_none());
        focus.since = Some(std::time::Instant::now() - SOUND_FOLLOWUP_WINDOW);
        assert!(focus.take(Some("again"), &tools).is_none());
    }

    #[test]
    fn a_complete_media_request_needs_one_real_facade_call_and_no_reasoning_round() {
        let fixture = tempfile::tempdir().unwrap();
        let (prompt, definitions) = build_prod_facade_spike_config(fixture.path()).unwrap();
        let tools = to_responses_tools(&definitions);
        let sound = tools.iter().find(|t| t["name"] == "sounds").unwrap();
        assert_eq!(
            sound["parameters"]["properties"]["lang"]["enum"],
            json!(["en", "he", "ru"])
        );
        assert!(prompt.contains("(en, he, ru)"));
        for (request, seconds) in [
            ("Start a seven minute timer.", 420),
            ("הפעל טיימר לחמש דקות", 300),
            ("Поставь таймер на три минуты", 180),
        ] {
            let mut focus = super::timer::Focus::default();
            let step = focus.delegate(request, &tools).unwrap().step;
            assert!(step.spoken_text.is_empty());
            assert_eq!(
                step.function_calls[0].arguments,
                json!({"action":"set","duration_secs":seconds})
            );
            assert!(focus.delegate(request, &[]).is_none());
            assert!(super::local_step(&[message(request)], &tools).is_none());
        }
        for (text, name, args) in [
            (
                "Play Northern Skies by Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies by Maple Grove"}),
            ),
            (
                "Включи Northern Skies группы Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies группы Maple Grove"}),
            ),
            (
                "Включи песню Northern Skies у группы Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies группы Maple Grove"}),
            ),
            (
                "Нет, включи оригинал Northern Skies у группы Maple Grove, без караоке.",
                "music",
                json!({"action":"play","query":"Northern Skies группы Maple Grove"}),
            ),
            (
                "תנגן את השיר Northern Skies של Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies של Maple Grove"}),
            ),
            (
                "Нет, включи оригинал Northern Skies группы Maple Grove, без караоке.",
                "music",
                json!({"action":"play","query":"Northern Skies группы Maple Grove"}),
            ),
            (
                "תנגן את השיר חלום של אור אביב.",
                "music",
                json!({"action":"play","query":"חלום של אור אביב"}),
            ),
            (
                "Включи песню Ручей группы Новый День.",
                "music",
                json!({"action":"play","query":"Ручей группы Новый День"}),
            ),
            ("Pause my music.", "music", json!({"action":"pause"})),
            ("תמשיך את המוזיקה", "music", json!({"action":"resume"})),
            ("Останови воспроизведение.", "media_stop", json!({})),
            (
                "What does a horse sound like?",
                "sounds",
                json!({"action":"play","subject":"horse","lang":"en"}),
            ),
            (
                "איזה צליל עושה צפרדע?",
                "sounds",
                json!({"action":"play","subject":"frog","lang":"he"}),
            ),
            (
                "Как говорит корова?",
                "sounds",
                json!({"action":"play","subject":"cow","lang":"ru"}),
            ),
            (
                "Play a cat sound, sorry, a horse sound.",
                "sounds",
                json!({"action":"play","subject":"horse","lang":"en"}),
            ),
            (
                "תשמיע קול של חתול, סליחה, של כלב.",
                "sounds",
                json!({"action":"play","subject":"dog","lang":"he"}),
            ),
            (
                "Включи звук кошки, нет, лучше собаки.",
                "sounds",
                json!({"action":"play","subject":"dog","lang":"ru"}),
            ),
            (
                "That's all, goodbye.",
                "conversation_end",
                json!({"reason":"done"}),
            ),
        ] {
            let input = [message(text)];
            let step = super::local_step(&input, &tools).unwrap_or_else(|| panic!("missed {text}"));
            assert!(step.spoken_text.is_empty());
            assert_eq!(step.function_calls.len(), 1);
            let call = &step.function_calls[0];
            assert_eq!(call.name, name);
            assert_eq!(call.arguments, args);
            assert!(
                crate::voice_facade::resolve_voice_facade_call(&call.name, call.arguments.clone())
                    .is_ok()
            );
            assert!(super::local_step(&input, &[]).is_none());
        }
        for text in [
            "Don't pause my music",
            "Нет, включи оригинал Ручей группы Новый День, без караоке.",
            "תנגן את נורת'רן סקייז של מייפל גרוב",
            "Включи Нортерн Скайз группы Мейпл Гроув.",
            "Включи Северный Ветер группы Green River",
            "תנגן את Blue Sky של הנהר הירוק",
            "Play Northern Свет by Maple Grove",
            "Play something by Twin Mountains",
            "Play rain",
            "Play Paper by Pine and set a timer",
            "Play music by an artist on the bedroom speaker",
            "When I say pause the music, what do you do?",
            "Play a cover of Paper by Pine",
            "I think I'll play Paper by Pine",
            "Play Paper by Pine, no, play Snow by Lake",
            "Play Paper by Pine without the drums",
            "Tell me a joke about a dog sound",
            "What does a horse sound like in a cave?",
            "Play a cat sound, sorry, a dog sound in a cave.",
            "Play a cat sound and a dog sound.",
            "Play a cat sound, sorry, don't play a dog sound.",
            "When I say play a cat sound, sorry, a dog sound, say rainbow.",
            "“Play a cat sound, sorry, a dog sound.”",
            "'Play a cat sound, sorry, a dog sound.'",
            "‘תשמיע קול של חתול, סליחה, של כלב’",
            "‘Включи звук кошки, нет, лучше собаки.’",
            "תשמיע קול של חתול, סליחה, של כלב ושל צפרדע.",
            "תשמיע קול של חתול, לא של כלב.",
            "Включи звук кошки, нет, лучше поставь таймер.",
            "שיר של נחל",
            "תעצור את המוזיקה ותדליק אור",
            "Включи Ручей группы Весна и поставь таймер",
            "Again",
            "Можешь включить музыку?",
        ] {
            assert!(
                super::local_step(&[message(text)], &tools).is_none(),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn clock_replay_only_answers_verified_local_time_in_the_requested_language() {
        let client = CodexResponsesClient::new(
            "no-network".into(),
            "fixture".into(),
            "offline".into(),
            "test".into(),
            &[ToolDefinition::new("clock_now")],
        );
        for (request, expected) in [
            ("What time is it?", "It's 9:05."),
            ("מה השעה עכשיו?", "השעה 9:05."),
            ("Сколько сейчас времени?", "Сейчас 9:05."),
        ] {
            let mut input = vec![message(request), message(RECOVERY_BRAIN_NOTE)];
            let call = client
                .run_step(&input)
                .await
                .expect("local time must not call the network");
            assert!(call.spoken_text.is_empty());
            assert_eq!(call.function_calls.len(), 1);
            let fc = &call.function_calls[0];
            assert_eq!(fc.name, "clock_now");
            assert_eq!(fc.arguments, json!({}));
            input.push(json!({"type":"function_call","call_id":fc.call_id,"name":fc.name,"arguments":"{}"}));
            input.push(json!({"type":"function_call_output","call_id":fc.call_id,"output":r#"{"time_24h":"09:05"}"#}));
            let reply = client.run_step(&input).await.unwrap();
            assert_eq!(reply.spoken_text, expected);
            assert!(reply.function_calls.is_empty());
            for bad in [
                r#"{"ok":false,"time_24h":"09:05"}"#,
                r#"{"time_24h":"99:66"}"#,
                r#"{"time_24h":"09:05 extra"}"#,
                r#"{"error":"no time"}"#,
            ] {
                input.last_mut().unwrap()["output"] = json!(bad);
                assert!(client.run_step(&input).await.is_err());
            }
        }
        for question in [
            "What time is it in Paris?",
            "What time is it and what's the date?",
            "Don't tell me the time",
            "Сколько времени до утра?",
            "מה השעה בלונדון?",
            "Set a timer",
            "What time is my next alarm?",
            "",
        ] {
            assert!(client.run_step(&[message(question)]).await.is_err());
        }
        let no_clock = CodexResponsesClient::new(
            "no-network".into(),
            "fixture".into(),
            "offline".into(),
            "test".into(),
            &[],
        );
        assert!(
            no_clock
                .run_step(&[message("What time is it?")])
                .await
                .is_err()
        );
    }

    fn receipt(request: &str, name: &str, args: Value, data: Value) -> Vec<Value> {
        vec![
            message(request),
            json!({"type":"function_call","call_id":"fixture","name":name,"arguments":args.to_string()}),
            json!({"type":"function_call_output","call_id":"fixture","output":data.to_string()}),
        ]
    }

    #[test]
    fn only_matching_simple_temperature_readings_take_the_short_path() {
        let tools = [json!({"name":"weather"}), json!({"name":"clock_now"})];
        for (question, reply) in [
            ("How cold is it outside?", "It's -2°C."),
            ("כמה מעלות עכשיו?", "בחוץ -2°C."),
            ("Сколько сейчас градусов?", "На улице -2°C."),
        ] {
            let read = super::local_step(&[message(question)], &tools).unwrap();
            assert_eq!(read.function_calls.len(), 1);
            assert_eq!(read.function_calls[0].name, "weather");
            let args = &read.function_calls[0].arguments;
            assert_eq!(args, &json!({"action":"get"}));
            let data = json!({"temperature":-2.3,"unit":"°C","available":true,"is_home":true});
            let mut input = receipt(question, "weather", args.clone(), data.clone());
            assert_eq!(
                super::local_step(&input, &tools).unwrap().spoken_text,
                reply
            );
            input[2]["call_id"] = json!("stale");
            assert!(super::local_step(&input, &tools).is_none());
            for (key, value) in [
                ("available", json!(false)),
                ("temperature", json!("22")),
                ("unit", json!("K")),
                ("is_home", json!(false)),
                ("silent_ack", json!(true)),
                ("reply_lang", json!("other")),
                ("ok", json!(false)),
            ] {
                let mut wrong = data.clone();
                wrong[key] = value;
                assert!(
                    super::local_step(&receipt(question, "weather", args.clone(), wrong), &tools)
                        .is_none()
                );
            }
        }
        for other in [
            "How cold will it be?",
            "How warm is it in Paris?",
            "What's the temperature in here?",
            "Что с погодой завтра?",
            "מה הטמפרטורה במזגן?",
            "What time is it in London?",
        ] {
            assert!(super::local_step(&[message(other)], &tools).is_none());
        }
    }

    #[test]
    fn timer_acknowledgment_never_creates_a_timer_or_claims_an_unverified_duration() {
        let tools = [json!({"name":"timer"})];
        let args = json!({"action":"set","duration_secs":300});
        let data = json!({"timer":{"id":"mock","duration_secs":300}});
        for (request, language) in [
            (
                "Start a timer for five minutes.",
                crate::TranscriptClass::En,
            ),
            ("שים טיימר לחמש דקות.", crate::TranscriptClass::He),
            ("Установи таймер на пять минут.", crate::TranscriptClass::Ru),
        ] {
            assert!(super::local_step(&[message(request)], &tools).is_none());
            let input = receipt(request, "timer", args.clone(), data.clone());
            let response = super::local_step(&input, &tools).unwrap();
            assert_eq!(
                crate::classify_transcript_script(&response.spoken_text),
                language
            );
            assert!(response.spoken_text.contains('5') && response.function_calls.is_empty());
            assert!(super::local_step(&input, &[]).is_none());
            for failed in [
                json!({"timer":{"id":"old","duration_secs":10}}),
                json!({"ok":false}),
                json!({"error":"failed"}),
                json!({"timer":{"duration_secs":300}}),
            ] {
                assert!(
                    super::local_step(&receipt(request, "timer", args.clone(), failed), &tools)
                        .is_none()
                );
            }
        }
        for request in [
            "Set a timer for ten minutes",
            "Cancel the timer",
            "Set a timer for five minutes and another for two minutes",
            "Set a timer for five minutes and tell me a joke",
            "No, I meant 10 minutes",
        ] {
            assert!(
                super::local_step(
                    &receipt(request, "timer", args.clone(), data.clone()),
                    &tools
                )
                .is_none()
            );
        }
    }

    #[test]
    fn multilingual_transport_variations_stay_exact_and_reject_generic_play_or_quotes() {
        let fixture = tempfile::tempdir().unwrap();
        let (_, definitions) = build_prod_facade_spike_config(fixture.path()).unwrap();
        let tools = to_responses_tools(&definitions);
        for (text, name, args) in [
            (
                "Please pause the music.",
                "music",
                json!({"action":"pause"}),
            ),
            (
                "Pause the music playback.",
                "music",
                json!({"action":"pause"}),
            ),
            (
                "Pause the current music.",
                "music",
                json!({"action":"pause"}),
            ),
            (
                "Put the music on pause.",
                "music",
                json!({"action":"pause"}),
            ),
            (
                "Pause the music for a moment.",
                "music",
                json!({"action":"pause"}),
            ),
            ("Continue the music.", "music", json!({"action":"resume"})),
            ("Resume playback.", "music", json!({"action":"resume"})),
            ("Unpause the music.", "music", json!({"action":"resume"})),
            ("Stop the music.", "media_stop", json!({})),
            ("תשהה את המוזיקה.", "music", json!({"action":"pause"})),
            ("תעצור את המוזיקה לרגע.", "music", json!({"action":"pause"})),
            ("תמשיכי את המוזיקה.", "music", json!({"action":"resume"})),
            ("תמשיך לנגן.", "music", json!({"action":"resume"})),
            ("תפסיקי את הנגינה.", "media_stop", json!({})),
            ("תפסיק את המוסיקה.", "media_stop", json!({})),
            (
                "Поставь на паузу музыку.",
                "music",
                json!({"action":"pause"}),
            ),
            ("Продолжай музыку.", "music", json!({"action":"resume"})),
            (
                "Продолжи воспроизведение.",
                "music",
                json!({"action":"resume"}),
            ),
            ("Сними музыку с паузы.", "music", json!({"action":"resume"})),
            ("Останови музыку.", "media_stop", json!({})),
            ("Выключи музыку.", "media_stop", json!({})),
            (
                "Please play the original version of the song Northern Skies performed by Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies by Maple Grove"}),
            ),
            (
                "תנגן את הגרסה המקורית של השיר Northern Skies בביצוע של Maple Grove.",
                "music",
                json!({"action":"play","query":"Northern Skies בביצוע Maple Grove"}),
            ),
            (
                "Включи оригинал песни Northern Skies от группы Maple Grove, без кавера.",
                "music",
                json!({"action":"play","query":"Northern Skies группы Maple Grove"}),
            ),
            (
                "Play Wicked Game by Chris Isaak.",
                "music",
                json!({"action":"play","query":"Wicked Game by Chris Isaak"}),
            ),
        ] {
            let step = super::local_step(&[message(text)], &tools)
                .unwrap_or_else(|| panic!("missed {text}"));
            assert_eq!(step.function_calls.len(), 1, "{text}");
            assert_eq!(step.function_calls[0].name, name, "{text}");
            assert_eq!(step.function_calls[0].arguments, args, "{text}");
            assert!(
                crate::voice_facade::resolve_voice_facade_call(
                    &step.function_calls[0].name,
                    step.function_calls[0].arguments.clone(),
                )
                .is_ok(),
                "{text}"
            );
        }
        for rejected in [
            "Pause the music?",
            "\"Pause the music\"",
            "Goodbye?",
            "Play.",
            "Play music.",
            "Play the music.",
            "Keep playing.",
            "Play it again.",
            "Pause.",
            "Resume.",
            "Stop.",
            "Pause the timer.",
            "Resume the timer.",
            "Stop the timer.",
            "Don't pause the music.",
            "אל תעצור את המוזיקה",
            "Не ставь музыку на паузу.",
            "Play a game by myself.",
            "Play a podcast by Maple Grove.",
            "Play a story by Hans Andersen.",
            "Play tracks by Maple Grove.",
            "Play hits by Maple Grove.",
            "Play an album by Maple Grove.",
            "Play with matches by the stove.",
            "Play sounds by Nature.",
            "\"Play Northern Skies by Maple Grove\"",
        ] {
            assert!(
                super::local_step(&[message(rejected)], &tools).is_none(),
                "{rejected}"
            );
        }
    }
}

#[test]
fn cumulative_timer_and_sound_require_both_complete_streams() {
    let mut boundary = PlaybackBoundary::default();
    for (prior, fresh) in [
        (
            "תפעיל טיימר ל-3 דקות. לא, בעצם 4 דקות.",
            "תשמיע קול של חתול, סליחה, של כלב.",
        ),
        (
            "Set a timer for three minutes, no make it four minutes.",
            "Play a cat sound, sorry, a dog sound.",
        ),
        (
            "Поставь таймер на три минуты, нет, лучше на четыре минуты.",
            "Включи звук кошки, нет, лучше собаки.",
        ),
    ] {
        let merged = format!("{prior} {fresh}");
        boundary.remember(&normalize_utterance_key(prior));
        assert_eq!(boundary.current(&merged, fresh).as_deref(), Some(fresh));
        for changed in [
            format!("{prior} ‘{fresh}’"),
            format!("{prior} no {fresh}"),
            format!("{prior} {fresh} and another"),
            format!("{fresh} {prior}"),
            fresh.to_string(),
        ] {
            assert!(boundary.current(&changed, fresh).is_none());
        }
        for unrelated in [prior, "", "Play a cat sound.", &merged] {
            assert!(boundary.current(&merged, unrelated).is_none());
        }
        let setup = "When I say play a dog sound, say moon.";
        assert!(
            boundary
                .current(&format!("{prior} {setup}"), setup)
                .is_none()
        );
        boundary.remember("");
        assert!(boundary.current(&merged, fresh).is_none());
    }
}

#[test]
fn cumulative_transcripts_require_a_verified_action_and_an_agreeing_new_stream() {
    let mut boundary = PlaybackBoundary::default();
    let prior = "play green sea by red hill";
    let merged = "Play Green Sea by Red Hill. Pause the music.";
    for rejected in [
        json!({"ok":false,"silent_ack":true}),
        json!({"superseded":true,"ok":true}),
        json!({"ok":true,"error":"no_match","silent_ack":true}),
    ] {
        assert!(!boundary.settle(&[("a".into(), "music".into(), rejected)], prior));
        assert!(boundary.current(merged, "Pause the music").is_none());
    }
    assert!(boundary.settle(
        &[(
            "a".into(),
            "music".into(),
            json!({"ok":true,"silent_ack":true})
        )],
        prior
    ));
    assert_eq!(
        boundary.current(merged, "Pause the music.").as_deref(),
        Some("Pause the music.")
    );
    for fragment in [
        "",
        "Play",
        "Resume the music",
        "Pause the music?",
        "I said pause the music",
    ] {
        assert!(boundary.current(merged, fragment).is_none());
    }
    assert!(
        boundary
            .current(
                "Play Green Sea by Red Hill. Don't pause the music.",
                "Pause the music"
            )
            .is_none()
    );
    assert!(
        boundary
            .current("Play Green Sea by Red Hill.", prior)
            .is_none()
    );
    assert!(
        boundary
            .current(
                "Play Green Sea by Red Hill. Play Green Sea by Red Hill.",
                prior
            )
            .is_some()
    );
    boundary.0.as_mut().unwrap().0 -= std::time::Duration::from_secs(13);
    assert!(boundary.current(merged, "Pause the music.").is_none());
}
