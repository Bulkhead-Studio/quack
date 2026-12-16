// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Final spoken constraints on a proposed tool action. This module cannot
//! initiate effects or change tool families. It only resolves complete simple
//! requests. Open-ended, combined and qualified requests stay with the model.

use super::countdown::{Countdown, explicit_countdown, mentions_timer};
use serde_json::{Value, json};

/// Applies only to a provisional native handoff. A final releases it immediately.
pub const REVISION_WAIT_MS: u64 = 400;

pub fn key(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Only complete sound questions about known local subjects qualify. New sounds,
/// remixes, comparisons and imaginary animals stay on the creative path.
pub(crate) fn sound(key: &str) -> Option<Value> {
    let words: Vec<_> = key.split_whitespace().collect();
    let (noun, lang) = match words.as_slice() {
        ["what", "does", "a" | "an" | "the", noun, "sound", "like"]
        | [
            "what",
            "sound" | "noise",
            "does",
            "a" | "an" | "the",
            noun,
            "make",
        ]
        | ["play", "a" | "the", noun, "sound"]
        | ["play", "the", "sound", "of", "a" | "an" | "the", noun] => (*noun, "en"),
        ["איזה", "קול" | "צליל", "עושה", noun]
        | ["איך", "עושה" | "נשמע" | "נשמעת", noun]
        | ["תשמיע" | "השמע", "קול" | "צליל", "של", noun]
        | ["תשמיע" | "השמע", "לי", "קול" | "צליל", "של", noun] => (*noun, "he"),
        [
            "как",
            "говорит" | "звучит" | "кричит" | "мяукает" | "лает",
            noun,
        ]
        | ["какой", "звук", "издаёт" | "издает", noun] => (*noun, "ru"),
        ["включи" | "проиграй", "звук", noun] => (*noun, "ru"),
        _ => return None,
    };
    let subject = crate::sounds_pipeline::builtin_sound_subject(noun)?;
    Some(json!({"action":"play","subject":subject,"lang":lang}))
}

/// A correction must name a complete replacement, including the time unit.
/// Do not turn "1.5" into "15" or interpret a second, independent command.
pub(crate) fn final_countdown(raw: &str) -> Option<Countdown> {
    if let Some(timer) = explicit_countdown(raw) {
        return Some(timer);
    }
    if raw.len() > 384 || raw.contains(['?', ';']) {
        return None;
    }
    let text = raw
        .to_lowercase()
        .replace([',', '—'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for marker in [
        " no make it ",
        " actually make it ",
        " sorry make it ",
        " actually ",
        " i mean ",
        " לא בעצם ",
        " סליחה ",
        " בעצם ",
        " нет лучше ",
        " нет давай ",
        " точнее ",
    ] {
        if let Some((head, replacement)) = text.split_once(marker)
            && let Some(first) = explicit_countdown(head)
        {
            let replacement = match first.language {
                "en" => format!("set a timer for {replacement}"),
                "he" => format!("שים טיימר {replacement}"),
                "ru" => format!(
                    "поставь таймер на {}",
                    replacement.strip_prefix("на ").unwrap_or(replacement)
                ),
                _ => return None,
            };
            return explicit_countdown(&replacement);
        }
    }
    None
}

fn final_sound(normal: &str) -> Option<Value> {
    if let Some(args) = sound(normal) {
        return Some(args);
    }
    for marker in [
        " no ",
        " sorry ",
        " actually ",
        " i mean ",
        " לא ",
        " סליחה ",
        " בעצם ",
        " нет лучше ",
        " нет ",
        " точнее ",
    ] {
        if let Some((head, correction)) = normal.split_once(marker)
            && let Some(first) = sound(head)
        {
            if let Some(second) = sound(correction) {
                return Some(second);
            }
            let replacement = match first["lang"].as_str()? {
                "en" => format!("play {correction}"),
                "he" => format!("תשמיע קול {correction}"),
                "ru" => format!("включи звук {correction}"),
                _ => return None,
            };
            return sound(&replacement);
        }
    }
    None
}

pub fn may_be_revised(text: &str) -> bool {
    text.len() <= 384
        && (mentions_timer(&text.to_lowercase())
            || final_sound(&key(text)).is_some()
            || crate::music_cache::extract_play_intent(text).is_some())
}

pub(crate) fn veto_countdown(text: &str) -> bool {
    let normal = key(text);
    mentions_timer(&normal)
        && [
            "don t ",
            "do not ",
            "dont ",
            "never ",
            "please don t ",
            "please do not ",
            "אל ",
            "בבקשה אל ",
            "не ",
            "пожалуйста не ",
        ]
        .iter()
        .any(|prefix| normal.starts_with(prefix))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Unchanged,
    Corrected,
    Withdrawn,
}

/// Check an already authorized, proposed action against the *final* words.
/// The caller must still apply schema, policy, principal and ownership checks.
pub fn reconcile(name: &str, args: &mut Value, heard: &str) -> Decision {
    if !args.is_object() || heard.is_empty() || heard.len() > 512 {
        return Decision::Unchanged;
    }
    if name == "timer.set" || (name == "timer" && args["action"] == "set") {
        if veto_countdown(heard) {
            return Decision::Withdrawn;
        }
        if let Some(count) = final_countdown(heard)
            && let Some(secs @ 1..=86400) = args["duration_secs"].as_u64()
            && secs != count.seconds
        {
            args["duration_secs"] = json!(count.seconds);
            return Decision::Corrected;
        }
    } else if (name == "sounds.play" || (name == "sounds" && args["action"] == "play"))
        && let Some(request) = final_sound(&key(heard))
        && args["subject"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        && (args["subject"] != request["subject"] || args.get("qualifier").is_some())
    {
        args["subject"] = request["subject"].clone();
        args["lang"] = request["lang"].clone();
        args.as_object_mut().unwrap().remove("qualifier");
        return Decision::Corrected;
    }
    Decision::Unchanged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrections_require_complete_same_domain_requests() {
        for (sentence, expected) in [
            ("Set a timer for four minutes, I mean fifteen seconds.", 15),
            ("תפעיל טיימר לשלוש דקות, לא, בעצם ארבע דקות.", 240),
            (
                "Поставь таймер на три минуты, нет, лучше на четыре минуты.",
                240,
            ),
        ] {
            assert_eq!(final_countdown(sentence).unwrap().seconds, expected);
        }
        for uncertain in [
            "Set a timer for three minutes, actually 1.5 minutes",
            "Set a timer for three minutes, actually five",
            "Set a timer for three minutes and another one for four minutes",
            "I was thinking of three minutes, actually four minutes",
            "Поставь таймер на три минуты и ещё один на четыре минуты",
            "Don't set a timer for five minutes",
        ] {
            assert!(final_countdown(uncertain).is_none());
        }
        for line in [
            "Play a cat sound, sorry, a horse sound!",
            "תשמיע קול של חתול, סליחה, של סוס.",
            "Включи звук кошки, нет, лучше лошади.",
        ] {
            let mut args = json!({"action":"play","subject":"cat","qualifier":"wild"});
            assert_eq!(reconcile("sounds", &mut args, line), Decision::Corrected);
            assert_eq!(args["subject"], "horse");
            assert_eq!(args.get("qualifier"), None);
        }
        for other in [
            "Play a cat sound and a cow sound",
            "A horse sound",
            "Play a horse sound in a cave",
            "Don't play a horse sound",
        ] {
            let mut args = json!({"action":"play","subject":"cat","qualifier":"wild"});
            assert_eq!(reconcile("sounds", &mut args, other), Decision::Unchanged);
        }
        let mut group = json!({"action":"play","query":"Paper Moon"});
        assert_eq!(
            reconcile("music", &mut group, "Play a cat sound"),
            Decision::Unchanged
        );
    }
}
