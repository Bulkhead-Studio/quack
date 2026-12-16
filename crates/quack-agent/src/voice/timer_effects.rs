// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Keep timer mutations idempotent across provider call IDs for one voice turn.
//! Admission reserves an effect. Only a receipt from the timer store confirms it.
//! The caller owns turn boundaries and discards all reservations on reset.

use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::Entry};

#[derive(Eq, Hash, PartialEq)]
enum Effect {
    Set(u64, String),
    Extend(u64, String),
}

impl Effect {
    fn set(seconds: u64, label: &str) -> Self {
        let mut name = label
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
            .join(" ");
        if matches!(name.as_str(), "timer" | "טיימר" | "таймер") {
            name.clear();
        }
        Self::Set(seconds, name)
    }

    fn from_call(tool: &str, args: &Value) -> Option<Self> {
        let delta = match tool {
            "timer.set" => None,
            "timer.add_secs" => args.get("delta_secs"),
            _ => return None,
        };
        let seconds = delta
            .or_else(|| args.get("duration_secs"))
            .or_else(|| args.get("seconds"))
            .and_then(Value::as_u64)
            .or_else(|| args["minutes"].as_u64()?.checked_mul(60))
            .filter(|n| (1..=86_400).contains(n))?;
        if tool == "timer.set" {
            return Some(Self::set(
                seconds,
                args["label"].as_str().unwrap_or_default(),
            ));
        }
        if let Some(id) = args["id"].as_u64() {
            return Some(Self::Extend(seconds, id.to_string()));
        }
        let target = args
            .get("id")
            .or_else(|| args.get("time"))
            .or_else(|| args.get("label"))?;
        let target = target.as_str()?.trim();
        (!target.is_empty()).then(|| Self::Extend(seconds, target.into()))
    }
}

enum Outcome {
    Unconfirmed,
    Applied,
}

/// Once per canonical timer effect, including retries under a different call ID.
#[derive(Default)]
pub struct TimerEffects(HashMap<Effect, Outcome>);

impl TimerEffects {
    /// Resolve a label before reserving the extension. Dispatch the same ID so
    /// a delayed call cannot extend a new timer that inherited the label.
    pub fn bind_extension(
        store: &crate::state::TimerStore,
        tool: &str,
        args: &mut Value,
    ) -> Option<String> {
        if tool != "timer.add_secs" {
            return None;
        }
        let target = crate::tools::extract_timer_or_alarm_target(args, tool).ok()?;
        let id = store.resolve_id(&target).ok()?;
        args["id"] = json!(id);
        Some(id)
    }

    /// Return a silent duplicate receipt, or reserve the first call for dispatch.
    pub fn check_and_record(&mut self, tool: &str, args: &Value) -> Option<Value> {
        match self.0.entry(Effect::from_call(tool, args)?) {
            Entry::Vacant(slot) => {
                slot.insert(Outcome::Unconfirmed);
                None
            }
            Entry::Occupied(slot) => {
                let applied = matches!(slot.get(), Outcome::Applied);
                Some(json!({
                    "deduplicated": true, "retryable": false, "ok": applied,
                    "status": if applied { "already_applied" } else { "unconfirmed" },
                    "instruction": "Use the original timer result. Do not run or announce a second action."
                }))
            }
        }
    }

    /// Complete an admitted call only on success. Failed calls remain unconfirmed.
    pub fn record_success(&mut self, tool: &str, args: &Value, receipt: &Value) {
        let Some(effect) = Effect::from_call(tool, args) else {
            return;
        };
        if receipt["ok"] == false || !receipt["timer"].is_object() {
            return;
        }
        let Some(slot) = self.0.get_mut(&effect) else {
            return;
        };
        *slot = Outcome::Applied;
        // Only the store can tell us the generated name of an anonymous timer.
        if let Effect::Set(seconds, name) = effect
            && name.is_empty()
            && let Some(label) = receipt["timer"]["label"].as_str()
        {
            self.0
                .entry(Effect::set(seconds, label))
                .or_insert(Outcome::Applied);
        }
    }
}

#[test]
fn only_confirmed_effects_can_report_success() {
    let mut turn = TimerEffects::default();
    let args = json!({"duration_secs":180});
    assert!(turn.check_and_record("timer.set", &args).is_none());
    let pending = turn
        .check_and_record("timer.set", &json!({"minutes":3,"label":"ТАЙМЕР"}))
        .unwrap();
    assert_eq!(pending["ok"], false);
    turn.record_success("timer.set", &args, &json!({"ok":false,"timer":{}}));
    let failed = turn.check_and_record("timer.set", &args).unwrap();
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["deduplicated"], true);
    turn.record_success("timer.set", &args, &json!({"timer":{"label":"Timer 2"}}));
    let confirmed = turn
        .check_and_record("timer.set", &json!({"seconds":180,"label":" timer "}))
        .unwrap();
    assert_eq!(confirmed["ok"], true);
    for proposal in [
        json!({"seconds":181}),
        json!({"seconds":180,"label":"Timer 3"}),
        json!({"seconds":180,"label":"Tea"}),
        json!({"seconds":180,"label":"Pasta"}),
    ] {
        assert!(turn.check_and_record("timer.set", &proposal).is_none());
    }
}
