// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Resolve exact, declared media and timer requests, local lookups and verified receipts
//! inside an existing delegation. Nothing executes here. The dispatcher still
//! checks permissions, availability, ownership and interruption before acting.

pub(super) mod timer;

use super::{BrainFunctionCall, BrainStepOutput, RECOVERY_BRAIN_NOTE, normalize_utterance_key};
use crate::voice::lookup::{Language, Question};
use crate::voice::spoken::final_sound;
use serde_json::{Value, json};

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

/// A device receipt may precede final transcription. Retain the settled
/// prefix for one following request, even when its stream has already moved
/// into a native handoff. Never use a model paraphrase as proof of speech.
#[derive(Default)]
pub(super) struct SettledInput {
    previous: Option<(std::time::Instant, String)>,
    delegated: String,
}

impl SettledInput {
    pub fn handoff(&mut self, input: &super::PendingUserTranscript) {
        if self.previous.is_some()
            && self.delegated.is_empty()
            && input.streaming()
            && input.text.len() <= 512
        {
            self.delegated.clone_from(&input.text);
        } else {
            *self = Self::default();
        }
    }

    pub fn settle(&mut self, calls: &[(String, String, Value)], asr: &str) -> bool {
        *self = Self::default();
        let [(_, name, result)] = calls else {
            return false;
        };
        if !matches!(
            name.as_str(),
            "music"
                | "music.play"
                | "music.control"
                | "youtube"
                | "youtube.play"
                | "youtube.control"
                | "media_stop"
                | "media.stop"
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
        // Both requests can settle before the final reporting them together.
        // Keep the original prefix and its independently observed successor.
        if !self.delegated.is_empty() && normalize_utterance_key(&self.delegated) == asr {
            return;
        }
        self.delegated.clear();
        self.previous = (asr.len() <= 512 && asr.split_whitespace().count() >= 2)
            .then(|| (std::time::Instant::now(), asr.to_owned()));
    }

    pub fn current(&self, cumulative: &str, stream: &str) -> Option<String> {
        let (at, previous) = self.previous.as_ref()?;
        if at.elapsed() > std::time::Duration::from_secs(12)
            || cumulative.len() > 1024
            || self.delegated.len() + stream.len() > 512
            || cumulative.contains(['"', '“', '”', '«', '»', ';'])
        {
            return None;
        }
        let streamed = format!("{}{stream}", self.delegated);
        let stream = streamed.trim();
        let fresh = normalize_utterance_key(stream);
        let full = normalize_utterance_key(cumulative);
        let lookup = Question::parse(&fresh).is_some();
        let exact = full.strip_prefix(previous).and_then(|s| s.strip_prefix(' ')) == Some(&fresh);
        // An ASR final can render spoken numbers as digits. Only a complete
        // equivalent timer and an independently heard read-only question
        // can use semantic equality. Playback still requires every word.
        let same_timer = || {
            cumulative.trim_end().strip_suffix(stream).is_some_and(|prefix| {
                prefix.ends_with(char::is_whitespace) && timer::same_command(previous, prefix.trim_end())
            })
        };
        if !exact && !(lookup && same_timer()) {
            return None;
        }
        let sound =
            !cumulative.contains(['\'', '‘', '’', '„', '‹', '›']) && final_sound(stream).is_some();
        (lookup || (!cumulative.contains('?') && (sound || exact_media(stream)))).then(|| stream.to_owned())
    }
}

/// True when the latest screen context or tool receipt in `messages` indicates an active
/// sound-based game (`choice_quiz` or `memory_grid`). Suppresses `final_sound` shortcut hijacks
/// so parent coaching like "איזה צליל עושה כלב?" or "איך עושה כלב?" never covers an active quiz
/// with Sound Packs (including touch-launched games with no prior `canvas_show` tool receipt).
fn sound_game_active_in_messages(messages: &[Value]) -> bool {
    for item in messages.iter().rev() {
        if let Some(txt) = user_text(item)
            && txt.starts_with("[Context]")
        {
            return ((txt.contains("foreground=canvas") && txt.contains("active_canvas="))
                && (txt.contains("select_answer") || txt.contains("flip_card")))
                || txt.contains("choice_quiz")
                || txt.contains("memory_grid")
                || txt.contains("builtin-guess-sound")
                || txt.contains("builtin-sound-memory");
        }
        if item["type"] == "function_call_output"
            && let Some(out) = item["output"].as_str()
        {
            if out.contains("\"was_active\":true") {
                return false;
            }
            if out.contains("\"choice_quiz\"") || out.contains("\"memory_grid\"") {
                return !out.contains("\"completed\":true");
            }
        }
    }
    false
}

fn media_call(
    request: &str,
    key: &str,
    tools: &[Value],
    sound_game_active: bool,
) -> Option<(&'static str, Value)> {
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
        _ if !sound_game_active && let Some(args) = final_sound(request) => ("sounds", args),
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
            let question = Question::parse(&key)?;
            question.matches(name, &args).then_some(())?;
            question.read(&data)?.caption()
        };
        return Some(BrainStepOutput {
            spoken_text: text,
            ..Default::default()
        });
    }
    let (name, arguments) = if let Some(question) = Question::parse(&key) {
        let name = question.name();
        if !declared(name) {
            return None;
        }
        (name, question.arguments())
    } else {
        media_call(request, &key, tools, sound_game_active_in_messages(before))?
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

/// A final can revise a pending question, sound follow-up or timer.
/// Only effects wait for the revision window. Lookups are read-only.
pub(super) struct LocalHandoff {
    pub timer: Option<timer::Turn>,
    pub question: Option<Question>,
    pending: Option<tokio::sync::oneshot::Sender<BrainStepOutput>>,
    sound: Option<SoundFocus>,
}

pub(super) struct FirstStep {
    native_or_final: Option<BrainStepOutput>,
    revision: Option<(tokio::sync::oneshot::Receiver<BrainStepOutput>, std::time::Duration)>,
}

impl LocalHandoff {
    pub fn begin(
        focus: &mut timer::Focus,
        tools: &[Value],
        admitted: Option<&str>,
    ) -> (Self, FirstStep) {
        let turn = admitted.and_then(|request| focus.delegate(request, tools));
        let native_or_final = turn.as_ref().map(|t| t.step.clone());
        (
            Self {
                timer: turn,
                question: admitted.and_then(|s| Question::parse(&normalize_utterance_key(s))),
                pending: None,
                sound: None,
            },
            FirstStep {
                native_or_final,
                revision: None,
            },
        )
    }

    pub fn native(
        focus: &mut timer::Focus,
        sound: &mut SoundFocus,
        tools: &[Value],
        request: &str,
        explicit_request: bool,
        ga_delegated: bool,
        input: &super::PendingUserTranscript,
        last_word_at: Option<std::time::Instant>,
    ) -> (Self, FirstStep) {
        let admitted = (explicit_request || input.explicit_final).then_some(request);
        let (mut handoff, mut first) = Self::begin(focus, tools, admitted);
        // GA `/live/sessions` (`gpt-live-1.2-codex`) emits ID-only `session.delegation.created`
        // with `offset_ms` and never sends `turn.done(user)`. Admit canonical timer/lookup
        // handoffs here while still enforcing the `REVISION_WAIT_MS` correction hold below so a
        // withdrawal or revision cancels cleanly before any tool executes.
        if ga_delegated && !explicit_request && !input.explicit_final {
            if handoff.timer.is_none()
                && !crate::voice::spoken::veto_countdown(&input.text)
                && let Some(turn) = focus.delegate(request, tools)
            {
                first.native_or_final = Some(turn.step.clone());
                handoff.timer = Some(turn);
            }
            if handoff.question.is_none() {
                handoff.question = Question::parse(&normalize_utterance_key(request));
            }
        }
        // The provider may delegate and never send a final. A complete
        // matching speech stream can confirm a replay, never a new subject.
        let agreed = input.streaming()
            && (explicit_request || ga_delegated)
            && sound.agrees(request, &input.text);
        let proposal = if input.streaming() && !agreed {
            None
        } else {
            admitted.or_else(|| (ga_delegated && agreed).then_some(request))
        };
        let previous = sound.clone();
        first = first.with_sound(sound, proposal, tools);
        if agreed && first.native_or_final.is_some() && handoff.timer.is_none() {
            handoff.sound = Some(previous);
        }
        if input.streaming()
            && (timer::is_command(request)
                || handoff.sound.is_some()
                || (ga_delegated && crate::voice::spoken::may_be_revised(request)))
        {
            let full_wait = std::time::Duration::from_millis(crate::voice::spoken::REVISION_WAIT_MS);
            let remaining = if first.native_or_final.is_some() || ga_delegated {
                match last_word_at {
                    Some(at) => full_wait.saturating_sub(at.elapsed()),
                    None => full_wait,
                }
            } else {
                // ID-only delegation waiting for `turn.done(user)` must keep the full
                // revision hold even when `last_word_at` is stale, so `accept_final` can
                // supply the proposal or abort on a withdrawn command.
                full_wait
            };
            if !remaining.is_zero() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                handoff.pending = Some(tx);
                first.revision = Some((rx, remaining));
            }
        }
        (handoff, first)
    }

    pub fn active(&self) -> bool {
        self.question.is_some()
            || self.timer.is_some()
            || self.sound.is_some()
            || self.pending.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    pub fn has_pending_revision(&self) -> bool {
        self.pending.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    /// Ensure a replanned GA handoff keeps a revision window open even on fragmented
    /// mid-correction speech (e.g. `"no,"` before `"make it four minutes"`).
    pub fn arm_revision_hold(&mut self, first: &mut FirstStep, wait: std::time::Duration) {
        if !self.has_pending_revision() && !wait.is_zero() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending = Some(tx);
            first.revision = Some((rx, wait));
        }
    }

    pub fn revised(&self, request: &str, text: &str) -> bool {
        if let Some(q) = self.question {
            return Question::parse(&normalize_utterance_key(text)) != Some(q);
        }
        self.active()
            && !match self.sound.as_ref() {
                Some(focus) => focus.agrees(request, text),
                None => timer::same_command(request, text),
            }
    }

    pub fn accept_final(&mut self, focus: &mut timer::Focus, tools: &[Value], text: &str) {
        let Some(tx) = self.pending.take() else {
            return;
        };
        // A matching final releases the native proposal by dropping its sender.
        // An ID-only handoff needs affirmative final words to supply a proposal.
        if self.timer.is_none()
            && self.sound.is_none()
            && !tx.is_closed()
            && let Some(turn) = focus.delegate(text, tools)
            && tx.send(turn.step.clone()).is_ok()
        {
            self.timer = Some(turn);
        }
    }
}

/// Only the immediately preceding successful presentation can authorize a
/// short repeat. A new topic, interruption, timeout or attempted handoff
/// consumes this evidence. Never infer a subject from conversation history.
#[derive(Default, Clone)]
pub(super) struct SoundFocus {
    since: Option<std::time::Instant>,
    // Only a canonical built-in matched from the last playback receipt.
    subject: Option<&'static str>,
}

impl SoundFocus {
    fn agrees(&self, request: &str, stream: &str) -> bool {
        use crate::voice::spoken::sound_followup;
        self.since.is_some()
            && sound_followup(request, self.subject)
                .is_some_and(|target| sound_followup(stream, self.subject) == Some(target))
    }

    pub fn confirmed(&mut self, presentation: &Value) {
        self.since = Some(std::time::Instant::now());
        self.subject = presentation["pack_id"]
            .as_str()
            .or_else(|| presentation["subject"].as_str())
            .and_then(crate::voice::spoken::local_sound_subject);
    }

    pub fn observe(&mut self, request: &str) {
        if self.since.is_some()
            && !request.is_empty()
            && crate::voice::spoken::sound_followup(request, self.subject).is_none()
        {
            *self = Self::default();
        }
    }

    fn take(&mut self, request: Option<&str>, tools: &[Value]) -> Option<BrainStepOutput> {
        let focus = std::mem::take(self);
        if focus.since?.elapsed() >= super::SOUND_FOLLOWUP_WINDOW {
            return None;
        }
        let (action, lang) = crate::voice::spoken::sound_followup(request?, focus.subject)?;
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
        if let Some((rx, wait)) = self.revision
            && let Ok(Ok(final_step)) = tokio::time::timeout(wait, rx).await
        {
            local = Some(final_step);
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
        focus.confirmed(&json!({"pack_id":"guitar"}));
        let alternate = focus.take(Some("אותה גיטרה אבל גרסה אחרת"), &tools).unwrap();
        assert_eq!(alternate.function_calls[0].arguments, json!({"action":"different","lang":"he"}));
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
                "איך נשמעת גיטרה",
                "sounds",
                json!({"action":"play","subject":"guitar","lang":"he"}),
            ),
            (
                "ואיך נשמעים תופים",
                "sounds",
                json!({"action":"play","subject":"drums","lang":"he"}),
            ),
            (
                "איך נשמע כלב",
                "sounds",
                json!({"action":"play","subject":"dog","lang":"he"}),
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
            "לא תשמיע קול של כלב",
            "איך נשמעת גיטרה ותופים?",
            "אפשר לשמוע גולדן רטריבר נובח",
            "ואיך נשמעים תופים במערה?",
            "איך נשמעת ספרה?",
            "How does a digit sound?",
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
fn settled_timer_accepts_digits_in_a_late_final_only_before_a_verified_question() {
    for (spoken, digits, other, fresh) in [
        (
            "Set a timer for three minutes.",
            "Set a timer for 3 minutes.",
            "Set a timer for 30 minutes.",
            "How cold is it outside?",
        ),
        (
            "תפעיל טיימר לשלוש דקות.",
            "תפעיל טיימר ל-3 דקות.",
            "תפעיל טיימר ל-3 שעות.",
            "מה השעה?",
        ),
        (
            "Поставь таймер на три минуты.",
            "Поставь таймер на 3 минуты.",
            "Поставь таймер на 2 минуты.",
            "А сколько градусов на улице?",
        ),
    ] {
        let mut boundary = SettledInput::default();
        boundary.remember(&normalize_utterance_key(spoken));
        let merged = format!("{digits} {fresh}");
        assert_eq!(boundary.current(&merged, fresh).as_deref(), Some(fresh));
        assert!(boundary.current(&merged, "").is_none());
        assert!(boundary.current(&format!("{other} {fresh}"), fresh).is_none());
        assert!(
            boundary
                .current(&format!("{digits} more {fresh}"), fresh)
                .is_none()
        );
        assert!(
            boundary
                .current(&format!("{digits} Pause the music."), "Pause the music.")
                .is_none()
        );
    }
}

#[test]
fn cumulative_timer_and_sound_require_both_complete_streams() {
    let mut boundary = SettledInput::default();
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
    let mut boundary = SettledInput::default();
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
    assert!(boundary.settle(
        &[(
            "yt".into(),
            "youtube".into(),
            json!({"status":"playing","silent_ack":true})
        )],
        "play wheels on the bus on youtube"
    ));
    assert_eq!(
        boundary
            .current(
                "Play Wheels on the Bus on YouTube. Pause the music.",
                "Pause the music."
            )
            .as_deref(),
        Some("Pause the music.")
    );
    assert!(boundary.settle(
        &[(
            "a".into(),
            "music".into(),
            json!({"ok":true,"silent_ack":true})
        )],
        prior
    ));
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
    boundary.previous.as_mut().unwrap().0 -= std::time::Duration::from_secs(13);
    assert!(boundary.current(merged, "Pause the music.").is_none());
}

#[cfg(test)]
#[test]
fn native_revision_wait_anchors_to_last_word_at() {
    use super::{PendingUserTranscript, build_prod_facade_spike_config, to_responses_tools};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let (_, defs) = build_prod_facade_spike_config(dir.path()).unwrap();
    let tools = to_responses_tools(&defs);
    let request = "Поставь таймер на три минуты.";
    let mut input = PendingUserTranscript::default();
    assert!(input.push_delta(request));

    let full_wait = Duration::from_millis(crate::voice::spoken::REVISION_WAIT_MS);

    // Late handoff (>400 ms after last_word_at): zero remaining wait, no revision armed.
    let mut timer_focus = timer::Focus::default();
    let mut sound_focus = SoundFocus::default();
    let stale_word_at = Instant::now() - (full_wait + Duration::from_millis(50));
    let (handoff, first) = LocalHandoff::native(
        &mut timer_focus,
        &mut sound_focus,
        &tools,
        request,
        true,
        false,
        &input,
        Some(stale_word_at),
    );
    assert!(handoff.timer.is_some());
    assert!(handoff.pending.is_none());
    assert!(first.revision.is_none());

    // Prompt handoff (<100 ms after last_word_at): revision armed with remaining window.
    let mut timer_focus = timer::Focus::default();
    let mut sound_focus = SoundFocus::default();
    let recent_word_at = Instant::now() - Duration::from_millis(50);
    let (handoff, first) = LocalHandoff::native(
        &mut timer_focus,
        &mut sound_focus,
        &tools,
        request,
        true,
        false,
        &input,
        Some(recent_word_at),
    );
    assert!(handoff.timer.is_some());
    assert!(handoff.pending.is_some());
    let (_, remaining) = first.revision.expect("prompt handoff must arm revision wait");
    assert!(remaining <= full_wait - Duration::from_millis(45));
    assert!(remaining >= Duration::from_millis(200));

    // Missing last_word_at falls back to full REVISION_WAIT_MS.
    let mut timer_focus = timer::Focus::default();
    let mut sound_focus = SoundFocus::default();
    let (_, first) = LocalHandoff::native(
        &mut timer_focus,
        &mut sound_focus,
        &tools,
        request,
        true,
        false,
        &input,
        None,
    );
    let (_, remaining) = first.revision.expect("missing last_word_at must arm full wait");
    assert_eq!(remaining, full_wait);

    // ID-only delegation (`explicit_request == false`, `native_or_final == None`) arriving
    // >= REVISION_WAIT_MS after `last_word_at` must STILL arm the full revision window so
    // `accept_final` can confirm or abort on a withdrawn timer.
    let mut timer_focus = timer::Focus::default();
    let mut sound_focus = SoundFocus::default();
    let (mut handoff, first) = LocalHandoff::native(
        &mut timer_focus,
        &mut sound_focus,
        &tools,
        request,
        false,
        false,
        &input,
        Some(stale_word_at),
    );
    assert!(first.native_or_final.is_none());
    assert!(handoff.pending.is_some());
    let (mut rx, remaining) = first
        .revision
        .expect("ID-only delegation must keep full revision wait even with stale last_word_at");
    assert_eq!(remaining, full_wait);
    handoff.accept_final(
        &mut timer_focus,
        &tools,
        "Поставь таймер на три минуты. Нет, не надо.",
    );
    assert!(rx.try_recv().is_err(), "withdrawn timer must not emit a step");
}

#[test]
fn local_step_blocks_sound_shortcut_during_active_sound_quiz() {
    let tools = vec![json!({
        "name": "sounds",
        "parameters": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["play", "replay", "different"] },
                "subject": { "type": "string" },
                "lang": { "type": "string", "enum": ["en", "he", "ru"] }
            }
        }
    })];
    let msg = |text: &str| {
        json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": text }]
        })
    };
    // Outside a game, "איזה צליל עושה כלב" resolves directly to sounds.play(dog).
    let outside = local_step(&[msg("איזה צליל עושה כלב")], &tools);
    assert!(outside.is_some(), "outside a quiz, sound question should still resolve locally");

    // Build REAL screen context from a touch-launched ChoiceQuiz via `VisibleScreenSnapshot::capture`
    // (zero hand-typed mock strings, zero prior `canvas_show` tool receipts) so production drift
    // between `screen_context.rs` and `local_reply.rs` is structurally impossible.
    let dir = tempfile::tempdir().unwrap();
    let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path())).unwrap();
    let frame = rt
        .ctx
        .canvas
        .open_builtin_or_pack(crate::canvas::BUILTIN_GUESS_SOUND_ID, "he", None)
        .unwrap();
    rt.ctx
        .canvas
        .set_render_state(frame.session_id, frame.round_id, "native");
    let real_quiz_delta = crate::screen_context::VisibleScreenSnapshot::capture(
        &rt.ctx,
        &rt.ctx.settings.get(),
    )
    .delta();
    assert!(
        real_quiz_delta.contains("foreground=canvas")
            && real_quiz_delta.contains("active_canvas=")
            && real_quiz_delta.contains("select_answer"),
        "unexpected real screen_context delta: {real_quiz_delta}"
    );
    let real_ctx = msg(&format!("[Context] {real_quiz_delta}"));
    for coaching in [
        "איזה צליל עושה כלב",
        "איך עושה כלב",
        "What sound does a dog make",
        "How does a dog sound",
    ] {
        assert!(
            local_step(&[real_ctx.clone(), msg(coaching)], &tools).is_none(),
            "coaching '{coaching}' during real ChoiceQuiz context must not trigger sounds.play shortcut"
        );
    }
    let mem_frame = rt
        .ctx
        .canvas
        .open_builtin_or_pack(crate::canvas::BUILTIN_SOUND_MEMORY_ID, "en", None)
        .unwrap();
    rt.ctx
        .canvas
        .set_render_state(mem_frame.session_id, mem_frame.round_id, "native");
    let real_mem_delta = crate::screen_context::VisibleScreenSnapshot::capture(
        &rt.ctx,
        &rt.ctx.settings.get(),
    )
    .delta();
    let mem_ctx = msg(&format!("[Context] {real_mem_delta}"));
    assert!(
        local_step(&[mem_ctx, msg("איך עושה כלב")], &tools).is_none(),
        "HE coaching during real MemoryGrid context must not trigger sounds.play shortcut"
    );
}
