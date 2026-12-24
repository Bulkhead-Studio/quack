// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Final spoken constraints on a proposed tool action. This module cannot
//! initiate effects or change tool families. It only resolves complete simple
//! requests. Open-ended, combined and qualified requests stay with the model.

use super::countdown::{Countdown, explicit_countdown, mentions_timer};
use serde_json::{Value, json};

/// Allow a streamed question or provisional native action to be corrected.
pub const REVISION_WAIT_MS: u64 = 400;

pub fn key(text: &str) -> String {
    // Pointing and stress belong to the letter. Providers vary both those
    // marks and Russian е/ё spelling, even within the same spoken request.
    crate::asr_filter::asr_match_text(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
        .replace('ё', "е")
}

mod game;
mod transport;
pub use game::WordGame;
pub use transport::{Transport, constrain_transport, transport};

#[derive(PartialEq)]
enum Narration {
    Alone,
    WithPlayback,
}

/// A story in a title is not a request for narration. Even a narrator may
/// receive a separate playback instruction. Only suppress tool recovery
/// when the narration is the whole request.
fn narration(text: &str) -> Option<Narration> {
    if text.len() > 1024 {
        return None;
    }
    let s = format!(" {} ", key(text));
    if ![" story ", " tale ", " סיפור ", " историю ", " сказку "]
        .iter()
        .any(|word| s.contains(word))
        || ![
            " tell ",
            " read ",
            " narrate ",
            " make up ",
            " ספר ",
            " ספרי ",
            " תספר ",
            " תספרי ",
            " תקרא ",
            " תקראי ",
            " расскажи ",
            " прочитай ",
            " придумай ",
        ]
        .iter()
        .any(|word| s.contains(word))
        || ![
            " voice only ",
            " just with your voice ",
            " only your voice ",
            " no screen ",
            " without the screen ",
            " leave the screen alone ",
            " out loud ",
            " בקול בלבד ",
            " רק בקול ",
            " בלי מסך ",
            " בלי לשנות את המסך ",
            " בלי להראות ",
            " только голосом ",
            " вслух ",
            " без экрана ",
            " не показывай ",
            " ничего на экране ",
        ]
        .iter()
        .any(|w| s.contains(w))
    {
        return None;
    }

    // Match a command at the start of a clause, not a character in the
    // story playing music, a negated command or a mention of the subject.
    let playback = |clause: &str| {
        let clause = clause.trim_start();
        let request = ["please ", "בבקשה ", "пожалуйста "]
            .iter()
            .find_map(|prefix| clause.strip_prefix(prefix))
            .unwrap_or(clause);
        crate::music_cache::playback_target(request).is_some()
    };
    let separate = playback(&s)
        || [
            " and ",
            " then ",
            " и ",
            " потом ",
            " затем ",
            " ו",
            " ואז ",
        ]
        .iter()
        .any(|sep| {
            s.match_indices(sep)
                .any(|(pos, _)| playback(&s[pos + sep.len()..]))
        });
    Some(if separate {
        Narration::WithPlayback
    } else {
        Narration::Alone
    })
}

pub fn spoken_story(text: &str) -> bool {
    narration(text) == Some(Narration::Alone)
}

pub fn story_effect(name: &str, args: &Value, heard: &str) -> bool {
    match name {
        "sounds" | "music" | "youtube" => {
            matches!(
                args["action"].as_str(),
                Some("play" | "replay" | "different" | "create" | "remix" | "ambient" | "discover")
            ) && spoken_story(heard)
        }
        "sounds.play" | "sounds.create" | "sounds.replay" | "music.play" | "youtube.play" => {
            spoken_story(heard)
        }
        "canvas_show" | "canvas_interact" | "canvas_close" | "canvas.show" | "canvas.interact"
        | "canvas.close" | "screen_act" | "screen.act" | "app_open" | "app.open" => {
            narration(heard).is_some()
        }
        _ => false,
    }
}

/// Exact spoken aliases for unqualified stock subjects. Never stem arbitrary
/// nouns or search pack titles here: a variant needs the backend's resolver.
pub(crate) fn local_sound_subject(noun: &str) -> Option<&'static str> {
    match noun {
        "גיטרה" | "גיטרות" | "guitar" | "guitars" | "гитара" | "гитары" => Some("guitar"),
        "תוף" | "תופים" | "drum" | "drums" | "барабан" | "барабаны" => Some("drums"),
        "כלבים" | "dogs" => Some("dog"),
        "חתולים" | "חתולות" | "cats" => Some("cat"),
        "פרות" | "cows" => Some("cow"),
        "ברווזים" | "ducks" => Some("duck"),
        "תרנגולים" | "roosters" | "cockerels" => Some("rooster"),
        "תרנגולות" | "hens" | "chickens" => Some("chicken"),
        "turkeys" => Some("turkey"),
        "סוסים" | "horses" => Some("horse"),
        "כבשים" => Some("sheep"),
        "חזירים" | "pigs" => Some("pig"),
        "אריות" | "lions" => Some("lion"),
        "פילים" | "elephants" => Some("elephant"),
        "צפרדעים" | "frogs" => Some("frog"),
        "ינשופים" | "owls" => Some("owl"),
        "זאבים" | "wolves" => Some("wolf"),
        "דובים" | "bears" => Some("bear"),
        "קופים" | "monkeys" => Some("monkey"),
        _ => crate::sounds_pipeline::builtin_sound_subject(noun),
    }
}

