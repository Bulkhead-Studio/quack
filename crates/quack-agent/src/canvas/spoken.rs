// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Parse a single answer against the options on screen. A card number is a
//! position on the original board, even after a pair has disappeared from play.
//! Neither the answer key nor the hidden deck enters the parser.

use crate::pack_index::normalize_exact_phrase;
use crate::sounds_pipeline::builtin_sound_subject;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Pick(usize),
    Hint,
    Replay,
    Next,
}

pub(super) enum Targets<'a> {
    Labels(&'a [&'a str]),
    Controls(&'a [&'a str]),
    Cards(usize),
}

/// Recognize the whole utterance. Searching inside it would also accept
/// negatives, quotations, comparisons and unrelated requests about an animal.
pub(super) fn resolve(raw: &str, targets: Targets<'_>) -> Option<Action> {
    if raw.len() > 384
        || raw.split_whitespace().any(|word| {
            matches!(word, "-" | "−" | "+")
                || word.starts_with(['-', '−', '+']) && word.contains(|c: char| c.is_ascii_digit())
        })
    {
        return None;
    }
    let clean = raw
        .to_lowercase()
        .replace(['\u{301}', '\u{200e}', '\u{200f}', '\'', '’'], "")
        .replace(
            |c: char| {
                ('\u{0591}'..='\u{05bd}').contains(&c)
                    || matches!(c, '\u{05bf}' | '\u{05c1}' | '\u{05c2}' | '\u{05c7}')
            },
            "",
        )
        .replace('ё', "е");
    let words = clean
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let polite = ["please", "בבקשה", "пожалуйста"];
    let phrase = trim_suffix(trim_prefix(&words, &polite), &polite);
    if phrase.is_empty()
        || phrase.starts_with("אל ")
        || phrase.contains(' ')
            && phrase.split_whitespace().any(|word| {
                matches!(
                    word,
                    "not"
                        | "no"
                        | "dont"
                        | "never"
                        | "or"
                        | "instead"
                        | "לא"
                        | "או"
                        | "не"
                        | "нет"
                        | "или"
                        | "ни"
                )
            })
    {
        return None;
    }
    let control = match phrase {
        "hint"
        | "a hint"
        | "give me a hint"
        | "show hint"
        | "show me a hint"
        | "רמז"
        | "תן רמז"
        | "תן לי רמז"
        | "אפשר רמז"
        | "подсказка"
        | "подсказку"
        | "дай подсказку"
        | "подскажи" => Some(Action::Hint),
        "again"
        | "replay"
        | "repeat"
        | "listen again"
        | "play again"
        | "play it again"
        | "replay the sound"
        | "play the sound again"
        | "שוב"
        | "עוד פעם"
        | "השמע שוב"
        | "שמע שוב"
        | "תשמיע שוב"
        | "תשמיע לי שוב"
        | "повтори"
        | "еще раз"
        | "повтори звук"
        | "включи еще раз" => Some(Action::Replay),
        "next"
        | "next round"
        | "next question"
        | "skip"
        | "continue"
        | "הבא"
        | "הבאה"
        | "דלג"
        | "תדלג"
        | "המשך"
        | "תמשיך"
        | "дальше"
        | "следующий"
        | "следующая"
        | "следующий вопрос"
        | "пропусти"
        | "продолжай" => Some(Action::Next),
        _ => None,
    };
    let answer = trim_prefix(
        phrase,
        &[
            "i think its",
            "i think it is",
            "i think",
            "my answer is",
            "the answer is",
            "it is",
            "its",
            "i choose",
            "i pick",
            "i want",
            "ill take",
            "choose",
            "pick",
            "select",
            "אני בוחר",
            "אני בוחרת",
            "אני רוצה",
            "בחרתי",
            "תבחר",
            "התשובה היא",
            "זה",
            "זאת",
            "זו",
            "я выбираю",
            "я думаю это",
            "выбираю",
            "выбери",
            "мой ответ",
            "это",
        ],
    );
    let answer = trim_prefix(answer, &["the", "a", "an", "את"]);
    // Hebrew attaches the preposition to the answer after “I choose”.
    // Keep the original too, since a name can itself start with bet.
    let attached = answer
        .strip_prefix('ב')
        .filter(|_| {
            ["אני בוחר ", "אני בוחרת ", "בחרתי "]
                .iter()
                .any(|p| phrase.starts_with(p))
        })
        .map(normalize_exact_phrase);
    let controls = matches!(targets, Targets::Controls(_));
    let (labels, count, position) = match targets {
        Targets::Labels(labels) | Targets::Controls(labels) => (
            labels,
            labels.len(),
            trim_suffix(
                trim_prefix(
                    answer,
                    &[
                        "option",
                        "choice",
                        "answer",
                        "אפשרות",
                        "האפשרות",
                        "באפשרות",
                        "תשובה",
                        "התשובה",
                        "בחירה",
                        "הבחירה",
                        "вариант",
                        "ответ",
                    ],
                ),
                &["option", "choice", "answer", "вариант", "ответ"],
            ),
        ),
        Targets::Cards(count) => {
            let card = trim_prefix(
                answer,
                &[
                    "flip",
                    "turn over",
                    "open",
                    "הפוך",
                    "תהפוך",
                    "תפתח",
                    "פתח",
                    "открой",
                    "переверни",
                ],
            );
            let card = trim_prefix(card, &["the", "את"]);
            let names = [
                "card",
                "קלף",
                "הקלף",
                "כרטיס",
                "הכרטיס",
                "карта",
                "карту",
                "карточка",
                "карточку",
            ];
            (
                &[][..],
                count,
                trim_suffix(trim_prefix(card, &names), &names),
            )
        }
    };
    let position = trim_prefix(position, &["number", "מספר", "במספר", "номер", "the"]);
    let position = position
        .strip_suffix(" one")
        .filter(|n| ["st", "nd", "rd", "th"].iter().any(|s| n.ends_with(s)))
        .unwrap_or(position);
    let number = ordinal(&normalize_exact_phrase(position))
        .or_else(|| attached.as_deref().and_then(ordinal));
    let key = normalize_exact_phrase(answer);
    let subject = builtin_sound_subject(answer).or_else(|| builtin_sound_subject(&key));
    let parts: Vec<_> = key.split_whitespace().collect();
    let match_name = |label: &str| {
        let name = normalize_exact_phrase(&label.replace(['\'', '’', '\u{301}'], ""));
        let numeric_label = number.is_some()
            && position == answer
            && (name.parse::<usize>().is_ok() || key.parse::<usize>().is_ok())
            && ordinal(&name) == number;
        if name == key || numeric_label {
            return 3;
        }
        if key.is_empty()
            || control.is_some()
            || number.is_some()
            || matches!(
                key.as_str(),
                "start"
                    | "stop"
                    | "play"
                    | "pause"
                    | "close"
                    | "no"
                    | "not"
                    | "dont"
                    | "never"
                    | "עצור"
                    | "לא"
                    | "אל"
                    | "стоп"
                    | "нет"
                    | "не"
            )
        {
            return 0;
        }
        // Match a known synonym only through the displayed name, never
        // through a pack ID, cue, solution or another round.
        if attached.as_ref() == Some(&name)
            || subject.is_some_and(|id| builtin_sound_subject(label) == Some(id))
        {
            return 2;
        }
        // A whole distinguishing part of a branch such as “Lily Pad Island”
        // also works, but never a shared fragment or a substring of a word.
        let words: Vec<_> = name.split_whitespace().collect();
        if !parts
            .iter()
            .any(|w| w.chars().count() >= 3 && !matches!(*w, "the" | "and" | "one" | "under"))
        {
            return 0;
        }
        words
            .windows(parts.len())
            .map(|span| {
                if span == parts {
                    return 2;
                }
                let mut changed = span.iter().zip(&parts).filter(|(a, b)| a != b);
                u8::from(
                    changed.next().is_some_and(|(a, b)| near(a, b)) && changed.next().is_none(),
                )
            })
            .max()
            .unwrap_or(0)
    };
    let mut best = 0;
    let mut pick = None;
    for (i, label) in labels.iter().enumerate() {
        let score = match_name(label);
        if score > best {
            best = score;
            pick = Some(i);
        } else if score == best {
            pick = None;
        }
    }
    if best > 0 {
        let i = pick?;
        return ((control.is_none() || controls && best == 3)
            && number.is_none_or(|n| n > count || i + 1 == n))
        .then_some(Action::Pick(i));
    }
    control.or_else(|| number.filter(|&n| n <= count).map(|n| Action::Pick(n - 1)))
}

