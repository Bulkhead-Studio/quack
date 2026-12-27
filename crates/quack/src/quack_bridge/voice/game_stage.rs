// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Stage-Led game voice helpers: wake-prefix stop classification, parent-child coaching guards,
//! addressed `screen_act` gating with speech-onset `screen_gen` fencing, and canonical sound-quiz
//! hijack protection.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::InFlightTool;

pub(super) fn is_superseded_by_media_stop(canonical_tool: &str, canonical_args: &Value) -> bool {
    match canonical_tool {
        "music.play"
        | "youtube.play"
        | "sounds.play"
        | "sounds.replay"
        | "sounds.different"
        | "sounds.remix"
        | "sounds.ambient" => true,
        "music.control" | "youtube.control" => matches!(
            canonical_args.get("action").and_then(Value::as_str),
            Some("play" | "resume" | "next" | "previous" | "toggle")
        ),
        _ => false,
    }
}

/// Remove and return only in-flight media/music/YouTube/sound playback-starting tools superseded
/// by a successful `media.stop`, leaving unrelated concurrent tools (e.g. `timer`, `home.set`) running.
pub(crate) fn take_superseded_media_tools(
    in_flight: &mut HashMap<String, InFlightTool>,
) -> Vec<(String, InFlightTool)> {
    let superseded_ids: Vec<String> = in_flight
        .iter()
        .filter(|(_, tool)| is_superseded_by_media_stop(&tool.canonical_tool, &tool.canonical_args))
        .map(|(id, _)| id.clone())
        .collect();
    let mut removed = Vec::with_capacity(superseded_ids.len());
    for id in superseded_ids {
        if let Some(tool) = in_flight.remove(&id) {
            removed.push((id, tool));
        }
    }
    removed
}

