// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Exact music controls shared by the live speech adapters and the appliance.
//! A verified pause or resume may never become a new recording lookup.
//! Quoted examples and requests with a second clause stay outside this path, with one exception:
//! a seek without a target in "stop the music and play a cow".

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Pause,
    Resume,
    Stop,
}

impl Transport {
    pub fn action(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Stop => "stop",
        }
    }

    pub(crate) fn call(self) -> (&'static str, Value) {
        match self {
            Self::Stop => ("media_stop", json!({})),
            _ => ("music", json!({"action": self.action()})),
        }
    }
}

/// Constrain a music proposal to the exact spoken operation. Replace all
/// arguments so a stale title, provider or queue cannot leak into a control.
/// Never authorize playback from a partial transcript or create a new tool.
pub fn constrain_transport(name: &str, args: &mut Value, text: &str) -> bool {
    if name != "music" || !args["action"].is_string() {
        return false;
    }
    // WHY: Grok now and then sends this for the stop in a two-part request. Carried out, it starts the song again.
    let aimless_seek = args["action"].as_str().is_some_and(|a| a.eq_ignore_ascii_case("seek"))
        && ["position_secs", "position_ms", "delta_secs"].iter().all(|key| args[*key].is_null());
    let Some(control) = transport(text).or_else(|| aimless_seek.then(|| opening_control(text)).flatten()) else {
        return false;
    };
    let normalized = json!({"action":control.action()});
    if *args == normalized {
        return false;
    }
    *args = normalized;
    true
}

/// The playback control a longer request starts with. "Stop the music and play a cow" starts with a stop.
fn opening_control(text: &str) -> Option<Transport> {
    if text.len() > 256 || text.contains(['?', '"', '“', '”', '«', '»']) {
        return None;
    }
    let key = super::key(text);
    let words: Vec<&str> = key.split_whitespace().collect();
    (2..words.len().min(10)).rev().find_map(|n| {
        transport(&words[..n].join(" ")).or(match without_address(&words[..n]) {
            // Alone, these words leave stop or pause to the model. A seek is neither.
            ["תעצור" | "תעצר" | "עצור" | "תעצרי" | "עצרי", rest @ ..] if he_music_object(rest) => Some(Transport::Stop),
            _ => None,
        })
    })
}