fn trim_prefix<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    prefixes
        .iter()
        .find_map(|p| text.strip_prefix(p)?.strip_prefix(' '))
        .unwrap_or(text)
}

fn trim_suffix<'a>(text: &'a str, suffixes: &[&str]) -> &'a str {
    suffixes
        .iter()
        .find_map(|s| text.strip_suffix(s)?.strip_suffix(' '))
        .unwrap_or(text)
}

// The largest supported board has eight pairs. Use exact enumeration only,
// including Hebrew gender variants and Russian accusatives after “flip”.
fn ordinal(s: &str) -> Option<usize> {
    let s = match s.split_once(' ') {
        Some((n, "й" | "я" | "ю" | "е" | "ый" | "ой" | "ая" | "ую"))
            if n.bytes().all(|c| c.is_ascii_digit()) =>
        {
            n
        }
        _ => s,
    };
    Some(match s {
        "1" | "1st" | "one" | "first" | "אחד" | "אחת" | "ראשון" | "ראשונה" | "один" | "одна"
        | "одну" | "одно" | "первый" | "первая" | "первое" | "первую" => {
            1
        }
        "2" | "2nd" | "two" | "second" | "שנים" | "שתים" | "שני" | "שניה" | "два" | "две"
        | "второй" | "вторая" | "второе" | "вторую" => 2,
        "3" | "3rd" | "three" | "third" | "שלוש" | "שלושה" | "שלישי" | "שלישית" | "три"
        | "третий" | "третья" | "третье" | "третью" => 3,
        "4" | "4th" | "four" | "fourth" | "ארבע" | "ארבעה" | "רביעי" | "רביעית" | "четыре"
        | "четвертый" | "четвертая" | "четвертое" | "четвертую" => {
            4
        }
        "5" | "5th" | "five" | "fifth" | "חמש" | "חמישה" | "חמישי" | "חמישית" | "пять"
        | "пятый" | "пятая" | "пятое" | "пятую" => 5,
        "6" | "6th" | "six" | "sixth" | "שש" | "שישה" | "שישי" | "שישית" | "шесть" | "шестой"
        | "шестая" | "шестое" | "шестую" => 6,
        "7" | "7th" | "seven" | "seventh" | "שבע" | "שבעה" | "שביעי" | "שביעית" | "семь"
        | "седьмой" | "седьмая" | "седьмое" | "седьмую" => 7,
        "8" | "8th" | "eight" | "eighth" | "שמונה" | "שמיני" | "שמינית" | "восемь" | "восьмой"
        | "восьмая" | "восьмое" | "восьмую" => 8,
        "9" | "9th" | "nine" | "ninth" | "תשע" | "תשעה" | "תשיעי" | "תשיעית" | "девять"
        | "девятый" | "девятая" | "девятое" | "девятую" => 9,
        "10" | "10th" | "ten" | "tenth" | "עשר" | "עשרה" | "עשירי" | "עשירית" | "десять"
        | "десятый" | "десятая" | "десятое" | "десятую" => 10,
        "11"
        | "11th"
        | "eleven"
        | "eleventh"
        | "אחד עשר"
        | "אחת עשרה"
        | "одиннадцать"
        | "одиннадцатый"
        | "одиннадцатая"
        | "одиннадцатую" => 11,
        "12"
        | "12th"
        | "twelve"
        | "twelfth"
        | "שנים עשר"
        | "שתים עשרה"
        | "двенадцать"
        | "двенадцатый"
        | "двенадцатая"
        | "двенадцатую" => 12,
        "13"
        | "13th"
        | "thirteen"
        | "thirteenth"
        | "שלושה עשר"
        | "שלוש עשרה"
        | "тринадцать"
        | "тринадцатый"
        | "тринадцатая"
        | "тринадцатую" => 13,
        "14"
        | "14th"
        | "fourteen"
        | "fourteenth"
        | "ארבעה עשר"
        | "ארבע עשרה"
        | "четырнадцать"
        | "четырнадцатый"
        | "четырнадцатая"
        | "четырнадцатую" => 14,
        "15"
        | "15th"
        | "fifteen"
        | "fifteenth"
        | "חמישה עשר"
        | "חמש עשרה"
        | "пятнадцать"
        | "пятнадцатый"
        | "пятнадцатая"
        | "пятнадцатую" => 15,
        "16"
        | "16th"
        | "sixteen"
        | "sixteenth"
        | "שישה עשר"
        | "שש עשרה"
        | "шестнадцать"
        | "шестнадцатый"
        | "шестнадцатая"
        | "шестнадцатую" => 16,
        _ => return None,
    })
}

