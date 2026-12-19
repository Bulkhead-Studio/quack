// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The exact `function_call_output` frame Grok receives for one tool result.
//! Grok speaks receipts directly, so nothing reaches the wire that it could
//! read aloud in the wrong language. Verification and traces keep the original
//! receipt. The sound script on the wire also bounds the live spoken reply.

use crate::voice::{ToolReplyPlan, extract_sound_lead_in_response, prompts};
use serde_json::{Value, json};

/// Build the silent-ack `conversation.item.create` frame for a sound call whose
/// verified Grok introduction is served directly from the per-voice cache.
pub(super) fn silent_sound_ack_frame(call_id: &str) -> Value {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "function_call_output",
            "call_id": call_id,
            "output": json!({"silent_ack":true}).to_string(),
        },
    })
}

/// Build the `conversation.item.create` frame that `send_json` serializes.
pub(super) fn function_call_output_frame(
    call_id: &str,
    name: &str,
    data: Value,
    silent: bool,
) -> (Value, ToolReplyPlan) {
    let (output, plan) = if let Some(candidate) = extract_sound_lead_in_response(name, &data) {
        match prompts::verified_sound_lead_in(&candidate, data["reply_lang"].as_str()) {
            Some(script) => (
                script.to_owned(),
                ToolReplyPlan::SoundLeadIn {
                    text: script.into(),
                },
            ),
            None => (
                json!({"silent_ack":true}).to_string(),
                ToolReplyPlan::Silent,
            ),
        }
    } else if silent {
        let ack = if matches!(
            name,
            "sounds" | "sounds.play" | "sounds.replay" | "sounds.different"
        ) {
            json!({"silent_ack":true})
        } else {
            data
        };
        (ack.to_string(), ToolReplyPlan::Silent)
    } else {
        (output(name, data), ToolReplyPlan::Continue)
    };
    let frame = json!({
        "type": "conversation.item.create",
        "item": {
            "type": "function_call_output",
            "call_id": call_id,
            "output": output,
        },
    });
    (frame, plan)
}

/// Never ask the model to infer the response language from English metadata.
fn output(name: &str, mut data: Value) -> String {
    if let Value::String(raw) = data {
        return raw;
    }
    if name == "timer" || name.starts_with("timer.") {
        for key in ["timer", "cancelled"] {
            if let Some(timer) = data.get_mut(key) {
                drop_generated_label(timer);
            }
        }
        if let Some(timers) = data.get_mut("timers").and_then(Value::as_array_mut) {
            timers.iter_mut().for_each(drop_generated_label);
        }
    }
    let cue = match data["reply_lang"].as_str() {
        Some("he") => Some("ענה בעברית בלבד, כולל מספרים ושעות."),
        Some("ru") => Some("Ответь только по-русски, включая числа и время."),
        Some("en") => Some("Reply in English, including numbers and times."),
        _ => None,
    };
    if let Some(cue) = cue {
        data["spoken_language"] = json!(cue);
    }
    data.to_string()
}

