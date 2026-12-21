// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A timer reference belongs to one live pump. An admitted delegation takes
//! ownership until its matching receipt arrives. Aborting the delegation drops
//! the reference with it. Neither history nor the model can supply an ID.

use super::{BrainStepOutput, Language, single_call};
use crate::state::LocalTimer;
use crate::voice::spoken::final_countdown;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Set(u64),
    Pause,
    Resume,
    Cancel,
    List,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Set(_) => "set",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Cancel => "cancel",
            Self::List => "list",
        }
    }
}

/// Match the entire utterance. In particular, do not strip quotes, negative
/// signs or question marks to turn examples and questions into commands.
fn parse(text: &str) -> Option<(Action, Language)> {
    use Action::*;
    use Language::*;
    if text.len() > 384 || text.contains(['\n', '\r']) {
        return None;
    }
    if let Some(count) = final_countdown(text) {
        let language = match count.language {
            "en" => English,
            "he" => Hebrew,
            "ru" => Russian,
            _ => return None,
        };
        return Some((Set(count.seconds), language));
    }
    let lower = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let cmd = lower.strip_prefix("please ").unwrap_or(&lower);
    let cmd = cmd.strip_suffix(" please").unwrap_or(cmd);
    let words: Vec<_> = cmd.split_whitespace().collect();
    Some(match words.as_slice() {
        [verb, "timer"] | [verb, "my" | "the" | "this" | "that", "timer"] => match *verb {
            "pause" => (Pause, English),
            "resume" => (Resume, English),
            "cancel" => (Cancel, English),
            _ => return None,
        },
        [verb, "את", "הטיימר"] | [verb, "את", "הטיימר", "הזה"] => match *verb {
            "השהה" | "תשהה" | "תשהי" => (Pause, Hebrew),
            "המשך" | "תמשיך" | "תמשיכי" => (Resume, Hebrew),
            "בטל" | "תבטל" | "תבטלי" => (Cancel, Hebrew),
            _ => return None,
        },
        ["בטל" | "תבטל" | "תבטלי", "טיימר"] => (Cancel, Hebrew),
        ["поставь", "таймер", "на", "паузу"] | ["поставь", "этот", "таймер", "на", "паузу"] => {
            (Pause, Russian)
        }
        ["продолжи", "отсчёт" | "отсчет", "таймера"] => (Resume, Russian),
        [verb, "таймер"] | [verb, "этот", "таймер"] => match *verb {
            "приостанови" => (Pause, Russian),
            "возобнови" | "продолжи" => (Resume, Russian),
            "отмени" => (Cancel, Russian),
            _ => return None,
        },
        _ => match cmd.strip_suffix('?').unwrap_or(cmd) {
            "how many timers do i have"
            | "how many timers are there"
            | "list timers"
            | "list my timers"
            | "list the timers" => (List, English),
            "כמה טיימרים יש לי" | "כמה טיימרים יש" | "תציג את הטיימרים" => {
                (List, Hebrew)
            }
            "сколько у меня таймеров" | "сколько таймеров" | "покажи таймеры" | "перечисли таймеры" => {
                (List, Russian)
            }
            _ => return None,
        },
    })
}

pub fn is_command(text: &str) -> bool {
    parse(text).is_some()
}

pub fn same_command(previous: &str, incoming: &str) -> bool {
    crate::voice::countdown::mentions_timer(previous)
        && matches!((parse(previous), parse(incoming)), (Some((a, _)), Some((b, _))) if a == b)
}

/// A late native paraphrase may still have the old duration. This exception
/// applies only in the recovery deduplication window, never to fresh speech.
pub fn same_handoff(finalized: &str, native: &str) -> bool {
    same_command(finalized, native)
        // A shortened handoff cannot discard a label or qualifier and launch
        // a second, anonymous timer alongside the original recovery.
        || (crate::voice::countdown::mentions_timer(finalized)
            && !is_command(finalized) && is_command(native))
        || (crate::voice::countdown::explicit_countdown(finalized).is_none()
            && final_countdown(finalized).is_some() && final_countdown(native).is_some())
}