/// Compare one spoken word at a time. Small changes to short names are
/// especially risky (“cat” / “car”), so allow only familiar spelling variants.
fn near(a: &str, b: &str) -> bool {
    if !a.chars().chain(b.chars()).all(char::is_alphabetic) {
        return false;
    }
    // In “я выбираю собаку” the spoken object is accusative, while the
    // option is displayed in the nominative (“собака”).
    let (a, b) = match (a.strip_suffix('а'), b.strip_suffix('у')) {
        (Some(stem), Some(spoken)) => (stem, spoken),
        _ => (a, b),
    };
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() && a.len() >= 3 && b.len() >= 3 {
        let fold = |w: &str| {
            w.replace("ph", "f")
                .replace("ck", "k")
                .replace("ca", "ka")
                .replace("aw", "o")
        };
        let (x, y) = (fold(a), fold(b));
        if x == y || ((x != a || y != b) && x.len().min(y.len()) >= 5 && close_spelling(&x, &y)) {
            return true;
        }
    }
    close_spelling(a, b)
}

fn close_spelling(a: &str, b: &str) -> bool {
    let a: Vec<_> = a.chars().collect();
    let b: Vec<_> = b.chars().collect();
    let limit = match a.len().max(b.len()) {
        0..=3 => return false,
        4..=7 => 1,
        _ => 2,
    };
    if a.len().abs_diff(b.len()) > limit || a.first() != b.first() {
        return false;
    }
    let mut row: Vec<_> = (0..=b.len()).collect();
    let mut prev = row.clone();
    let mut next = row.clone();
    for (i, x) in a.iter().enumerate() {
        next[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let mut cost = (next[j] + 1)
                .min(row[j + 1] + 1)
                .min(row[j] + usize::from(x != y));
            if i > 0 && j > 0 && a[i - 1] == *y && b[j - 1] == *x {
                cost = cost.min(prev[j - 1] + 1);
            }
            next[j + 1] = cost;
        }
        std::mem::swap(&mut prev, &mut row);
        std::mem::swap(&mut row, &mut next);
    }
    row[b.len()] <= limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_spoken_controls_are_whole_requests_in_all_three_languages() {
        for (action, phrases) in [
            (
                Action::Hint,
                ["give me a hint", "תן לי רמז", "дай подсказку"],
            ),
            (Action::Replay, ["play it again", "השמע שוב", "ещё раз"]),
            (Action::Next, ["next round", "הבא", "дальше"]),
        ] {
            for phrase in phrases {
                assert_eq!(
                    resolve(phrase, Targets::Labels(&[])),
                    Some(action),
                    "{phrase}"
                );
                assert_eq!(resolve(&format!("{phrase}, 2"), Targets::Cards(4)), None);
            }
        }
    }

    #[test]
    fn game_spoken_numbers_follow_the_printed_positions_through_card_sixteen() {
        for i in 1..=16 {
            assert_eq!(
                resolve(&i.to_string(), Targets::Cards(16)),
                Some(Action::Pick(i - 1))
            );
            assert_eq!(resolve(&i.to_string(), Targets::Cards(i - 1)), None);
        }
        for (i, variants) in [
            (
                1,
                [
                    "flip the first card",
                    "הקלף הראשון",
                    "переверни первую карточку",
                ],
            ),
            (2, ["the second one please", "שתיים", "вторую карту"]),
            (3, ["card number three", "תפתח את הקלף השלישי", "номер три"]),
            (4, ["fourth", "ארבעה", "четвёртая"]),
            (5, ["five", "חמישית", "пятый"]),
            (6, ["6th", "שישה", "шесть"]),
            (7, ["seven", "שביעי", "седьмой"]),
            (8, ["eighth", "שמינית", "восемь"]),
            (9, ["nine", "תשע", "девятую"]),
            (10, ["tenth", "עשירי", "десять"]),
            (11, ["eleven", "אחת עשרה", "одиннадцатая"]),
            (12, ["twelfth", "שניים עשר", "двенадцать"]),
            (13, ["thirteen", "שלוש עשרה", "тринадцатый"]),
            (14, ["fourteenth", "ארבעה עשר", "четырнадцатую"]),
            (15, ["fifteen", "חמש עשרה", "пятнадцатая"]),
            (
                16,
                ["open card 16", "קלף מספר שש עשרה", "открой карточку 16-ю"],
            ),
        ] {
            for input in variants {
                assert_eq!(
                    resolve(input, Targets::Cards(16)),
                    Some(Action::Pick(i - 1)),
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn game_spoken_names_allow_local_spelling_and_a_unique_distinctive_branch() {
        for (label, spoken) in [
            ("Duck", "It's a duk!"),
            ("Cat", "kat"),
            ("Dog", "dawg"),
            ("Elephant", "an elefant"),
            ("Elephant", "elefent"),
            ("Lion", "Lyon"),
            ("ברווז", "זֶה הַבַּרְוָז"),
            ("כלב", "אני בוחר בכלב"),
            ("סוס", "אני בוחרת את הסוס"),
            ("אריה", "ארייה"),
            ("Собака", "Я выбираю сабаку"),
            ("Кот", "кошка"),
            ("Котёнок", "это котенок"),
            ("Swim to Lily Pad Island", "lily pad island"),
            ("Explore the Golden Meadow", "meaddow"),
            ("לשחות אל אי החבצלות", "לשחות אל אי החבצלות"),
            ("Погулять по цветочному лугу", "по цветочному лугу"),
        ] {
            assert_eq!(
                resolve(spoken, Targets::Labels(&["Bear", label])),
                Some(Action::Pick(1)),
                "{spoken}"
            );
        }
        for input in [
            "I choose option number two",
            "the 2nd option",
            "בחירה מספר 2",
            "תשובה שנייה",
            "אני בוחר את השנייה",
            "אני בוחרת בשנייה",
            "второй вариант",
            "ответ номер два",
        ] {
            assert_eq!(
                resolve(input, Targets::Labels(&["Pond", "Hill"])),
                Some(Action::Pick(1)),
                "{input}"
            );
        }
    }

    #[test]
    fn game_spoken_rejects_ambiguous_negative_conflicting_and_unrelated_input() {
        let labels = ["Duck", "Deer", "Gray Wolf", "Gray Whale"];
        for bad in [
            "",
            "0",
            "1.2",
            "-2",
            "number -1",
            "number − 1",
            "2 or 3",
            "five",
            "3 4",
            "duck or deer",
            "not duck",
            "no, the second one",
            "I didn't choose duck",
            "don't pick 2",
            "Duck, number two",
            "replay and pick two",
            "play a duck sound",
            "what did the duck say?",
            "I have two children",
            "set a timer for two minutes",
            "if I say duck, pick one",
            "מי אמר שתיים",
            "לא השני",
            "אל תבחר שתיים",
            "два или три",
            "не второй",
            "включи звук утки",
            "gray",
            "גריי",
            "luck",
            "flip card 2",
        ] {
            assert_eq!(resolve(bad, Targets::Labels(&labels)), None, "{bad}");
        }
        for (input, choices) in [
            ("duk", ["Duck", "Duke"]),
            ("cat", ["Cat", "CAT!"]),
            ("two", ["two", "three"]),
            ("two", ["2", "3"]),
            ("2", ["2", "4"]),
            ("not", ["Note", "Beat"]),
            ("start", ["Star", "Moon"]),
            ("next", ["Next", "Turn back"]),
            ("red", ["Red fox", "Red frog"]),
        ] {
            assert_eq!(resolve(input, Targets::Labels(&choices)), None, "{input}");
        }
        assert_eq!(resolve("duck", Targets::Cards(4)), None);
        assert_eq!(resolve("card 2 and 3", Targets::Cards(4)), None);
        assert_eq!(
            resolve("option two", Targets::Labels(&["2", "3"])),
            Some(Action::Pick(1))
        );
    }
}