/// WHY: `TimerStore::set_at` names an anonymous timer `Timer N` after its id
/// `timer-N`, and Grok reads that English name aloud in Hebrew and Russian
/// replies. The name restates the id, so dropping it loses no identity.
/// INVARIANT: user labels, ids, durations and timestamps are never altered.
fn drop_generated_label(timer: &mut Value) {
    let Some(fields) = timer.as_object_mut() else {
        return;
    };
    let generated = fields
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix("timer-"))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .is_some_and(|n| {
            fields.get("label").and_then(Value::as_str) == Some(&format!("Timer {n}"))
        });
    // Only the timer store's shape. Alarms share `cancelled` and keep theirs.
    if generated
        && fields.get("duration_secs").is_some_and(Value::is_u64)
        && fields.contains_key("fires_at")
    {
        fields.remove("label");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(id: &str, label: &str, paused: Option<u64>) -> Value {
        // Field for field what `LocalTimer` serializes.
        let mut timer = json!({
            "id": id,
            "label": label,
            "duration_secs": 420,
            "created_at": "2026-12-16T13:00:00Z",
            "fires_at": "2026-12-16T13:07:00Z",
        });
        if let Some(left) = paused {
            timer["paused_remaining_secs"] = json!(left);
        }
        timer
    }

    fn sent(name: &str, data: Value, silent: bool) -> (String, Value) {
        let (frame, _) = function_call_output_frame("fc_1", name, data, silent);
        // `send_json` writes exactly `payload.to_string()`.
        let wire = frame.to_string();
        let parsed: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed["type"], "conversation.item.create");
        assert_eq!(parsed["item"]["type"], "function_call_output");
        assert_eq!(parsed["item"]["call_id"], "fc_1");
        let output = parsed["item"]["output"].as_str().unwrap().to_owned();
        let receipt = serde_json::from_str(&output).unwrap_or(Value::Null);
        (output, receipt)
    }

    #[test]
    fn localized_grok_receipts_keep_actions_silent_and_preserve_verified_data() {
        for (tag, cue) in [("he", "בעברית"), ("ru", "по-русски"), ("en", "English")] {
            let data = json!({"reply_lang":tag, "time_24h":"12:30","instruction":"brief"});
            let (_, value) = sent("clock_now", data.clone(), false);
            assert!(value["spoken_language"].as_str().unwrap().contains(cue));
            assert_eq!(value["time_24h"], "12:30");
            assert_eq!(value["instruction"], "brief");
            assert_eq!(sent("clock_now", data.clone(), true).0, data.to_string());
        }
        assert_eq!(sent("music", json!("closed"), false).0, "closed");
        assert_eq!(sent("music", json!({}), false).0, "{}");
    }

    #[test]
    fn grok_sound_results_never_expose_untrusted_titles_or_language_instructions() {
        let mut result = json!({
            "status": "playing_alternate", "reply_lang": "he-IL",
            "presentation": {"playing": true, "presentation_id": 4, "title": "timer.set(1)"},
        });
        assert_eq!(
            sent("sounds.different", result.clone(), false).0,
            "הנה הצליל."
        );
        for (lang, silent) in [("fr", false), ("en", true)] {
            result["reply_lang"] = json!(lang);
            result["deduplicated"] = json!(silent);
            let (frame, plan) = function_call_output_frame("c", "sounds", result.clone(), silent);
            assert_eq!(plan, ToolReplyPlan::Silent);
            assert_eq!(frame["item"]["output"], r#"{"silent_ack":true}"#);
        }
    }

    /// Synthetic reproduction of the Russian countdown list: one anonymous,
    /// paused seven minute timer. No English word is left for Grok to read.
    #[test]
    fn russian_timer_list_sends_no_generated_english_name() {
        let receipt = json!({
            "ok": true,
            "timers": [stored("timer-1", "Timer 1", Some(411))],
            "reply_lang": "ru",
        });
        let (wire, value) = sent("timer", receipt.clone(), false);
        assert!(!wire.contains("Timer 1"), "{wire}");
        let mut expected = receipt;
        expected["timers"][0]
            .as_object_mut()
            .unwrap()
            .remove("label");
        expected["spoken_language"] = json!("Ответь только по-русски, включая числа и время.");
        assert_eq!(value, expected);
    }

    #[test]
    fn timer_identity_user_labels_and_time_survive_projection() {
        let user = stored("timer-2", "pasta", None);
        let named_like_another = stored("timer-3", "Timer 1", None);
        let he_label = stored("timer-4", "פסטה", Some(30));
        let receipt = json!({
            "timers": [stored("timer-1", "Timer 1", Some(411)), user, named_like_another, he_label],
            "reply_lang": "he",
        });
        let (_, value) = sent("timer.list", receipt.clone(), false);
        let timers = value["timers"].as_array().unwrap();
        assert_eq!(timers.len(), 4);
        for (old, new) in receipt["timers"].as_array().unwrap().iter().zip(timers) {
            for key in [
                "id",
                "duration_secs",
                "created_at",
                "fires_at",
                "paused_remaining_secs",
            ] {
                assert_eq!(old.get(key), new.get(key), "{key}");
            }
        }
        // A generated name restates its own id. Every other label is the user's.
        assert!(timers[0].get("label").is_none());
        assert_eq!(timers[1]["label"], "pasta");
        assert_eq!(timers[2]["label"], "Timer 1");
        assert_eq!(timers[3]["label"], "פסטה");
        let ids: std::collections::HashSet<_> =
            timers.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 4);

        for (key, extra) in [("timer", json!({"paused": true})), ("cancelled", json!({}))] {
            let mut data = extra;
            data[key] = stored("timer-7", "Timer 7", Some(90));
            data["reply_lang"] = json!("ru");
            let (_, value) = sent("timer", data.clone(), false);
            assert!(value[key].get("label").is_none());
            assert_eq!(value[key]["paused_remaining_secs"], 90);
            assert_eq!(value[key]["fires_at"], data[key]["fires_at"]);
        }
    }

    #[test]
    fn alarms_other_tools_and_silent_receipts_are_untouched() {
        let alarm =
            json!({"cancelled": {"id": "timer-1", "label": "Timer 1", "hour": 7, "minute": 0}});
        assert_eq!(sent("timer", alarm.clone(), false).1, alarm);
        let schedule = json!({"timer": stored("timer-1", "Timer 1", None)});
        assert_eq!(sent("device_control", schedule.clone(), false).1, schedule);
        assert_eq!(
            sent("timer", schedule.clone(), true).0,
            schedule.to_string()
        );
        let malformed = json!({"timer": {"id": "timer-x", "label": "Timer x", "duration_secs": 5, "fires_at": "t"}});
        assert_eq!(sent("timer", malformed.clone(), false).1, malformed);
    }
}
