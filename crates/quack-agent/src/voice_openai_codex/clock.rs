// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Exact, read-only local time requests still go through the declared clock tool.
//! A completed, verified time receipt can be voiced without a second reasoning call.

use super::{BrainFunctionCall, BrainStepOutput, RECOVERY_BRAIN_NOTE, normalize_utterance_key};
use serde_json::{Value, json};

/// A time-only query is a read-only round trip. Keep date, foreign timezone, compound,
/// negative and ambiguous requests in the normal delegated reasoning path.
pub(super) fn local_step(input: &[Value], tools: &[Value]) -> Option<BrainStepOutput> {
    let (messages, receipt) = match input {
        [prefix @ .., call, output]
            if call["type"] == "function_call"
                && call["name"] == "clock_now"
                && output["type"] == "function_call_output"
                && call["call_id"].as_str().is_some_and(|s| !s.is_empty())
                && call["call_id"] == output["call_id"] =>
        {
            (prefix, Some(output))
        }
        _ => (input, None),
    };
    fn user_text(item: &Value) -> Option<&str> {
        if item["role"] != "user" {
            return None;
        }
        let [content] = item["content"].as_array()?.as_slice() else {
            return None;
        };
        (content["type"] == "input_text").then(|| content["text"].as_str())?
    }
    let (last, before) = messages.split_last()?;
    let mut request = user_text(last)?;
    if request == RECOVERY_BRAIN_NOTE {
        request = user_text(before.last()?)?;
    }
    let key = normalize_utterance_key(request);
    let prefix = match key.as_str() {
        "what time is it"
        | "what time is it now"
        | "what s the time"
        | "tell me the time"
        | "what is the time"
        | "what s the time now"
        | "what is the current time" => "It's",
        "מה השעה" | "מה השעה עכשיו" | "תגיד לי מה השעה" | "כמה השעה" => {
            "השעה"
        }
        "который час"
        | "сколько времени"
        | "сколько сейчас времени"
        | "который сейчас час"
        | "скажи сколько времени" => "Сейчас",
        _ => return None,
    };
    if !tools.iter().any(|t| t["name"] == "clock_now") {
        return None;
    }
    if let Some(output) = receipt {
        let data: Value = serde_json::from_str(output["output"].as_str()?).ok()?;
        if data["ok"] == false || data.get("error").is_some() {
            return None;
        }
        let hhmm = data["time_24h"].as_str()?;
        let (hour, minute) = hhmm.split_once(':')?;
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
        let hour = hour.parse::<u8>().ok()?;
        return Some(BrainStepOutput {
            spoken_text: format!("{prefix} {hour}:{minute}."),
            ..Default::default()
        });
    }
    Some(BrainStepOutput {
        function_calls: vec![BrainFunctionCall {
            call_id: format!("clock_{}", uuid::Uuid::new_v4().simple()),
            name: "clock_now".into(),
            arguments: json!({}),
            raw_arguments: "{}".into(),
        }],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::super::*;
    fn message(text: &str) -> Value {
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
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
}