/// The words without "Hey Quack" and a leading "please".
fn without_address<'a>(words: &'a [&'a str]) -> &'a [&'a str] {
    let words = match words {
        ["hey" | "ok" | "okay", "quack", rest @ ..]
        | ["quack", rest @ ..]
        | ["היי", "קוואק", rest @ ..]
        | ["קוואק", rest @ ..]
        | ["привет", "кряк", rest @ ..]
        | ["кряк", rest @ ..] => rest,
        _ => words,
    };
    match words {
        ["please" | "actually" | "בבקשה" | "רגע" | "пожалуйста" | "подожди", rest @ ..] => rest,
        _ => words,
    }
}

fn en_music_object(words: &[&str]) -> bool {
    matches!(
        words,
        ["music" | "playback"]
            | ["the" | "my" | "this" | "current", "music"]
            | ["the", "current" | "playing", "music"]
            | ["the" | "my" | "this" | "that", "song" | "track"]
            | ["the", "current", "song" | "track"]
            | ["music", "playback"]
            | ["the" | "my" | "this", "music", "playback"]
    )
}

fn he_music_object(words: &[&str]) -> bool {
    matches!(
        words,
        ["מוזיקה" | "מוסיקה"]
            | ["את", "המוזיקה" | "המוסיקה" | "השיר" | "הנגינה"]
            | ["את", "המוזיקה" | "המוסיקה" | "השיר", "הזה" | "הזאת" | "הזו"]
    )
}

fn ru_music_object(words: &[&str]) -> bool {
    matches!(
        words,
        ["музыку" | "песню" | "трек" | "воспроизведение" | "проигрывание"]
            | ["эту" | "текущую", "музыку" | "песню"]
            | ["этот" | "текущий", "трек"]
    )
}

/// Resolve unambiguous music/playback transport controls across EN / HE / RU.
/// Requires an explicit transport verb and an explicit music/playback target;
/// never matches bare verbs, generic "play", timers, negations, or extra clauses.
pub fn transport(text: &str) -> Option<Transport> {
    if text.len() > 256 || text.contains(['?', ';', '\n', ':', '/', '"', '“', '”', '«', '»'])
    {
        return None;
    }
    let key = super::key(text);
    let words: Vec<&str> = key.split_whitespace().collect();
    if words.is_empty() || words.len() > 10 {
        return None;
    }
    let mut slice = without_address(&words);
    slice = match slice {
        [
            rest @ ..,
            "please" | "now" | "בבקשה" | "עכשיו" | "пожалуйста" | "сейчас",
        ] => rest,
        _ => slice,
    };

    use Transport::*;

    match slice {
        // English pause / resume / stop
        ["pause", rest @ ..] if en_music_object(rest) => Some(Pause),
        ["pause", rest @ .., "for", "a", "second" | "moment" | "sec"] if en_music_object(rest) => {
            Some(Pause)
        }
        ["put", rest @ .., "on", "pause"] if en_music_object(rest) => Some(Pause),
        ["hold", "the" | "my", "music"] => Some(Pause),
        ["resume" | "unpause" | "continue", rest @ ..] if en_music_object(rest) => Some(Resume),
        ["resume" | "continue", "playing"] => Some(Resume),
        ["resume" | "continue" | "keep", "playing", rest @ ..] if en_music_object(rest) => {
            Some(Resume)
        }
        ["stop", "playing"] => Some(Stop),
        ["stop", "playing", rest @ ..] if en_music_object(rest) => Some(Stop),
        ["stop", rest @ ..] if en_music_object(rest) => Some(Stop),
        ["turn", "off", rest @ ..] if en_music_object(rest) => Some(Stop),

        // Hebrew pause / resume / stop
        ["השהה" | "השהי" | "תשהה" | "תשהי", rest @ ..] if he_music_object(rest) => {
            Some(Pause)
        }
        ["תעצור" | "תעצר" | "עצור" | "תעצרי" | "עצרי", "רגע", rest @ ..] if he_music_object(rest) => {
            Some(Pause)
        }
        [
            "תעצור" | "תעצר" | "עצור" | "תעצרי" | "עצרי",
            rest @ ..,
            "לרגע" | "רגע",
        ] if he_music_object(rest) => Some(Pause),
        ["שים" | "תשים" | "תשימי", rest @ .., "על", "פאוזה" | "השהיה"] if he_music_object(rest) => {
            Some(Pause)
        }
        [
            "תמשיך" | "המשך" | "תמשיכי" | "המשיכי" | "תחדש" | "חדש" | "תחדשי",
            rest @ ..,
        ] if he_music_object(rest) => Some(Resume),
        ["תמשיך" | "המשך" | "תמשיכי" | "המשיכי", "לנגן"] => Some(Resume),
        ["תמשיך" | "המשך" | "תמשיכי" | "המשיכי", "לנגן", rest @ ..] if he_music_object(rest) => {
            Some(Resume)
        }
        ["תפסיק" | "הפסק" | "תפסיקי" | "הפסיקי", rest @ ..] if he_music_object(rest) => {
            Some(Stop)
        }
        ["תפסיק" | "הפסק" | "תפסיקי" | "הפסיקי", "לנגן"] => Some(Stop),
        ["תפסיק" | "הפסק" | "תפסיקי" | "הפסיקי", "לנגן", rest @ ..] if he_music_object(rest) => {
            Some(Stop)
        }
        ["עצור" | "תעצור" | "תעצר" | "עצרי" | "תעצרי", "את", "הנגינה"] => {
            Some(Stop)
        }
        ["כבה" | "תכבה" | "כבי" | "תכבי", rest @ ..] if he_music_object(rest) => {
            Some(Stop)
        }

        // Russian pause / resume / stop
        ["поставь", rest @ .., "на", "паузу"] if ru_music_object(rest) => Some(Pause),
        ["поставь", "на", "паузу", rest @ ..] if ru_music_object(rest) => Some(Pause),
        ["приостанови", rest @ ..] if ru_music_object(rest) => Some(Pause),
        ["продолжи" | "продолжай" | "возобнови", rest @ ..] if ru_music_object(rest) => {
            Some(Resume)
        }
        ["продолжи" | "продолжай", "играть", rest @ ..] if ru_music_object(rest) => {
            Some(Resume)
        }
        ["сними" | "убери", rest @ .., "с", "паузы"] if ru_music_object(rest) => {
            Some(Resume)
        }
        ["останови" | "прекрати" | "выключи", rest @ ..] if ru_music_object(rest) => {
            Some(Stop)
        }
        ["перестань", "играть", rest @ ..] if ru_music_object(rest) => Some(Stop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_transport_constraints_preserve_controls_instead_of_launching_a_track() {
        for (command, control) in [
            ("Pause the music.", "pause"),
            ("תעצור רגע את המוזיקה", "pause"),
            ("Поставь музыку на паузу.", "pause"),
            ("Resume the music", "resume"),
            ("תמשיך את המוזיקה", "resume"),
            ("Продолжи музыку", "resume"),
            ("Stop playback", "stop"),
        ] {
            let mut args =
                json!({"action":"play","query":"a title","provider":"stale","confirmed":true});
            assert!(constrain_transport("music", &mut args, command));
            assert_eq!(args, json!({"action":control}));
            assert!(!constrain_transport("music", &mut args, command));
        }
        for text in [
            "Pause the music?",
            "Play Pause by Silver Valley",
            "resume",
            "when I say pause the music say moon",
            "не останавливай музыку",
            "תעצור רגע את המוזיקה ואז תתחיל שוב",
        ] {
            let mut args = json!({"action":"play","query":"a title"});
            let old = args.clone();
            assert!(!constrain_transport("music", &mut args, text));
            assert_eq!(args, old);
        }
    }

    #[test]
    fn a_seek_without_a_target_becomes_the_stop_that_was_asked_for() {
        for text in [
            "Stop the music and play a cow sound",
            "Hey Quack, please stop playing the music, then play a cow",
            "תעצור את המוזיקה ותשמיע לי קול של פרה",
            "היי קוואק, תפסיק את המוזיקה ותשמיע פרה",
            "Останови музыку и включи звук коровы",
            // From eval/dialogue-household.json. Grok answered the Hebrew one with a seek in about 1 of 25 runs.
            "Please stop that song and let me hear a cow.",
            "עצור את השיר ואז תשמיע לי צליל של פרה.",
            "Выключи песню и дай послушать корову.",
        ] {
            let mut args = json!({"action":"seek"});
            assert!(constrain_transport("music", &mut args, text), "{text}");
            assert_eq!(args, json!({"action":"stop"}));
        }
        for (args, text) in [
            (json!({"action":"seek","position_secs":0}), "Stop the music and play a cow sound"),
            (json!({"action":"seek","delta_secs":-30}), "Stop the music and play a cow sound"),
            (json!({"action":"play","query":"jazz"}), "Stop the music and play jazz"),
            (json!({"action":"seek"}), "Start the song again"),
            (json!({"action":"seek"}), "תתחיל את השיר מהתחלה"),
            (json!({"action":"seek"}), "Don't stop the music, play a cow"),
            (json!({"action":"seek"}), "אל תעצור את המוזיקה, תשמיע פרה"),
            (json!({"action":"seek"}), "Should I stop the music and play a cow?"),
            (json!({"action":"seek"}), "Stop the timer and play a cow"),
        ] {
            let mut same = args.clone();
            assert!(!constrain_transport("music", &mut same, text), "{text}");
            assert_eq!(same, args);
        }
    }
}
