// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A time or temperature question is narrower than the tool it uses.
//! Transports check the entire question, exact call and real result so the
//! live assistant voice speaks the grounded reading without extra LLM turns.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Language {
    English,
    Hebrew,
    Russian,
}

impl Language {
    pub(crate) fn select(self, options: [&'static str; 3]) -> &'static str {
        options[match self {
            Self::English => 0,
            Self::Hebrew => 1,
            Self::Russian => 2,
        }]
    }

    pub(crate) fn reply_language(self, data: &Value) -> Option<Self> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Question {
    Clock(Language),
    Temperature(Language),
}

pub(crate) enum Reading {
    Clock(Language, u8, u8),
    Temperature(Language, i32, &'static str),
}

impl Question {
    /// Without new speech, a translated handoff may claim an existing
    /// answer. It cannot choose the language for a new one.
    pub(crate) fn same_handoff(first: &str, second: &str) -> bool {
        matches!((Self::parse(first), Self::parse(second)), (Some(a), Some(b)) if a.name() == b.name())
    }

    pub(crate) fn parse(key: &str) -> Option<Self> {
        use Question::*;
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
            | "tell me what time it is" => Clock(English),
            "מה השעה" | "מה השעה עכשיו" | "תגיד לי מה השעה" | "כמה השעה" => {
                Clock(Hebrew)
            }
            "который час"
            | "сколько времени"
            | "сколько сейчас времени"
            | "который сейчас час"
            | "скажи сколько времени"
            | "сколько время" => Clock(Russian),
            "what s the temperature"
            | "what is the temperature"
            | "what s the temperature outside"
            | "what is the temperature outside"
            | "how warm is it outside"
            | "how hot is it outside"
            | "how cold is it outside"
            | "what s the current temperature" => Temperature(English),
            "מה הטמפרטורה בחוץ"
            | "מה הטמפרטורה"
            | "כמה מעלות"
            | "כמה מעלות עכשיו"
            | "כמה מעלות בחוץ"
            | "וכמה מעלות בחוץ" => Temperature(Hebrew),
            "сколько градусов на улице"
            | "сколько градусов сейчас"
            | "сколько сейчас градусов"
            | "какая температура на улице"
            | "сколько градусов" => Temperature(Russian),
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Clock(_) => "clock_now",
            Self::Temperature(_) => "weather",
        }
    }

    pub(crate) fn arguments(self) -> Value {
        match self {
            Self::Clock(_) => json!({}),
            Self::Temperature(_) => json!({"action":"get"}),
        }
    }

    pub(crate) fn matches(self, name: &str, args: &Value) -> bool {
        self.name() == name && self.arguments() == *args
    }

    pub(crate) fn read(self, data: &Value) -> Option<Reading> {
        if data.get("ok").is_some_and(|v| v != true)
            || data.get("status").is_some()
            || data.get("error").is_some()
            || super::is_silent_tool_response_payload(data)
        {
            return None;
        }
        match self {
            Self::Clock(language) => {
                let (h, m) = data["time_24h"].as_str()?.split_once(':')?;
                if h.len() != 2
                    || m.len() != 2
                    || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let (h @ 0..=23, m @ 0..=59) = (h.parse::<u8>().ok()?, m.parse::<u8>().ok()?)
                else {
                    return None;
                };
                Some(Reading::Clock(language.reply_language(data)?, h, m))
            }
            Self::Temperature(language) => {
                let value = data["temperature"].as_f64()?;
                if data["available"] != true
                    || data["is_home"] != true
                    || !(-150.0..=180.0).contains(&value)
                {
                    return None;
                }
                let unit = match data["unit"].as_str()? {
                    "°C" => "°C",
                    "°F" => "°F",
                    _ => return None,
                };
                Some(Reading::Temperature(
                    language.reply_language(data)?,
                    value.round() as i32,
                    unit,
                ))
            }
        }
    }
}

impl Reading {
    pub(crate) fn caption(&self) -> String {
        match *self {
            Self::Clock(lang, h, m) => {
                let prefix = lang.select(["It's", "השעה", "Сейчас"]);
                format!("{prefix} {h}:{m:02}.")
            }
            Self::Temperature(lang, t, unit) => {
                let prefix = lang.select(["It's", "בחוץ", "На улице"]);
                format!("{prefix} {t}{unit}.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Language::*, *};

    #[test]
    fn clock_boundaries_and_signed_temperatures_are_grounded() {
        for language in [English, Hebrew, Russian] {
            let clock = Question::Clock(language);
            for (time, hour) in [
                ("00:00", 0),
                ("07:05", 7),
                ("12:00", 12),
                ("19:05", 19),
                ("23:59", 23),
            ] {
                let reading = clock.read(&json!({"time_24h":time})).unwrap();
                assert!(
                    reading
                        .caption()
                        .ends_with(&format!("{hour}:{}.", &time[3..]))
                );
            }
            let outside = Question::Temperature(language);
            let temperature = |n| {
                outside
                    .read(&json!({"temperature":n, "unit":"°C",
                "available":true, "is_home":true}))
                    .unwrap()
            };
            let cold = temperature(-1.6);
            assert!(cold.caption().ends_with("-2°C."));
            assert!(temperature(2.0).caption().ends_with("2°C."));
            assert!(outside.read(&json!({"temperature":20.0,"unit":"°F","available":true,"is_home":true})).unwrap().caption().ends_with("20°F."));
        }
    }
}