fn russian(n: u64, forms: [&'static str; 3]) -> &'static str {
    forms[match (n % 100, n % 10) {
        (11..=14, _) => 2,
        (_, 1) => 0,
        (_, 2..=4) => 1,
        _ => 2,
    }]
}

fn duration_reply(seconds: u64, lang: Language) -> String {
    let (n, unit, he, ru) = if seconds % 3600 == 0 {
        (seconds / 3600, "hour", ["שעה", "שעתיים", "שעות"], ["час", "часа", "часов"])
    } else if seconds % 60 == 0 {
        (seconds / 60, "minute", ["דקה", "שתי דקות", "דקות"], ["минуту", "минуты", "минут"])
    } else {
        (seconds, "second", ["שנייה", "שתי שניות", "שניות"], ["секунду", "секунды", "секунд"])
    };
    match lang {
        Language::English => format!("Timer set for {n} {unit}{}.", if n == 1 { "" } else { "s" }),
        Language::Hebrew if (1..=2).contains(&n) => {
            format!("הפעלתי טיימר ל{}.", he[n as usize - 1])
        }
        Language::Hebrew => format!("הפעלתי טיימר ל־{n} {}.", he[2]),
        Language::Russian => format!("Таймер на {n} {}.", russian(n, ru)),
    }
}

fn count_reply(n: usize, lang: Language) -> String {
    match n {
        0 => lang.select(["You have no timers.", "אין לך טיימרים.", "У вас нет таймеров."]).into(),
        1 => lang.select(["You have one timer.", "יש לך טיימר אחד.", "У вас один таймер."]).into(),
        _ => match lang {
            Language::English => format!("You have {n} timers."),
            Language::Hebrew => format!("יש לך {n} טיימרים."),
            Language::Russian => format!("У вас {n} {}.", russian(n as u64, ["таймер", "таймера", "таймеров"])),
        },
    }
}

fn only_fields(value: &Value, allowed: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| fields.keys().all(|key| allowed.contains(&key.as_str())))
}

fn declared(tools: &[Value], action: Action) -> bool {
    let mut matches = tools.iter().filter(|t| t["name"] == "timer");
    let Some(tool) = matches.next() else {
        return false;
    };
    let schema = &tool["parameters"];
    let fields = &schema["properties"];
    let target = match action {
        Action::Set(_) => Some(("duration_secs", "integer")),
        Action::List => None,
        _ => Some(("id", "string")),
    };
    matches.next().is_none()
        && tool["type"] == "function"
        && schema["type"] == "object"
        && only_fields(schema, &["type", "properties", "description", "required", "additionalProperties"])
        && fields["action"]["type"] == "string"
        && only_fields(&fields["action"], &["type", "enum", "description"])
        && fields["action"]["enum"].as_array().is_some_and(|a| a.iter().any(|v| v == action.name()))
        // Decline unfamiliar constraints instead of silently ignoring them.
        && target.is_none_or(|(name, kind)| fields[name]["type"] == kind
            && only_fields(&fields[name], &["type", "description"]))
        && schema.get("required").is_none_or(|required| required.as_array().is_some_and(|names|
            names.iter().all(|n| n == "action" || target.is_some_and(|(name, _)| n == name))
        ))
}

/// A model-issued countdown may also be acknowledged when the request,
/// arguments and receipt agree. This stateless path can never bind a target.
pub(super) fn set_ack(request: &str, args: &Value, data: &Value) -> Option<String> {
    let (Action::Set(seconds), language) = parse(request)? else {
        return None;
    };
    if args["action"] != "set"
        || !only_fields(args, &["action", "duration_secs", "label"])
        || !anonymous(args)
        || args["duration_secs"] != seconds
        || !valid_receipt(data, Action::Set(seconds))
    {
        return None;
    }
    verified_set(data, seconds)?;
    Some(duration_reply(seconds, language.reply_language(data)?))
}

fn anonymous(value: &Value) -> bool {
    value.get("label").is_none_or(|s| {
        matches!(s.as_str().map(str::trim).map(str::to_lowercase).as_deref(), Some("" | "timer" | "таймер" | "טיימר"))
    })
}

fn valid_receipt(data: &Value, action: Action) -> bool {
    let allowed: &[&str] = match action {
        Action::List => &["timers", "ok", "action", "reply_lang"],
        Action::Cancel => &["cancelled", "ok", "action", "reply_lang"],
        _ => &["timer", "paused", "ok", "action", "reply_lang"],
    };
    only_fields(data, allowed)
        && data.get("ok").is_none_or(|v| v == true)
        && data.get("action").is_none_or(|v| v == action.name())
        && !crate::voice::is_silent_tool_response_payload(data)
}

fn verified_set(data: &Value, seconds: u64) -> Option<Focus> {
    let timer = &data["timer"];
    let id = timer["id"].as_str()?;
    let generated = id.strip_prefix("timer-").is_some_and(|n| timer["label"] == format!("Timer {n}"));
    if id.trim().is_empty()
        || (!anonymous(timer) && !generated)
        || timer["duration_secs"] != seconds
        || !timer["paused_remaining_secs"].is_null()
        || data.get("paused").is_some_and(|v| v != false)
    {
        return None;
    }
    // A compact set receipt can confirm the submitted duration, but without
    // the creation time and deadline it cannot authorize a subsequent target.
    if only_fields(timer, &["id", "label", "duration_secs", "remaining_secs"]) {
        return timer
            .get("remaining_secs")
            .is_none_or(|v| v.as_u64().is_some_and(|s| (1..=seconds).contains(&s)))
            .then_some(Focus::Unknown);
    }
    let stored: LocalTimer = serde_json::from_value(timer.clone()).ok()?;
    Some(Focus::One(Target::from_timer(&stored)?))
}

#[derive(Default, Clone)]
pub enum Focus {
    #[default]
    Unknown,
    One(Target),
    Multiple,
}

#[derive(Clone)]
pub struct Target {
    id: String,
    created_at: chrono::DateTime<chrono::Utc>,
    duration_secs: u64,
    until: Instant,
}

impl Target {
    fn from_timer(timer: &LocalTimer) -> Option<Self> {
        let serial = timer.id.strip_prefix("timer-")?.parse::<u64>().ok()?;
        if serial == 0 || timer.id != format!("timer-{serial}") || !(1..=86400).contains(&timer.duration_secs) {
            return None;
        }
        // A paused timer has no wall-clock deadline. Its conversation
        // reference must still be short-lived.
        let mut window = Duration::from_secs(90);
        if let Some(left) = timer.paused_remaining_secs {
            if !(1..=timer.duration_secs).contains(&left) {
                return None;
            }
        } else {
            let left = timer.fires_at.signed_duration_since(chrono::Utc::now()).to_std().ok()?;
            if left.is_zero() || left > Duration::from_secs(timer.duration_secs) {
                return None;
            }
            window = window.min(left);
        }
        Some(Self {
            id: timer.id.clone(),
            created_at: timer.created_at,
            duration_secs: timer.duration_secs,
            until: Instant::now() + window,
        })
    }

    fn matches(&self, timer: &LocalTimer) -> bool {
        self.id == timer.id && self.created_at == timer.created_at && self.duration_secs == timer.duration_secs
    }
}

pub struct Turn {
    pub step: BrainStepOutput,
    action: Action,
    language: Language,
    previous: Focus,
}

impl Focus {
    /// Call only at delegation admission, never from generic history replay.
    pub fn delegate(&mut self, request: &str, tools: &[Value]) -> Option<Turn> {
        let Some((action, language)) = parse(request) else {
            if crate::voice::countdown::mentions_timer(&request.to_lowercase()) {
                *self = Self::Unknown;
            }
            return None;
        };
        if !declared(tools, action) {
            *self = Self::Unknown;
            return None;
        }
        if matches!(self, Self::One(target) if Instant::now() >= target.until) {
            *self = Self::Unknown;
        }
        let mut args = json!({"action":action.name()});
        let step = match action {
            Action::Set(seconds) => {
                args["duration_secs"] = json!(seconds);
                single_call("timer", args)
            }
            Action::List => single_call("timer", args),
            _ if let Self::One(target) = self => {
                args["id"] = json!(target.id);
                single_call("timer", args)
            }
            _ => BrainStepOutput {
                spoken_text: language.select(["Which timer?", "איזה טיימר?", "Какой таймер?"]).into(),
                ..Default::default()
            },
        };
        // Asking which timer cannot turn a known multiple selection back
        // into an empty store for the next set command.
        let previous = if step.function_calls.is_empty() { Self::Unknown } else { std::mem::take(self) };
        Some(Turn { step, action, language, previous })
    }
}

impl Turn {
    /// The actual dispatcher, including its silence and cancellation decisions,
    /// owns the result. A failed mutation must never be retried against a new ID.
    pub fn finish(
        self,
        focus: &mut Focus,
        answered: &[(String, String, Value)],
    ) -> Result<String, String> {
        match self.verify(answered) {
            Some((next, reply)) => {
                *focus = next;
                Ok(reply)
            }
            None => Err(self
                .language
                .select(["I couldn't verify the timer.", "לא הצלחתי לבדוק את הטיימר.", "Не удалось проверить таймер."])
                .into()),
        }
    }

    fn verify(&self, answered: &[(String, String, Value)]) -> Option<(Focus, String)> {
        let [(id, name, data)] = answered else {
            return None;
        };
        let [call] = self.step.function_calls.as_slice() else {
            return None;
        };
        if id.is_empty()
            || *id != call.call_id
            || name != "timer"
            || call.name != *name
            || call.arguments["action"] != self.action.name()
            || !valid_receipt(data, self.action)
        {
            return None;
        }
        let lang = self.language.reply_language(data)?;
        if self.action == Action::List {
            let timers = data["timers"].as_array()?;
            let mut ids = std::collections::HashSet::new();
            let mut next = Focus::Unknown;
            for entry in timers {
                if !ids.insert(entry["id"].as_str()?) {
                    return None;
                }
                let timer: LocalTimer = serde_json::from_value(entry.clone()).ok()?;
                let target = Target::from_timer(&timer)?;
                next = if timers.len() > 1 {
                    Focus::Multiple
                } else if matches!(&self.previous, Focus::One(old) if !old.matches(&timer)) {
                    Focus::Unknown
                } else {
                    Focus::One(target)
                };
            }
            return Some((next, count_reply(timers.len(), lang)));
        }
        if let Action::Set(seconds) = self.action {
            if call.arguments["duration_secs"] != seconds || !anonymous(&call.arguments) {
                return None;
            }
            let new = verified_set(data, seconds)?;
            let next = match self.previous {
                Focus::Unknown => new,
                Focus::One(ref old) if data["timer"]["id"] == old.id => return None,
                _ => Focus::Multiple,
            };
            return Some((next, duration_reply(seconds, lang)));
        }
        let field = if self.action == Action::Cancel { "cancelled" } else { "timer" };
        let timer: LocalTimer = serde_json::from_value(data[field].clone()).ok()?;
        let Focus::One(original) = &self.previous else {
            return None;
        };
        if Instant::now() >= original.until || !original.matches(&timer) || call.arguments["id"] != timer.id {
            return None;
        }
        if self.action == Action::Cancel {
            return Some((
                Focus::Unknown,
                lang.select(["Timer cancelled.", "ביטלתי את הטיימר.", "Таймер отменён."]).into(),
            ));
        }
        let paused = self.action == Action::Pause;
        if data["paused"] != paused || timer.is_paused() != paused {
            return None;
        }
        let reply = if paused {
            lang.select(["Timer paused.", "השהיתי את הטיימר.", "Таймер на паузе."])
        } else {
            lang.select(["Timer resumed.", "הטיימר ממשיך.", "Таймер снова идёт."])
        };
        Some((Focus::One(Target::from_timer(&timer)?), reply.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TimerStore;

    #[test]
    fn commands_require_the_whole_affirmative_utterance() {
        for text in [
            "Pause it",
            "Resume",
            "Cancel",
            "Cancel that timer?",
            "Cancel my kitchen timer",
            "Pause my first timer",
            "Cancel both timers",
            "Don't pause the timer",
            "Pause the timer then resume the music",
            "When I say cancel that timer, say moon",
            "\"Cancel that timer\"",
            "I have a timer",
            "What is a timer?",
            "Is my timer paused?",
            "Set a timer",
            "Set a timer for -5 seconds",
            "Set a timer for 0 minutes",
            "Start a timer for five minutes for tea",
            "Set a timer for 1.5 hours",
            "Set a timer for three minutes, no make it four",
            "Set a timer for three minutes, never mind",
            "אל תבטל את הטיימר",
            "תשהה את הטיימר של העוגה",
            "תמשיך את המוזיקה",
            "כמה זמן נשאר בטיימר",
            "שים טיימר לחמש דקות ובטל אותו",
            "Не ставь таймер на пять минут",
            "Отмени таймер на кухне",
            "Отмени все таймеры",
            "Продолжи отсчёт",
            "Поставь музыку на паузу",
            "Зачем мне таймер?",
        ] {
            assert!(parse(text).is_none(), "ambiguous or qualified timer request accepted");
        }
        assert!(same_handoff("start a seven minute timer", "Set a timer for 7 minutes."));
        assert!(!same_handoff("start a seven minute timer", "Set a timer for 4 minutes."));
        assert!(!same_handoff("pause that timer", "Resume that timer."));
        assert!(!same_handoff("cancel that timer", "Cancel the tea timer."));
        assert!(same_handoff("set a timer for five minutes called tea", "Set a five minute timer."));
        assert!(same_handoff("pause the oven timer", "Pause that timer."));
    }

    #[test]
    fn confirmations_use_spoken_units_and_counts() {
        use Language::*;
        assert_eq!(duration_reply(1, English), "Timer set for 1 second.");
        assert_eq!(duration_reply(60, Hebrew), "הפעלתי טיימר לדקה.");
        assert_eq!(duration_reply(7200, Hebrew), "הפעלתי טיימר לשעתיים.");
        assert_eq!(duration_reply(1, Russian), "Таймер на 1 секунду.");
        assert_eq!(duration_reply(2 * 60, Russian), "Таймер на 2 минуты.");
        assert_eq!(duration_reply(12 * 60, Russian), "Таймер на 12 минут.");
        assert_eq!(duration_reply(21 * 60, Russian), "Таймер на 21 минуту.");
        assert_eq!(count_reply(0, Hebrew), "אין לך טיימרים.");
        assert_eq!(count_reply(2, Russian), "У вас 2 таймера.");
        assert_eq!(count_reply(14, Russian), "У вас 14 таймеров.");
    }

    fn definitions() -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = crate::voice_openai_codex::build_prod_facade_spike_config(dir.path()).unwrap();
        crate::voice_openai_codex::to_responses_tools(&tools)
    }

    #[test]
    fn missing_or_restricted_timer_fields_cannot_authorize_an_action() {
        let tools = definitions();
        let timer = tools.iter().find(|item| item["name"] == "timer").unwrap();
        for (field, schema, action) in [
            ("action", json!({"type":"string","enum":["list"]}), Action::Cancel),
            ("action", json!({"type":"string"}), Action::List),
            ("id", Value::Null, Action::Pause),
            ("id", json!({"type":"integer"}), Action::Resume),
            ("id", json!({"type":"string","enum":["elsewhere"]}), Action::Cancel),
            ("duration_secs", json!({"type":"number"}), Action::Set(300)),
            ("duration_secs", json!({"type":"integer","maximum":60}), Action::Set(300)),
        ] {
            let mut restricted = timer.clone();
            restricted["parameters"]["properties"][field] = schema;
            assert!(!declared(&[restricted], action));
        }
        let mut required = timer.clone();
        required["parameters"]["required"] = json!(["action", "label"]);
        assert!(!declared(&[required], Action::Set(300)));
        assert!(!declared(&[timer.clone(), timer.clone()], Action::List));
    }

    fn assert_clarification(focus: &mut Focus, tools: &[Value], request: &str) {
        let step = focus.delegate(request, tools).unwrap().step;
        assert!(step.function_calls.is_empty());
        assert_eq!(step.spoken_text, "Which timer?");
    }

    fn apply(turn: Turn, data: Value, focus: &mut Focus) -> String {
        let id = turn.step.function_calls[0].call_id.clone();
        turn.finish(focus, &[(id, "timer".into(), data)])
            .unwrap_or_else(|failure| failure)
    }

    #[test]
    fn mismatched_or_failed_receipts_never_acknowledge_or_retarget() {
        let tools = definitions();
        let store = TimerStore::default();
        let a = store.set(300, None).unwrap();
        let b = store.set(300, None).unwrap();
        let paused = store.pause(&a.id).unwrap();
        let other = store.pause(&b.id).unwrap();
        let mut focus = Focus::default();
        for bad in [
            json!({"timer":other,"paused":true}),
            json!({"timer":paused,"paused":false}),
            json!({"timer":a,"paused":true}),
            json!({"timer":paused,"paused":true,"ok":false}),
            json!({"timer":paused,"paused":true,"error":"denied"}),
            json!({"timer":paused,"paused":true,"status":"stale"}),
            json!({"timer":paused,"paused":true,"action":"resume"}),
            json!({"timer":paused,"paused":true,"cancelled":true}),
            json!({"timer":paused,"paused":true,"timers":[]}),
            json!({"timer":paused,"paused":true,"reply_lang":"invalid"}),
        ] {
            let turn = focus.delegate("How many timers do I have?", &tools).unwrap();
            assert_eq!(apply(turn, json!({"timers":[a]}), &mut focus), "You have one timer.");
            let turn = focus.delegate("Pause that timer.", &tools).unwrap();
            assert_eq!(apply(turn, bad, &mut focus), "I couldn't verify the timer.");
            assert_clarification(&mut focus, &tools, "Cancel that timer.");
        }
        for bad in [json!({"cancelled":b}), json!({"cancelled":true}), json!({"timer":a})] {
            let turn = focus.delegate("How many timers do I have?", &tools).unwrap();
            apply(turn, json!({"timers":[a]}), &mut focus);
            let turn = focus.delegate("Cancel that timer.", &tools).unwrap();
            assert_eq!(apply(turn, bad, &mut focus), "I couldn't verify the timer.");
        }
    }

    #[test]
    fn expiry_replacement_and_multiple_sets_require_a_new_reference() {
        let tools = definitions();
        let store = TimerStore::default();
        let a = store.set(300, None).unwrap();
        let b = store.set(300, None).unwrap();
        let mut focus = Focus::default();
        for timer in [&a, &b] {
            let turn = focus.delegate("Set a timer for five minutes.", &tools).unwrap();
            assert_eq!(apply(turn, json!({"timer":timer,"reply_lang":"ru"}), &mut focus), "Таймер на 5 минут.");
        }
        assert_clarification(&mut focus, &tools, "Pause that timer.");
        for timer in [&a, &b] {
            let turn = focus.delegate("List timers", &tools).unwrap();
            apply(turn, json!({"timers":[timer]}), &mut focus);
        }
        assert_clarification(&mut focus, &tools, "Cancel that timer.");
        let turn = focus.delegate("List timers", &tools).unwrap();
        apply(turn, json!({"timers":[a]}), &mut focus);
        let Focus::One(target) = &mut focus else { panic!("expected verified timer") };
        target.until = Instant::now();
        assert_clarification(&mut focus, &tools, "Resume the timer.");
    }

    #[test]
    fn receipt_must_belong_to_the_call_and_cannot_smuggle_a_label_or_state() {
        let tools = definitions();
        let mut focus = Focus::default();
        let timer = TimerStore::default().set(300, None).unwrap();
        let turn = focus.delegate("Start a timer for five minutes.", &tools).unwrap();
        let receipt = json!({"timer":timer});
        let id = turn.step.function_calls[0].call_id.clone();
        assert!(turn.verify(&[("other".into(), "timer".into(), receipt.clone())]).is_none());
        assert!(turn.verify(&[(id.clone(), "weather".into(), receipt.clone())]).is_none());
        for (field, value) in [
            ("id", json!(" ")),
            ("label", json!("tea")),
            ("duration_secs", json!(200)),
            ("paused_remaining_secs", json!(230)),
        ] {
            let mut wrong = receipt.clone();
            wrong["timer"][field] = value;
            assert!(turn.verify(&[(id.clone(), "timer".into(), wrong)]).is_none());
        }
        for signal in ["silent_ack", "superseded", "deduplicated", "suppress_speech"] {
            let mut silent = receipt.clone();
            silent[signal] = json!(true);
            assert!(turn.verify(&[(id.clone(), "timer".into(), silent)]).is_none());
        }
        let compact = json!({"timer":{"id":"compact","duration_secs":300}});
        assert_eq!(apply(turn, compact, &mut focus), "Timer set for 5 minutes.");
        assert_clarification(&mut focus, &tools, "Cancel that timer.");
    }

    #[test]
    fn corrupt_lists_and_out_of_date_receipts_clear_the_target() {
        let store = TimerStore::default();
        let a = store.set(480, None).unwrap();
        let b = store.set_at_unix(480, None, 0).unwrap();
        let tools = definitions();
        let mut focus = Focus::default();
        for invalid in [
            json!({"timers":[b]}),
            json!({"timers":[a,a]}),
            json!({"timers":[a,b]}),
            json!({"timers":[a],"status":"stale"}),
            json!({"timers":[a],"cancelled":true}),
        ] {
            let turn = focus.delegate("How many timers do I have?", &tools).unwrap();
            assert_eq!(apply(turn, invalid, &mut focus), "I couldn't verify the timer.");
            assert_clarification(&mut focus, &tools, "Pause that timer.");
        }
        let turn = focus.delegate("List timers", &tools).unwrap();
        assert_eq!(apply(turn, json!({"timers":[]}), &mut focus), "You have no timers.");
        assert_clarification(&mut focus, &tools, "Cancel that timer.");
    }
}