fn strip_wake_words<'a>(words: &'a [&'a str]) -> (&'a [&'a str], bool) {
    match words {
        ["hey" | "ok" | "okay", "quack", rest @ ..]
        | ["quack", rest @ ..]
        | ["היי" | "שלום", "קוואק", rest @ ..]
        | ["קוואק", rest @ ..]
        | ["привет" | "эй", "кряк" | "квак", rest @ ..]
        | ["кряк" | "квак", rest @ ..] => (rest, true),
        _ => (words, false),
    }
}

/// "Stop" or "Stop the music" leaves nothing to play. "Stop the music and play a cow" asks for
/// both. Until the last word is in, assume only the stop.
pub(super) fn only_asks_to_stop(heard: &str, finalized: bool) -> bool {
    use quack_agent::voice::spoken::{Transport, key, transport};
    if !finalized || heard.trim().is_empty() || transport(heard) == Some(Transport::Stop) {
        return true;
    }
    let normalized = key(heard);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    let (mut slice, _) = strip_wake_words(&words);
    slice = match slice {
        ["please" | "בבקשה" | "пожалуйста", rest @ ..] => rest,
        _ => slice,
    };
    slice = match slice {
        [rest @ .., "please" | "בבקשה" | "пожалуйста"] => rest,
        _ => slice,
    };
    matches!(
        slice,
        ["stop" | "quiet" | "silence" | "enough" | "hush"]
            | ["stop", "it" | "now" | "playing"]
            | ["shut", "up"]
            | ["עצור" | "תעצור" | "תפסיק" | "תפסיקי" | "די" | "שקט" | "מספיק"]
            | ["תפסיק", "את", "זה"]
            | [
                "עצור" | "תעצור" | "תעצר" | "עצרי" | "תעצרי",
                "את",
                "המוזיקה" | "המוסיקה" | "השיר",
            ]
            | ["стоп" | "хватит" | "тихо" | "останови" | "остановись" | "выключи" | "замолчи"]
    )
}

/// True when the spoken utterance explicitly addresses Quack by wake word in EN, HE, or RU.
pub(super) fn has_explicit_wake_address(heard: &str) -> bool {
    let normalized = quack_agent::voice::spoken::key(heard);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    strip_wake_words(&words).1
}

/// True when the utterance content (after stripping any EN/HE/RU wake address) is a sound-quiz
/// question, an ambiguous disjunction ("dog or cow", "זה כלב או פרה"), or a negated deliberation
/// ("don't pick number one", "not the cow", "לא פרה", "не корова") — regardless of wake prefix
/// or missing ASR punctuation.
pub(super) fn is_game_coaching_or_deliberation(heard: &str) -> bool {
    let trimmed = heard.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = quack_agent::voice::spoken::key(trimmed);
    let all_words: Vec<&str> = normalized.split_whitespace().collect();
    let (words, _) = strip_wake_words(&all_words);
    if words.is_empty() {
        return false;
    }
    if is_sound_quiz_question_words(words) {
        return true;
    }
    // Any disjunction ("dog or cow", "זה כלב או פרה", "собака или корова") is ambiguous
    // deliberation even when ASR omits `?` or a leading question word.
    if words.iter().any(|w| matches!(*w, "or" | "או" | "или")) {
        return true;
    }
    // Negated deliberation, including contractions split on apostrophe by `spoken::key`
    // ("don't" -> ["don", "t"], "doesn't" -> ["doesn", "t"], "isn't" -> ["isn", "t"]).
    let has_contraction_neg = words.windows(2).any(|pair| {
        matches!(
            pair,
            [
                "don"
                    | "doesn"
                    | "didn"
                    | "can"
                    | "won"
                    | "isn"
                    | "aren"
                    | "shouldn"
                    | "wouldn",
                "t"
            ]
        )
    });
    if has_contraction_neg {
        return true;
    }
    let has_negation = words.iter().any(|w| {
        matches!(
            *w,
            "not" | "dont" | "no" | "never" | "nope" | "לא" | "אל" | "не" | "нет"
        )
    });
    has_negation && words.len() >= 2
}

/// True when an UNADDRESSED spoken utterance during an active game is parent-to-child coaching
/// that should be dropped silently as `Admission::Aside`.
pub(super) fn is_parent_game_coaching(heard: &str) -> bool {
    !has_explicit_wake_address(heard) && is_game_coaching_or_deliberation(heard)
}

/// True when `words` (already wake-stripped normalized tokens) asks a sound-quiz-style question
/// in EN/HE/RU — covering every supported `voice::spoken::sound_request` question form plus quiz
/// prompts, while leaving explicit play imperatives ("play a dog sound", "תשמיע כלב", "включи звук") open.
pub(super) fn is_sound_quiz_question_words(words: &[&str]) -> bool {
    if words.is_empty() {
        return false;
    }
    let explicit_play_imperative = matches!(
        words.first().copied(),
        Some("play" | "תשמיע" | "השמע" | "включи" | "проиграй")
    );
    if explicit_play_imperative {
        return false;
    }
    if matches!(
        words,
        ["איך" | "ואיך", "עושה" | "נשמע" | "נשמעת" | "נשמעים" | "נשמעות", ..]
            | ["מה" | "ומה", "עושה" | "הקול" | "הצליל", ..]
            | ["how", "does" | "do", ..]
            | ["what", "does" | "do", ..]
            | ["как", "говорит" | "звучит" | "кричит" | "мяукает" | "лает", ..]
    ) {
        let mentions_sound_or_action = words.iter().any(|w| {
            matches!(
                *w,
                "sound"
                    | "noise"
                    | "say"
                    | "says"
                    | "make"
                    | "makes"
                    | "עושה"
                    | "נשמע"
                    | "נשמעת"
                    | "נשמעים"
                    | "נשמעות"
                    | "קול"
                    | "הקול"
                    | "צליל"
                    | "הצליל"
                    | "говорит"
                    | "звучит"
                    | "кричит"
                    | "мяукает"
                    | "лает"
                    | "звук"
            )
        });
        if mentions_sound_or_action {
            return true;
        }
    }
    let has_sound_word = words.iter().any(|w| {
        matches!(
            *w,
            "sound" | "noise" | "קול" | "הקול" | "צליל" | "הצליל" | "звук" | "звучит" | "говорит"
        )
    });
    let has_quiz_cue = words.iter().any(|w| {
        matches!(
            *w,
            "what"
                | "which"
                | "who"
                | "how"
                | "animal"
                | "creature"
                | "makes"
                | "make"
                | "איזה"
                | "איזו"
                | "איך"
                | "חיה"
                | "החיה"
                | "עושה"
                | "מי"
                | "מה"
                | "какой"
                | "какая"
                | "какое"
                | "животное"
                | "издаёт"
                | "издает"
                | "как"
                | "кто"
        )
    });
    has_sound_word && has_quiz_cue
}

/// True when a `sounds` tool call (resolved through the authoritative Voice Facade canonicalizer,
/// catching case-insensitive `action: "PLAY"` as well as `sounds.play` / `sounds_play` aliases)
/// would hijack an active sound-based game from a coaching/sound-question phrasing.
pub(super) fn blocks_sound_hijack_during_game(
    sound_game_active: bool,
    tool_name: &str,
    arguments: &Value,
    heard: &str,
) -> bool {
    if !sound_game_active {
        return false;
    }
    let canonical = quack_agent::voice_facade::resolve_voice_facade_call(tool_name, arguments.clone())
        .map(|(name, _)| name)
        .unwrap_or_else(|_| tool_name.to_string());
    let is_sound_play_tool = matches!(
        canonical.as_str(),
        "sounds.play"
            | "sounds.replay"
            | "sounds.different"
            | "sounds.remix"
            | "sounds_play"
            | "sounds_replay"
            | "sounds_different"
            | "sounds_remix"
    );
    if !is_sound_play_tool {
        return false;
    }
    let normalized = quack_agent::voice::spoken::key(heard);
    let all_words: Vec<&str> = normalized.split_whitespace().collect();
    let (words, _) = strip_wake_words(&all_words);
    is_sound_quiz_question_words(words) || is_game_coaching_or_deliberation(heard)
}

fn parse_screen_gen_value(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

/// True when a `screen_act` tool call on a presented template game is explicitly addressed,
/// finalized, non-coaching/non-deliberation, and atomically fenced to the exact speech-onset
/// `(session_id, round_id, screen_gen)`. Never overwrites a caller-supplied non-null `screen_gen`
/// (including numeric strings like `"41"`), rejecting any stale or unparseable generation fail-closed.
#[allow(clippy::too_many_arguments)]
pub(super) fn allow_addressed_game_screen_act(
    activity_input: quack_agent::voice::activity::ActivityInput,
    runtime: &quack_agent::tools::QuackRuntime,
    wire_name: &str,
    arguments: &mut Value,
    finalized_input: bool,
    saw_user_input_transcript: bool,
    provider_turn: u64,
    trigger: Option<&str>,
    heard: &str,
) -> bool {
    if !matches!(wire_name, "screen_act" | "screen.act") {
        return false;
    }
    if !finalized_input || !saw_user_input_transcript {
        return false;
    }
    let Some(onset_gen) = activity_input.screen_gen() else {
        return false;
    };
    if !activity_input.matches_live_game_revision(runtime) {
        return false;
    }
    if is_game_coaching_or_deliberation(heard) {
        return false;
    }
    let addressed_turn = (provider_turn == 0 && trigger != Some("followup"))
        || has_explicit_wake_address(heard);
    if !addressed_turn {
        return false;
    }
    if let Some(raw_gen) = arguments.get("screen_gen")
        && !raw_gen.is_null()
    {
        if parse_screen_gen_value(raw_gen) != Some(onset_gen) {
            return false;
        }
    } else if let Some(obj) = arguments.as_object_mut() {
        obj.insert("screen_gen".into(), json!(onset_gen));
    }
    true
}

/// True when an active `screen_act` / `canvas.interact` game move on a Stage-Led game
/// (`ChoiceQuiz` / `MemoryGrid`) should stay silent (local earcon + green reveal / dim card
/// is the complete feedback) rather than letting the LLM lecture or preempt the next clue.
pub(super) fn is_silent_stage_led_game_move(canonical_tool: &str, output: &Value) -> bool {
    let (template_kind, status) = match canonical_tool {
        "canvas.interact" => (
            output["session"]["template_kind"].as_str(),
            output["status"].as_str(),
        ),
        "screen.act" => (
            output["result"]["session"]["template_kind"]
                .as_str()
                .or_else(|| output["result"]["template_kind"].as_str()),
            output["result"]["status"].as_str(),
        ),
        _ => return false,
    };
    if !matches!(template_kind, Some("choice_quiz" | "memory_grid")) {
        return false;
    }
    matches!(
        status,
        Some(
            "correct"
                | "try_again"
                | "advanced"
                | "replayed"
                | "restarted"
                | "revealing"
                | "flipped"
                | "matched"
                | "mismatch"
                | "completed"
                | "already_open"
        )
    )
}

/// True only when an accepted game tool invocation committed an actual game answer/selection
/// (excluding `replay_sound`, `restart`, `show_hint`, or rejected moves) for zero-PII telemetry.
pub(super) fn is_game_answer_move(canonical_tool: &str, output: &Value) -> bool {
    let status = match canonical_tool {
        "canvas.interact" => output["status"].as_str(),
        "screen.act" => output["result"]["status"].as_str(),
        _ => None,
    };
    matches!(
        status,
        Some("correct" | "try_again" | "matched" | "mismatch" | "flipped" | "branched" | "completed")
    )
}

/// Record zero-PII voice answer modality strictly on accepted game answer moves.
pub(super) fn record_voice_game_answer_source(
    runtime: &quack_agent::tools::QuackRuntime,
    canonical_tool: &str,
    output: &Value,
    heard: &str,
) {
    if is_game_answer_move(canonical_tool, output) {
        let src = if has_explicit_wake_address(heard) {
            quack_agent::trace::GameAnswerSource::WakeVoice
        } else {
            quack_agent::trace::GameAnswerSource::StageMic
        };
        runtime.ctx.canvas.record_answer_source(src);
    }
}

/// Record zero-PII unsolicited TTS counter BEFORE the turn trace is finalized and rotated.
pub(super) fn note_unsolicited_game_tts_before_trace(
    runtime: &quack_agent::tools::QuackRuntime,
    turn_side_talk: bool,
    saw_user_input_transcript: bool,
    audio_chunks_pre_tool: u32,
    audio_chunks_post_tool: u32,
) {
    if runtime.stage_led_game_visible()
        && (audio_chunks_pre_tool > 0 || audio_chunks_post_tool > 0)
        && (turn_side_talk || !saw_user_input_transcript)
    {
        runtime.ctx.canvas.record_unsolicited_tts();
    }
}

/// Resolve Stage-Led turn closure at `TurnComplete`.
pub(super) fn resolve_stage_led_turn_closure(
    runtime: &quack_agent::tools::QuackRuntime,
    turn_tool_outcomes: &[crate::duplex::ToolTurnOutcome],
    turn_output_suppressed: bool,
    turn_had_chime_ack: bool,
    turn_side_talk: bool,
) -> Option<crate::duplex::TurnClosurePolicy> {
    if turn_side_talk {
        return None;
    }
    let classified = crate::duplex::classify_turn_closure(turn_tool_outcomes);
    let stage_yields_floor = runtime.stage_led_game_visible()
        && !turn_tool_outcomes.iter().any(|o| o.needs_confirmation);
    Some(
        if (turn_output_suppressed && turn_had_chime_ack)
            || stage_yields_floor
            || (turn_tool_outcomes.is_empty() && runtime.board_visible())
        {
            crate::duplex::TurnClosurePolicy::CloseMicPreserveSession
        } else {
            classified
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coaching_and_hijack_guards_resist_wake_prefix_contractions_disjunctions_and_uppercase_actions() {
        // Unaddressed coaching -> Aside
        assert!(is_parent_game_coaching("איזו חיה עושה את הקול הזה? זה כלב או פרה?"));
        assert!(is_parent_game_coaching("איזה צליל עושה כלב?"));
        assert!(is_parent_game_coaching("איך עושה כלב?"));
        assert!(is_parent_game_coaching("How does a dog sound?"));
        assert!(is_parent_game_coaching("Is it a dog or a cow?"));
        assert!(is_parent_game_coaching("not the cow"));

        // Wake-prefixed coaching, contractions ("don't"), & punctuation-free disjunctions MUST block screen_act
        for tricky in [
            "Hey Quack, is it a dog or a cow?",
            "Hey Quack, dog or cow",
            "Hey Quack, don't pick number one",
            "Hey Quack, doesn't sound like a cow",
            "Hey Quack, no pick something else",
            "Hey Quack, not the cow",
            "קוואק, איזה צליל עושה כלב?",
            "קוואק, איך עושה כלב?",
            "Hey Quack, how does a dog sound?",
        ] {
            assert!(!is_parent_game_coaching(tricky), "wake-addressed '{tricky}' is not silent Aside");
            assert!(
                is_game_coaching_or_deliberation(tricky),
                "wake-addressed '{tricky}' must still be blocked from speculative screen_act"
            );
        }

        // Sound hijack guard resolves through authoritative Voice Facade (catching uppercase `action: "PLAY"`)
        let play_args = json!({"action": "play", "subject": "dog"});
        let upper_play_args = json!({"action": "PLAY", "subject": "dog"});
        for (tool, args) in [
            ("sounds", &play_args),
            ("sounds", &upper_play_args),
            ("sounds.play", &play_args),
            ("sounds_play", &play_args),
        ] {
            assert!(blocks_sound_hijack_during_game(true, tool, args, "קוואק, איזה צליל עושה כלב?"));
            assert!(blocks_sound_hijack_during_game(true, tool, args, "איך עושה כלב?"));
            assert!(blocks_sound_hijack_during_game(true, tool, args, "How does a dog sound?"));
            assert!(blocks_sound_hijack_during_game(true, tool, args, "Hey Quack, how does a dog sound?"));
            assert!(!blocks_sound_hijack_during_game(true, tool, args, "Hey Quack, play a dog sound"));
            assert!(!blocks_sound_hijack_during_game(true, tool, args, "קוואק, תשמיע קול של כלב"));
            assert!(!blocks_sound_hijack_during_game(false, tool, args, "How does a dog sound?"));
        }

        // String-valued screen_gen parsing matches voice_facade
        assert_eq!(parse_screen_gen_value(&json!("41")), Some(41));
        assert_eq!(parse_screen_gen_value(&json!(42)), Some(42));
        assert_eq!(parse_screen_gen_value(&json!("bad")), None);

        // Story branch receipts are attributed as real game answers
        assert!(is_game_answer_move("canvas.interact", &json!({"status": "branched"})));
        assert!(is_game_answer_move("screen.act", &json!({"result": {"status": "branched"}})));
        assert!(!is_game_answer_move("canvas.interact", &json!({"status": "replayed"})));

        // Real addressed natural answers pass deliberation check
        assert!(!is_game_coaching_or_deliberation("Hey Quack, the funny furry cow!"));
        assert!(!is_game_coaching_or_deliberation("קוואק, הפרה הגדולה"));
    }
}