/// Only complete sound questions about known local subjects qualify. New sounds,
/// remixes, comparisons and imaginary animals stay on the creative path.
fn sound(key: &str) -> Option<Value> {
    let (noun, lang) = sound_request(key)?;
    let subject = local_sound_subject(noun)?;
    Some(json!({"action":"play","subject":subject,"lang":lang}))
}

fn sound_request(key: &str) -> Option<(&str, &'static str)> {
    let words: Vec<_> = key.split_whitespace().collect();
    let (noun, lang) = match words.as_slice() {
        ["what", "does", "a" | "an" | "the", noun, "sound", "like"]
        | ["how", "does", "a" | "an" | "the", noun, "sound"]
        | ["what", "do", noun, "sound", "like"]
        | [
            "what",
            "sound" | "noise",
            "does",
            "a" | "an" | "the",
            noun,
            "make",
        ]
        | ["play", "a" | "an" | "the", noun, "sound"]
        | ["play", "the", "sound", "of", "a" | "an" | "the", noun] => (*noun, "en"),
        ["איזה" | "ואיזה", "קול" | "צליל", "עושה", noun]
        | ["איך" | "ואיך", "עושה" | "נשמע" | "נשמעת" | "נשמעים" | "נשמעות", noun]
        | ["מה" | "ומה", "הקול" | "הצליל", "של", noun]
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
    Some((noun, lang))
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

enum SoundIntent {
    Play(Value),
    Verify {
        noun: String,
        qualifier: Option<String>,
    },
    Withdrawn,
    Other,
}

/// Share the same grounded selection between a local proposal and the
/// dispatcher's final check. A withdrawn command cannot authorize its prefix.
fn sound_intent(text: &str) -> SoundIntent {
    use SoundIntent::*;
    let text = text.trim();
    if text.len() > 384 || text.contains([';', '\n', '\r']) {
        return Other;
    }
    let normal = key(text);
    let quoted = text.starts_with(['"', '\'', '“', '‘', '«', '„', '‹']);
    if let Some(args) = sound(&normal) {
        return if quoted { Withdrawn } else { Play(args) };
    }
    for marker in [
        " no actually ",
        " no i mean ",
        " no ",
        " sorry ",
        " actually ",
        " i mean ",
        " לא בעצם ",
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
            if quoted {
                return Withdrawn;
            }
            // "לא של כלב" excludes the dog. Require a full command or an
            // unambiguous revision marker before supplying an omitted verb.
            let elliptical = marker != " לא ";
            return first["lang"]
                .as_str()
                .and_then(|lang| corrected_sound(lang, correction, elliptical))
                .unwrap_or(Withdrawn);
        }
    }
    Other
}

/// INVARIANT: only a known, unqualified sound can trigger local playback.
/// A catalog or qualified correction needs a matching provider proposal.
fn corrected_sound(lang: &str, correction: &str, elliptical: bool) -> Option<SoundIntent> {
    let (lead, close): (&[&[&str]], &[&str]) = match lang {
        "en" => (
            &[
                &["wait"],
                &["actually"],
                &["please"],
                &["i", "mean"],
                &["i", "meant"],
                &["make", "it"],
                &["can", "you"],
                &["could", "you"],
            ],
            &["please", "instead"],
        ),
        "he" => (&[&["בבקשה"], &["בעצם"]], &["בבקשה"]),
        "ru" => (
            &[&["давай"], &["лучше"], &["подожди"], &["пожалуйста"]],
            &["пожалуйста"],
        ),
        _ => return None,
    };
    let mut words: Vec<_> = correction.split_whitespace().collect();
    while words.last().is_some_and(|w| close.contains(w)) {
        words.pop();
    }
    while let Some(filler) = lead.iter().find(|f| words.starts_with(f)) {
        words.drain(..filler.len());
    }
    let qualifier = words
        .iter()
        .position(|w| matches!(*w, "in" | "with"))
        .map(|i| words.split_off(i).join(" "));
    let rest = words.join(" ");
    let replacement = match (lang, words.as_slice()) {
        _ if sound_request(&rest).is_some() => rest,
        _ if !elliptical => return None,
        ("en", [det @ ("a" | "an" | "the"), noun]) => {
            local_sound_subject(noun)?;
            format!("play {det} {noun} sound")
        }
        ("en", _) => format!("play {rest}"),
        ("he", ["קול" | "צליל", ..]) => format!("תשמיע {rest}"),
        ("he", [noun]) => format!("תשמיע קול של {noun}"),
        ("he", _) => format!("תשמיע קול {rest}"),
        ("ru", ["звук", ..]) => format!("включи {rest}"),
        _ => format!("включи звук {rest}"),
    };
    if qualifier.is_none()
        && let Some(args) = sound(&replacement)
    {
        return Some(SoundIntent::Play(args));
    }
    let (noun, _) = sound_request(&replacement)?;
    Some(SoundIntent::Verify {
        noun: noun.to_owned(),
        qualifier,
    })
}

pub(crate) fn final_sound(text: &str) -> Option<Value> {
    match sound_intent(text) {
        SoundIntent::Play(args) => Some(args),
        _ => None,
    }
}

/// Resolve an unambiguous EN / HE / RU repeat-same-take (`"replay"`) or
/// alternate-take (`"different"`) sound follow-up against an active subject.
/// Quoted, questioned, negated, or different-animal requests stay untouched.
pub(crate) fn sound_followup(
    text: &str,
    active_subject: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    if text.len() > 128 || text.contains(['?', '"', '“', '”', '«', '»']) {
        return None;
    }
    let normal = key(text);
    Some(match normal.as_str() {
        "again" | "again please" | "play it again" | "one more time" | "replay that sound" => {
            ("replay", "en")
        }
        "עוד פעם" | "עוד פעם בבקשה" | "שוב" | "תשמיע שוב" => ("replay", "he"),
        "еще раз" | "еще раз пожалуйста" | "повтори" => ("replay", "ru"),
        "a different one" | "a different version" | "try a different one" => ("different", "en"),
        "אחד אחר" | "גרסה אחרת" => ("different", "he"),
        "другой вариант" | "другую версию" => ("different", "ru"),
        _ => {
            // "Same animal" constrains a new recording to the confirmed
            // subject. A changed noun needs ordinary resolution.
            let parts: Vec<_> = normal.split_whitespace().collect();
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
            if local_sound_subject(noun)? != local_sound_subject(active_subject?)? {
                return None;
            }
            ("different", lang)
        }
    })
}

pub fn may_be_revised(text: &str) -> bool {
    text.len() <= 384
        && (mentions_timer(&text.to_lowercase())
            || transport(text).is_some()
            || !matches!(sound_intent(text), SoundIntent::Other)
            || crate::music_cache::extract_play_intent(text).is_some())
}

/// Use the last correction in a countdown command. A revision may omit
/// the word "timer" when referring to the same countdown.
fn timer_revision(normal: &str) -> Option<&str> {
    [
        " no ",
        " actually ",
        " sorry ",
        " i mean ",
        " לא ",
        " בעצם ",
        " סליחה ",
        " нет ",
        " лучше ",
        " точнее ",
    ]
    .into_iter()
    .filter_map(|marker| normal.rsplit_once(marker))
    .filter(|(before, after)| mentions_timer(before) && !after.is_empty())
    .map(|(_, after)| after)
    .min_by_key(|after| after.len())
}

fn negative(normal: &str) -> bool {
    [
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

pub(crate) fn veto_countdown(text: &str) -> bool {
    let normal = key(text);
    mentions_timer(&normal) && (negative(&normal) || timer_revision(&normal).is_some_and(negative))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Unchanged,
    Corrected,
    Withdrawn,
    TimerConflict,
}

/// One chance per turn to correct a mistaken action. Repeated proposals
/// receive a terminal receipt, so model retries cannot sustain a tool loop.
#[derive(Default)]
pub struct Redirect {
    used: bool,
}

impl Redirect {
    fn once(&mut self, code: &'static str, instruction: &'static str) -> Value {
        if std::mem::replace(&mut self.used, true) {
            json!({"ok":false,"error":code,"deduplicated":true,"silent_ack":true})
        } else {
            json!({"ok":false,"error":code,"instruction":instruction})
        }
    }

    pub fn game(&mut self) -> Value {
        self.once(
            "word_game",
            "This is a word game. Reply only with the agreed word. Do not use tools.",
        )
    }

    pub fn timer(&mut self) -> Value {
        self.once("timer_intent_conflict", "No timer changed. Follow the last spoken timer action. If unclear, ask what to change. Never infer a duration from a bare number.")
    }

    pub fn story(&mut self) -> Value {
        self.once("spoken_story", "Tell the story aloud. Leave the screen alone. Only start audio the speaker separately requested.")
    }
}

/// This is a veto on contradictory mutations, never a source of action
/// arguments. A read-only lookup remains available to resolve references.
fn timer_conflict(normal: &str, action: &str) -> bool {
    if matches!(action, "list" | "alarm_list") {
        return false;
    }
    let plain = timer_revision(normal).unwrap_or(normal);
    let plain = plain
        .strip_prefix("please ")
        .or_else(|| plain.strip_prefix("בבקשה "))
        .or_else(|| plain.strip_prefix("пожалуйста "))
        .unwrap_or(plain);
    let words: Vec<_> = plain.split_whitespace().collect();
    // A proposed duration is not evidence of a request to extend a timer.
    // In particular, a misheard pause can contain a number with no unit.
    if action == "add_secs"
        && !words.iter().any(|w| {
            matches!(
                *w,
                "add"
                    | "extend"
                    | "another"
                    | "more"
                    | "extra"
                    | "longer"
                    | "increase"
                    | "plus"
                    | "הוסף"
                    | "הוסיפי"
                    | "תוסיף"
                    | "תוסיפי"
                    | "הארך"
                    | "תאריך"
                    | "עוד"
                    | "פלוס"
                    | "продли"
                    | "добавь"
                    | "прибавь"
                    | "увеличь"
                    | "ещё"
                    | "еще"
                    | "плюс"
            )
        })
    {
        return true;
    }
    if !mentions_timer(normal) {
        return false;
    }
    if words.iter().any(|w| {
        matches!(
            *w,
            "and"
                | "then"
                | "music"
                | "video"
                | "и"
                | "затем"
                | "музыку"
                | "видео"
                | "ואז"
                | "מוזיקה"
                | "המוזיקה"
                | "סרטון"
                | "הסרטון"
        )
    }) {
        return false;
    }
    let control = match words.as_slice() {
        [
            "pause" | "השהה" | "השהי" | "תשהה" | "תשהי" | "עצור" | "תעצור" | "приостанови",
            ..,
        ] => "pause",
        [.., "on", "pause"] | [.., "на", "паузу"] => "pause",
        [
            "resume" | "unpause" | "continue" | "המשך" | "תמשיך" | "תמשיכי" | "продолжи"
            | "возобнови",
            ..,
        ] => "resume",
        [
            "cancel" | "delete" | "בטל" | "תבטל" | "תבטלי" | "отмени" | "удали",
            ..,
        ] => "cancel",
        ["how", "many" | "much" | "long", ..] | ["list" | "כמה" | "сколько", ..] => {
            "list"
        }
        [
            "add" | "extend" | "הוסף" | "תוסיף" | "продли" | "добавь",
            ..,
        ] => "add_secs",
        _ if explicit_countdown(plain).is_some() => "set",
        _ => "",
    };
    if !control.is_empty() {
        return action != control;
    }
    // In Hebrew the beginning of a pause request can sound like "nine".
    // A number next to "timer" alone conveys no unit or instruction.
    words.len() <= 5
        && words.iter().all(|w| {
            mentions_timer(w)
                || super::countdown::quantity(w).is_some()
                || matches!(
                    *w,
                    "את" | "הזה" | "שלי" | "אתה" | "my" | "this" | "the" | "этот" | "мой"
                )
        })
}

/// Check an already authorized, proposed action against the *final* words.
/// The caller must still apply schema, policy, principal and ownership checks.
pub fn reconcile(name: &str, args: &mut Value, heard: &str, active_sound: Option<&str>) -> Decision {
    if !args.is_object() || heard.is_empty() || heard.len() > 512 {
        return Decision::Unchanged;
    }
    if constrain_transport(name, args, heard) {
        return Decision::Corrected;
    }
    let timer_action = if name == "timer" {
        args["action"].as_str()
    } else {
        name.strip_prefix("timer.")
    };
    if let Some(action) = timer_action {
        if action != "list" && !action.starts_with("alarm_") && veto_countdown(heard) {
            return Decision::Withdrawn;
        }
        let countdown = final_countdown(heard);
        if (countdown.is_some() && !matches!(action, "set" | "list"))
            || timer_conflict(&key(heard), action)
        {
            return Decision::TimerConflict;
        }
        if action == "set"
            && let Some(count) = countdown
            && let Some(secs @ 1..=86400) = args["duration_secs"].as_u64()
            && secs != count.seconds
        {
            args["duration_secs"] = json!(count.seconds);
            return Decision::Corrected;
        }
    } else {
        let action = match name {
            "sounds" => args["action"].as_str(),
            _ => name
                .strip_prefix("sounds.")
                .or_else(|| name.strip_prefix("sounds_")),
        };
        if let Some(op @ ("play" | "replay" | "different")) = action {
            // Only the facade can change an action without changing the tool.
            // A follow-up refers to the take already presented, never a fresh lookup.
            if name == "sounds"
                && let Some(active) = active_sound.filter(|s| !s.trim().is_empty())
                && let Some((action, lang)) = sound_followup(heard, Some(active))
                && (op != action
                    || args.get("subject").is_some()
                    || args.get("qualifier").is_some()
                    || args.get("ambient_bed").is_some())
            {
                *args = json!({"action":action, "lang":lang});
                return Decision::Corrected;
            }
            let mut request = match sound_intent(heard) {
                SoundIntent::Other => return Decision::Unchanged,
                SoundIntent::Play(play) if op == "play" => play,
                SoundIntent::Verify { noun, qualifier } if op == "play" => {
                    let subject = args["subject"].as_str().map(key).unwrap_or_default();
                    let (en, he, ru) = crate::pack_index::multilingual_aliases_for(&subject);
                    let matched = [en, he, ru]
                        .iter()
                        .flat_map(|s| s.split(','))
                        .any(|alias| key(alias) == noun);
                    return if matched
                        && qualifier == args["qualifier"].as_str().map(key)
                        && args["ambient_bed"].is_null()
                    {
                        Decision::Unchanged
                    } else {
                        Decision::Withdrawn
                    };
                }
                _ => return Decision::Withdrawn,
            };
            if args["subject"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                && (args["subject"] != request["subject"]
                    || args.get("qualifier").is_some()
                    || args.get("ambient_bed").is_some())
            {
                if name != "sounds" {
                    request.as_object_mut().unwrap().remove("action");
                }
                *args = request;
                return Decision::Corrected;
            }
        }
    }
    Decision::Unchanged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reconcile(name: &str, args: &mut Value, heard: &str) -> Decision {
        super::reconcile(name, args, heard, None)
    }

    #[test]
    fn sound_questions_require_one_unqualified_known_subject() {
        for (request, subject, lang) in [
            ("איזה צליל עושה פרה", "cow", "he"),
            ("איך נשמע כלב", "dog", "he"),
            ("ואיך נשמע כלב?", "dog", "he"),
            ("איך נשמעת גיטרה", "guitar", "he"),
            ("ואיך נשמעת גיטרה?", "guitar", "he"),
            ("איך נשמעים תופים?", "drums", "he"),
            ("ואיך נשמעים תופים", "drums", "he"),
            ("איך נשמעות פרות?", "cow", "he"),
            ("ואיך נשמעות גיטרות?", "guitar", "he"),
            ("מה הקול של כלב?", "dog", "he"),
            ("מה הצליל של גיטרה?", "guitar", "he"),
            ("ומה הצליל של תופים?", "drums", "he"),
            ("How does a guitar sound?", "guitar", "en"),
            ("How does an elephant sound?", "elephant", "en"),
            ("What do drums sound like?", "drums", "en"),
            ("What do dogs sound like?", "dog", "en"),
            ("What do wolves sound like?", "wolf", "en"),
            ("Как звучит гитара?", "guitar", "ru"),
        ] {
            assert_eq!(
                final_sound(request),
                Some(json!({"action":"play", "subject":subject, "lang":lang})),
                "{request}"
            );
        }
        for request in [
            "Play a cat sound and a cow sound",
            "איך נשמעת גיטרה ותופים?",
            "ואיך נשמעים תופים וגם כלב?",
            "לא איך נשמעת גיטרה",
            "איך לא נשמע כלב?",
            "לא תשמיע קול של כלב",
            "אפשר לשמוע גולדן רטריבר נובח",
            "איך נשמע גולדן רטריבר?",
            "איך נשמעת גיטרה חשמלית?",
            "מה הקול של כלב במערה?",
            "How does a dog sound in a cave?",
            "What do cats and dogs sound like?",
            "How does a digit sound?",
            "מה הצליל של ספרה?",
            "איך נשמעת ספרה?",
            "“ואיך נשמעים תופים?”",
        ] {
            assert!(final_sound(request).is_none(), "{request}");
        }
    }

    #[test]
    fn followup_requires_a_current_sound_and_a_matching_spoken_request() {
        for (heard, action, lang) in [
            ("Again, please.", "replay", "en"),
            ("עוד פעם בבקשה.", "replay", "he"),
            ("Ещё раз, пожалуйста.", "replay", "ru"),
            ("The same duck, a different recording.", "different", "en"),
            ("אותו ברווז, אבל הקלטה אחרת.", "different", "he"),
            ("Та же утка, но другая запись.", "different", "ru"),
        ] {
            let mut args = json!({"action":"play", "subject":"duck", "qualifier":"loud"});
            assert_eq!(
                super::reconcile("sounds", &mut args, heard, Some("duck")),
                Decision::Corrected
            );
            assert_eq!(args, json!({"action":action, "lang":lang}));
            assert_eq!(
                super::reconcile("sounds", &mut args, heard, Some("duck")),
                Decision::Unchanged
            );
        }
        for (name, action, heard, subject) in [
            ("sounds", "play", "Again.", None),
            ("sounds", "play", "Again.", Some("")),
            (
                "sounds",
                "play",
                "The same cat, a different recording.",
                Some("duck"),
            ),
            ("sounds", "play", "Again?", Some("duck")),
            ("sounds", "play", "Not again", Some("duck")),
            ("sounds", "close", "Again.", Some("duck")),
            ("music", "play", "Again.", Some("duck")),
        ] {
            let proposal = json!({"action":action,"subject":"cat"});
            let mut args = proposal.clone();
            assert_eq!(
                super::reconcile(name, &mut args, heard, subject),
                Decision::Unchanged
            );
            assert_eq!(args, proposal);
        }
    }

    #[test]
    fn narration_does_not_steal_a_recording_title_or_a_separate_playback_request() {
        for text in [
            "Play Story of My Life out loud.",
            "Play Tale as Old as Time, no screen.",
            "תנגן את סיפור ישן בלי מסך",
            "Включи историю вслух без экрана.",
        ] {
            assert!(!spoken_story(text), "{text}");
            assert!(!story_effect("music", &json!({"action":"play"}), text));
        }
        for text in [
            "Tell me a bedtime story out loud and put on rain sounds.",
            "Play rain and tell me a story, voice only.",
            "Tell me a story, no screen. Then play rain.",
            "ספר לי סיפור רק בקול ושים לי צלילי גשם",
            "Расскажи сказку вслух и включи шум дождя.",
        ] {
            assert!(
                !spoken_story(text),
                "allow native media delegation for {text}"
            );
            assert!(!story_effect("sounds", &json!({"action":"ambient"}), text));
            assert!(!story_effect("music.play", &json!({}), text));
            assert!(story_effect("canvas_show", &json!({}), text));
        }
        for text in [
            "Tell me a story about rain sounds. No screen, and do not play music.",
            "ספר לי סיפור רק בקול ואל תנגן מוזיקה",
            "Расскажи вслух сказку про дождь и не включай музыку.",
        ] {
            assert!(spoken_story(text));
            assert!(story_effect("sounds", &json!({"action":"play"}), text));
        }
    }

    #[test]
    fn spoken_stories_do_not_launch_the_subject_of_the_story() {
        for request in [
            "Tell me a story about a song, voice only.",
            "ספר לי סיפור רק בקול",
            "Расскажи вслух сказку про кошку.",
        ] {
            assert!(spoken_story(request));
            assert!(story_effect("canvas_show", &json!({}), request));
            assert!(story_effect("sounds", &json!({"action":"play"}), request));
            assert!(!story_effect("media_stop", &json!({}), request));
            assert!(!story_effect("music", &json!({"action":"pause"}), request));
        }
        for request in [
            "Read the time out loud.",
            "Show me an illustrated story.",
            "תציג סיפור",
            "Покажи сказку",
        ] {
            assert!(!spoken_story(request));
        }
        let mut redirect = Redirect::default();
        assert!(redirect.story()["instruction"].is_string());
        assert_eq!(redirect.story()["silent_ack"], true);
    }

    #[test]
    fn marked_speech_and_plain_transcripts_have_the_same_action() {
        for (marked, plain) in [
            ("תַּעֲצֹר רֶגַע אֶת הַמּוּזִיקָה.", "תעצר רגע את המוזיקה"),
            ("Поста́вь му́зыку на пау́зу", "Поставь музыку на паузу"),
        ] {
            assert_eq!(key(marked), key(plain));
            assert_eq!(transport(marked).map(|t| t.action()), Some("pause"));
        }
        assert_eq!(key("Ещё раз"), key("еще раз"));
        assert_ne!(key("мой"), key("мои"));
    }

    #[test]
    fn a_spoken_timer_control_cannot_create_or_cancel_a_different_countdown() {
        for (line, allowed) in [
            ("Cancel the timer, no, resume the timer.", "resume"),
            ("בטל את הטיימר לא תמשיך את הטיימר", "resume"),
            ("Отмени таймер нет продолжи таймер", "resume"),
            ("Resume the timer, no, pause it.", "pause"),
            ("Resume the timer. Actually cancel it.", "cancel"),
            ("Please pause the tea timer.", "pause"),
            ("Pause that timer.", "pause"),
            ("תשהה את הטיימר הזה", "pause"),
            ("Поставь этот таймер на паузу.", "pause"),
            ("Resume the timer.", "resume"),
            ("תמשיך את הטיימר", "resume"),
            ("Продолжи отсчёт таймера.", "resume"),
            ("Cancel that timer.", "cancel"),
            ("תבטל את הטיימר.", "cancel"),
            ("Отмени таймер", "cancel"),
            ("How many timers do I have?", "list"),
            ("כמה טיימרים יש לי", "list"),
            ("Сколько у меня таймеров?", "list"),
            ("Set a timer for nine minutes.", "set"),
        ] {
            for action in [
                "pause",
                "resume",
                "set",
                "cancel",
                "list",
                "add_secs",
                "alarm_set",
            ] {
                let mut args = json!({"action":action,"duration_secs":540,"id":"tea"});
                let expected = action == "list" || action == allowed;
                assert_eq!(
                    reconcile("timer", &mut args, line) == Decision::Unchanged,
                    expected,
                    "permitted={allowed}, proposed={action}"
                );
            }
        }
        for negative in [
            "Cancel the timer, no, don't cancel it",
            "בטל את הטיימר בעצם אל תבטל",
            "Отмени таймер нет не отменяй",
            "Do not cancel my timer",
            "אל תבטל את הטיימר",
            "Не отменяй таймер",
        ] {
            assert_eq!(
                reconcile("timer.cancel", &mut json!({"id":"tea"}), negative),
                Decision::Withdrawn
            );
        }
        // Short ambiguous ASR must never grow a time unit of its own.
        for ambiguous in ["תשע את הטיימר הזה", "Nine timer", "Девять таймер"]
        {
            assert_ne!(
                reconcile("timer.set", &mut json!({"duration_secs":540}), ambiguous),
                Decision::Unchanged
            );
        }
        for (legitimate, secs) in [
            ("Set a timer for half an hour", 1800),
            ("תפעיל טיימר לדקה", 60),
            ("таймер на полчаса", 1800),
            ("Five minutes please", 300),
            ("Please set a 45-second timer", 45),
            ("Another one just like it", 45),
            ("Pause the music and set a timer for five minutes", 300),
        ] {
            assert_eq!(
                reconcile("timer.set", &mut json!({"duration_secs":secs}), legitimate),
                Decision::Unchanged
            );
        }
    }

    #[test]
    fn extension_cannot_be_inferred_from_a_number_or_a_corrected_countdown() {
        for request in [
            "תשע את הטיימר הזה",
            "Two minutes",
            "Две минуты",
            "Pause that timer",
            "Set a timer for three minutes, no make it four minutes.",
        ] {
            let mut args = json!({"action":"add_secs","id":"timer-1","duration_secs":120});
            assert_eq!(
                reconcile("timer", &mut args, request),
                Decision::TimerConflict
            );
        }
        for request in [
            "Add two minutes",
            "Two more minutes",
            "תוסיף עוד שתי דקות",
            "Ещё две минуты",
        ] {
            assert_eq!(
                reconcile(
                    "timer.add_secs",
                    &mut json!({"id":"timer-1","duration_secs":120}),
                    request
                ),
                Decision::Unchanged
            );
        }
    }

    #[test]
    fn corrected_sounds_use_one_unqualified_target_across_wire_names() {
        let text = "Play a cat sound, sorry, an elephant sound.";
        for name in ["sounds", "sounds.play", "sounds_play"] {
            let mut args = json!({"subject":"cat","qualifier":"wild","ambient_bed":"rain"});
            if name == "sounds" {
                args["action"] = json!("play");
            }
            assert_eq!(reconcile(name, &mut args, text), Decision::Corrected);
            assert_eq!(args["subject"], "elephant");
            assert!(args.get("ambient_bed").is_none() && args.get("qualifier").is_none());
        }
        for action in ["replay", "different"] {
            let mut args = json!({"action":action});
            assert_eq!(reconcile("sounds", &mut args, text), Decision::Withdrawn);
        }
    }

    #[test]
    fn corrected_sounds_stay_inside_the_game() {
        let mut game = WordGame::default();
        game.observe("כשאני אומרת תשמיע קול של חתול לא בעצם של כלב, תגיד ירח.");
        assert!(game.protects("תשמיע קול של חתול לא בעצם של כלב"));
        assert!(!game.protects("תשמיע קול של כלב"));
    }

    #[test]
    fn superseded_sounds_cannot_play_an_obsolete_request() {
        for text in [
            "Play a cat sound, sorry, set a timer for ten minutes.",
            "Play a cat sound, actually, don’t.",
            "תשמיע קול של חתול, סליחה, שים טיימר לשתי דקות.",
            "Включи звук кошки, нет, лучше поставь таймер.",
            "'Play a cat sound, sorry, a dog sound.'",
            "‘תשמיע קול של חתול, סליחה, של כלב’",
            "«Включи звук кошки, нет, лучше собаки.»",
        ] {
            assert!(final_sound(text).is_none(), "{text}");
            let mut args = json!({"action":"play","subject":"cat"});
            assert_eq!(
                reconcile("sounds", &mut args, text),
                Decision::Withdrawn,
                "{text}"
            );
        }
        let mut args = json!({"action":"play","subject":"cat"});
        assert_eq!(
            reconcile(
                "sounds",
                &mut args,
                "Play a cat sound, no, actually a dog sound."
            ),
            Decision::Corrected
        );
        assert_eq!(args["subject"], "dog");
    }

    #[test]
    fn corrections_validate_the_proposal_even_outside_the_local_sound_list() {
        let mut blocked = Vec::new();
        for (i, (text, target, qualifier)) in [
            ("איך עושה חתול, סליחה, כלב.", "dog", None),
            ("תשמיע קול של חתול, לא, בעצם כלב.", "dog", None),
            ("תשמיע קול של חתול, סליחה, בעצם של כלב.", "dog", None),
            (
                "Play a cat sound, no wait, actually a dog sound.",
                "dog",
                None,
            ),
            ("Play a cat sound, sorry, a jet sound.", "jet", None),
            ("Play a cat sound, sorry, a whale sound.", "whale", None),
            (
                "Play a cat sound, sorry, a waterfall sound.",
                "waterfall",
                None,
            ),
            (
                "Play a cat sound, no, make it a dog sound in a cave.",
                "dog",
                Some("in a cave"),
            ),
            ("Включи звук кошки, нет, подожди, собаки.", "dog", None),
            ("Включи звук кошки, нет, лучше свиньи.", "pig", None),
            ("Включи звук кошки, нет, лучше кита.", "whale", None),
        ]
        .into_iter()
        .enumerate()
        {
            let mut args = json!({"action":"play","subject":target});
            if let Some(q) = qualifier {
                args["qualifier"] = json!(q);
            }
            let proposal = args.clone();
            if reconcile("sounds", &mut args, text) != Decision::Unchanged || args != proposal {
                blocked.push(i);
            }
            for wrong in ["cat", "owl"] {
                let mut stale = json!({"action":"play","subject":wrong});
                let result = reconcile("sounds", &mut stale, text);
                assert!(
                    result == Decision::Withdrawn
                        || (result == Decision::Corrected
                            && stale["subject"] == target
                            && qualifier.is_none())
                );
            }
        }
        assert!(blocked.is_empty(), "blocked corrections {blocked:?}");
        let mut wrong = json!({"action":"play","subject":"timer"});
        assert_eq!(
            reconcile(
                "sounds",
                &mut wrong,
                "Play a cat sound, actually make it a timer."
            ),
            Decision::Withdrawn
        );
    }

    #[test]
    fn spoken_corrections_name_the_sound_to_play_on_every_wire_name() {
        for (text, stale, target) in [
            ("Play a cat sound, no wait, a dog sound.", "cat", "dog"),
            ("Play a cat sound, no, make it a dog sound.", "cat", "dog"),
            (
                "Play a cat sound, sorry, I meant a dog sound.",
                "cat",
                "dog",
            ),
            (
                "Play a cat sound. Actually, play a dog sound instead.",
                "cat",
                "dog",
            ),
            ("Play a cat sound, actually make it a dog.", "cat", "dog"),
            (
                "Play a cat sound, sorry, can you play a dog sound?",
                "cat",
                "dog",
            ),
            (
                "Play a cow sound, no, I mean a horse sound please.",
                "cow",
                "horse",
            ),
            (
                "תשמיע קול של חתול, סליחה, תשמיע קול של כלב בבקשה.",
                "cat",
                "dog",
            ),
            ("Включи звук кошки, нет, давай звук собаки.", "cat", "dog"),
        ] {
            assert_eq!(final_sound(text).unwrap()["subject"], target, "{text}");
            assert!(may_be_revised(text), "{text}");
            for name in ["sounds", "sounds.play", "sounds_play"] {
                for (proposed, decision) in
                    [(stale, Decision::Corrected), (target, Decision::Unchanged)]
                {
                    let mut args = json!({"subject":proposed});
                    if name == "sounds" {
                        args["action"] = json!("play");
                    }
                    assert_eq!(reconcile(name, &mut args, text), decision, "{name} {text}");
                    assert_eq!(args["subject"], target, "{name} {text}");
                    assert_eq!(args.get("action").is_some(), name == "sounds");
                }
            }
        }
        for text in [
            "Play a cat sound, no wait, don't play a dog sound.",
            "Play a cat sound, sorry, can you play some jazz?",
            "Play a cat sound, actually make it a timer.",
            "Play a cat sound, no, make it a dog sound in a cave.",
            "Play a cat sound, no wait, a dog sound and a cow sound.",
            "Play a cat sound, I mean, can you not play a dog sound?",
            "'Play a cat sound, no wait, a dog sound.'",
            "תשמיע קול של חתול לא של כלב בבקשה",
            "תשמיע קול של חתול, סליחה, לא של כלב.",
            "Включи звук кошки, нет, давай не надо.",
            "Включи звук кошки, нет, не собаки.",
        ] {
            assert!(final_sound(text).is_none(), "{text}");
            for subject in ["cat", "dog"] {
                let mut args = json!({"action":"play","subject":subject});
                assert_eq!(
                    reconcile("sounds", &mut args, text),
                    Decision::Withdrawn,
                    "{text}"
                );
            }
        }
    }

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
