// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Keep local spoken launches and agent-provided Guess the Sound briefs in sync.

use crate::voice::spoken::key;

/// Shared launch prefixes for all the named offline activities.
pub(crate) fn title(brief: &str) -> String {
    if brief.len() > 384 {
        return String::new();
    }
    let lower = crate::asr_filter::asr_match_text(brief)
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .to_lowercase()
        .replace('’', "'")
        .replace('ё', "е");
    let request = lower.strip_prefix("please ").unwrap_or(&lower);
    let request = request.strip_suffix(" please").unwrap_or(request);
    let title = [
        "let's play ",
        "lets play ",
        "play ",
        "open ",
        "start ",
        "tell me ",
        "בוא נשחק ב",
        "בוא נשחק ",
        "בואו נשחק ב",
        "בואו נשחק ",
        "ספר לי את ",
        "תפתח ",
        "פתח ",
        "давай сыграем в ",
        "давай поиграем в ",
        "поиграем в ",
        "сыграем в ",
        "открой ",
        "запусти ",
        "расскажи ",
    ]
    .iter()
    .find_map(|prefix| request.strip_prefix(prefix))
    .unwrap_or(request);
    ["a ", "an ", "the "]
        .iter()
        .find_map(|p| title.strip_prefix(p))
        .unwrap_or(title)
        .trim_matches([' ', '"', '«', '»', '“', '”'])
        .to_owned()
}

fn category(words: &[&str]) -> Option<&'static str> {
    let word = match words {
        [word] => *word,
        ["כלי", "רכב" | "הרכב"] => return Some("vehicles"),
        ["musical", "instrument" | "instruments"]
        | ["כלי", "נגינה" | "הנגינה"]
        | ["музыкальные", "инструменты"]
        | ["музыкальных", "инструментов"] => return Some("instruments"),
        _ => return None,
    };
    match word {
        "mixed" | "מעורב" | "מעורבת" | "смешанный" | "вперемешку" => {
            Some("mixed")
        }
        "animal" | "animals" | "חיה" | "החיה" | "חיות" | "החיות" | "животные" | "животных"
        | "животное" | "зверей" | "зверя" => Some("animals"),
        "vehicle"
        | "vehicles"
        | "transport"
        | "transportation"
        | "רכב"
        | "הרכב"
        | "רכבים"
        | "הרכבים"
        | "транспорт"
        | "транспорта"
        | "машины"
        | "машин" => Some("vehicles"),
        "instrument"
        | "instruments"
        | "נגינה"
        | "הנגינה"
        | "инструмент"
        | "инструменты"
        | "инструментов" => Some("instruments"),
        _ => None,
    }
}

/// A provider may send a descriptive brief with the built-in ID. Never use
/// this permissive lookup to decide whether to launch a game.
pub(crate) fn from_brief(brief: &str) -> Option<&'static str> {
    let brief = key(brief);
    let mut themes = brief
        .split_whitespace()
        .filter_map(|word| category(&[word]));
    let first = themes.next()?;
    themes.all(|theme| theme == first).then_some(first)
}

pub(crate) fn named(brief: &str) -> Option<&'static str> {
    named_title(&title(brief))
}

/// Match a whole game title. “Play animal sounds” remains a media request.
pub(crate) fn named_title(title: &str) -> Option<&'static str> {
    let title = key(title);
    let words: Vec<_> = title.split_whitespace().collect();
    let theme = match words.as_slice() {
        ["animal", "quiz"] => return Some("animals"),
        ["guess", "sound"]
        | ["guess", "the", "sound", "game"]
        | ["משחק", "נחשו" | "נחש", "את", "הקול"] => return Some("mixed"),
        ["guess", "the", "sound", rest @ ..]
        | ["sound", "quiz", rest @ ..]
        | ["נחשו" | "נחש", "את", "הקול" | "הצליל", rest @ ..]
        | ["חידון", "צלילים" | "קולות", rest @ ..]
        | ["угадай", "звук" | "звуки", rest @ ..]
        | ["звуковая", "викторина", rest @ ..] => match rest {
            [] => return Some("mixed"),
            [
                "with" | "about" | "עם" | "של" | "גרסת" | "בגרסת" | "про",
                kind @ ..,
            ] => kind,
            [kind @ .., "version" | "edition"] => kind,
            _ => rest,
        },
        [kind @ .., "sound" | "sounds", "quiz" | "game"]
        | ["guess", "the", kind @ .., "by", "its", "sound"]
        | ["guess", "the", kind @ .., "sound" | "sounds"]
        | ["חידון", kind @ ..]
        | ["משחק", "קולות", "של", kind @ ..]
        | ["משחק", "קולות", kind @ ..]
        | ["נחשו" | "נחש", "את", "קולות", kind @ ..]
        | ["נחשו" | "נחש", "את", kind @ .., "לפי", "הקול"]
        | ["угадай", kind @ .., "по", "звуку"]
        | ["игра" | "игру" | "викторина", "звуки", kind @ ..]
        | ["викторина", "о", "звуках", kind @ ..] => kind,
        _ => return None,
    };
    category(theme)
}

/// Short requests are meaningful only while Guess the Sound is on screen.
pub(crate) fn switch(text: &str) -> Option<&'static str> {
    if text.contains(['“', '”', '"', '«', '»', ';', '\n']) {
        return None;
    }
    let text = key(text);
    let words: Vec<_> = text.split_whitespace().collect();
    let request = match words.as_slice() {
        [request @ .., "please" | "בבקשה" | "пожалуйста"] => request,
        words => words,
    };
    let theme = match request {
        ["now" | "עכשיו" | "теперь", kind @ ..]
        | ["switch", "to", kind @ ..]
        | ["let", "s", "play", "with", kind @ ..]
        | ["lets", "play", "with", kind @ ..]
        | ["בוא" | "בואו", "נשחק", "עם", kind @ ..]
        | ["давай", "теперь", kind @ ..] => kind,
        _ => return None,
    };
    category(theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiz_titles_require_a_whole_named_game() {
        for (brief, theme) in [
            ("Guess the Sound", "mixed"),
            ("Please play Guess the Sound, animals version!", "animals"),
            ("Let's play the animal sounds game!", "animals"),
            ("Guess the vehicle sound", "vehicles"),
            ("Guess the Sound with musical instruments", "instruments"),
            ("בוא נשחק במשחק קולות החיות", "animals"),
            ("נחש את הקול, גרסת כלי רכב", "vehicles"),
            ("חידון קולות של כלי נגינה", "instruments"),
            ("Давай сыграем в угадай животное по звуку", "animals"),
            ("Угадай звук транспорта", "vehicles"),
            ("Викторина о звуках музыкальных инструментов", "instruments"),
        ] {
            assert_eq!(named(brief), Some(theme), "{brief}");
            if theme != "mixed" {
                assert_eq!(from_brief(brief), Some(theme), "{brief}");
            }
        }
        for brief in [
            "Play animal sounds",
            "Play the sound of a vehicle",
            "קולות של חיות",
            "Звуки животных",
            "I heard a sound quiz on TV",
            "Guess the Sound animals version and set a timer",
            "Don't play the vehicle quiz",
            "Now instruments",
        ] {
            assert_eq!(named(brief), None, "{brief}");
        }
        assert_eq!(from_brief("Guess the Sound"), None);
        assert_eq!(from_brief("Quiz with animals and vehicles"), None);
        assert_eq!(
            from_brief("A quick quiz about vehicles for kids"),
            Some("vehicles")
        );
    }
}
