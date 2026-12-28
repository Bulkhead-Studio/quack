// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Policy and tool-response helpers for `conversation.end(reason: "not_addressed")` turns.
//! Keeps follow-up side talk from ending active conversations and gives a trailing bare wake
//! phrase (`"Hey Quack"` / `"היי קוואק"` / `"Эй Квак"` only) one silent grace before closing.

use std::time::Duration;

use serde_json::{Value, json};

pub(super) struct PendingNotAddressedCall {
    pub(super) call_id: String,
    pub(super) wire_name: String,
    pub(super) arguments: Value,
    pub(super) started_ms: u64,
}

/// Side talk in a row that a conversation ignores. The next one ends it.
pub(super) const MAX_SIDE_TALK_DISMISSALS: u32 = 3;

/// How long a provider may take to close the turn it was told to forget.
pub(super) const SIDE_TALK_TURN_COMPLETE_WAIT: Duration = Duration::from_secs(3);

pub(super) fn deferred_not_addressed_response(already_replied: bool) -> Value {
    if already_replied {
        json!({
            "status": "deferred_until_reply_spoken",
            "conversation_ended": false,
            "speak_answer_now": false,
            "instruction": "The reply is already spoken; emit no additional speech. The device closes the microphone after playback."
        })
    } else {
        json!({
            "status": "deferred_until_reply_spoken",
            "conversation_ended": false,
            "speak_answer_now": true,
            "instruction": "Use the domain tool result to finish answering in the user's language. The device closes the microphone after playback."
        })
    }
}

/// Silent on every transport, see `quack_agent::voice::is_silent_tool_response_payload`.
pub(super) fn ignored_side_talk_response() -> Value {
    json!({
        "ok": true,
        "silent_ack": true,
        "status": "side_talk_ignored",
        "conversation_ended": false,
        "instruction": "Stay silent. The conversation is still open."
    })
}

/// True when the first post-wake transcript contains ONLY a trailing wake-word fragment
/// (e.g. `"Hey Quack"`, `"Quack."`, `"היי קוואק"`, `"Эй Квак"`) with no room chatter or
/// request words yet. Ambient false wakes (`"Pass the salt"`, `"Hey!"`, empty) return `false`.
pub(super) fn is_bare_wake_fragment(heard: &str) -> bool {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in heard.chars() {
        // Strip Hebrew combining cantillation/niqqud marks while keeping maqaf (U+05BE) and
        // other punctuation as word separators so `"היי־קוואק"` splits into `["היי", "קוואק"]`.
        if matches!(
            ch,
            '\u{0591}'..='\u{05BD}'
                | '\u{05BF}'
                | '\u{05C1}'..='\u{05C2}'
                | '\u{05C4}'..='\u{05C5}'
                | '\u{05C7}'
        ) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
            if tokens.len() > 3 {
                return false;
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() || tokens.len() > 3 {
        return false;
    }
    let is_wake_name = |t: &str| {
        matches!(
            t,
            "quack"
                | "kwack"
                | "quak"
                | "kwek"
                | "quackquack"
                | "קוואק"
                | "קואק"
                | "קווק"
                | "קוועק"
                | "квак"
                | "кряк"
        )
    };
    let is_wake_greeting = |t: &str| {
        matches!(
            t,
            "hey"
                | "hi"
                | "ok"
                | "okay"
                | "yo"
                | "hello"
                | "היי"
                | "הי"
                | "אוקיי"
                | "אוקי"
                | "שלום"
                | "эй"
                | "хей"
                | "гей"
                | "привет"
                | "окей"
                | "ок"
        )
    };
    let mut saw_name = false;
    for token in &tokens {
        if is_wake_name(token) {
            saw_name = true;
        } else if !is_wake_greeting(token) {
            return false;
        }
    }
    saw_name
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotAddressedKeep {
    Close,
    KeepFollowup,
    KeepWakeTailOnce,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn classify_not_addressed(
    trigger: Option<&str>,
    completed_turns: u32,
    repeated: bool,
    side_talk_dismissals: u32,
    wake_tail_dismissals: u32,
    heard: &str,
    stage_led_game_visible: bool,
    conversation_ended: bool,
) -> NotAddressedKeep {
    if conversation_ended {
        return NotAddressedKeep::Close;
    }
    if trigger == Some("live")
        && completed_turns == 0
        && (repeated || wake_tail_dismissals == 0)
        && is_bare_wake_fragment(heard)
    {
        return NotAddressedKeep::KeepWakeTailOnce;
    }
    if trigger == Some("followup")
        && completed_turns > 0
        && (repeated || side_talk_dismissals < MAX_SIDE_TALK_DISMISSALS || stage_led_game_visible)
    {
        return NotAddressedKeep::KeepFollowup;
    }
    NotAddressedKeep::Close
}
