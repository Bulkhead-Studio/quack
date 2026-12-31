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

#[derive(Clone, Copy)]
pub(super) enum Targets<'a> {
    Labels(&'a [&'a str]),
    Controls(&'a [&'a str]),
    Cards(usize),
}

/// Recognize the whole utterance. Searching inside it would also accept
/// negatives, quotations, comparisons and unrelated requests about an animal.
pub(super) fn resolve(raw: &str, targets: Targets<'_>) -> Option<Action> {
    let raw = strip_wake_prefix(raw);
    if raw.is_empty()
        || raw.len() > 384
        || raw.split_whitespace().any(|word| {
            matches!(word, "-" | "−" | "+")
                || word.starts_with(['-', '−', '+']) && word.contains(|c: char| c.is_ascii_digit())
        })
    {
        return None;
    }
    // A speaker may give both number and label, in either order. Resolve
    // each whole part independently. Never use one to overrule the other.
    if let Targets::Labels(_) = targets
        && let Some((left, right)) = raw.split_once([',', '،', '—'])
        && !right.contains([',', '،', '—'])
    {
        match (single(left, targets), single(right, targets)) {
            (Some(Action::Pick(a)), Some(Action::Pick(b))) => {
                return (a == b).then_some(Action::Pick(a));
            }
            (Some(_), Some(_)) => return None,
            // Retain polite single answers such as “the meadow, please”.
            _ => {}
        }
    }
    single(raw, targets)
}

/// Strip an explicit EN/HE/RU wake-word address ("Hey Quack, cow" -> "cow", "קוואק, פרה" -> "פרה",
/// "Эй Квак, утка" -> "утка") while leaving bare wake words empty and leaving non-wake greetings
/// like "היי, איזו חיה..." untouched.
fn strip_wake_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    let lower = trimmed.to_lowercase();
    let prefixes = [
        "hey quack",
        "ok quack",
        "okay quack",
        "quack",
        "היי קוואק",
        "שלום קוואק",
        "קוואק",
        "эй квак",
        "привет квак",
        "квак",
        "эй кряк",
        "привет кряк",
        "кряк",
    ];
    for prefix in prefixes {
        if let Some(rest_lower) = lower.strip_prefix(prefix) {
            let boundary_ok = rest_lower.is_empty()
                || rest_lower
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_alphanumeric());
            if !boundary_ok {
                continue;
            }
            // Slice on char count from `trimmed` so mixed-case ASCII/Cyrillic offsets stay valid.
            let prefix_chars = prefix.chars().count();
            let byte_off = trimmed
                .char_indices()
                .nth(prefix_chars)
                .map_or(trimmed.len(), |(idx, _)| idx);
            let tail = trimmed[byte_off..].trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | '،' | '—' | ':' | '!' | '.')
            });
            // Strip a dash separator ("Quack - cow") ONLY when not introducing a signed number ("Quack, -2").
            let tail = if let Some(after_dash) = tail.strip_prefix('-')
                && !after_dash
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            {
                after_dash.trim_start()
            } else {
                tail
            };
            return tail;
        }
    }
    trimmed
}

fn single(raw: &str, targets: Targets<'_>) -> Option<Action> {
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
        | "play that sound again"
        | "let me hear it again"
        | "שוב"
        | "עוד פעם"
        | "השמע שוב"
        | "שמע שוב"
        | "תשמיע שוב"
        | "תשמיע לי שוב"
        | "תשמיע שוב את הצליל"
        | "השמע שוב את הצליל"
        | "תשמיע את הצליל שוב"
        | "повтори"
        | "еще раз"
        | "повтори звук"
        | "повтори этот звук"
        | "проиграй еще раз"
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
    let request = phrase != words
        || ["i want ", "אני רוצה ", "я хочу "]
            .iter()
            .any(|prefix| phrase.starts_with(prefix));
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
            "i want to",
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
            "я хочу",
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
    let position = if crate::canvas_templates::is_counting_quiz(labels) {
        match trim_prefix(position, &["i heard", "i hear", "שמעתי", "я слышу"]) {
            "צליל אחד" => "אחד",
            count => trim_suffix(
                count,
                &[
                    "note",
                    "notes",
                    "צלילים",
                    "нота",
                    "ноту",
                    "ноты",
                    "звук",
                    "звука",
                ],
            ),
        }
    } else {
        position
    };
    let position = position
        .strip_suffix(" one")
        .filter(|n| ["st", "nd", "rd", "th"].iter().any(|s| n.ends_with(s)))
        .unwrap_or(position);
    let number = ordinal(&normalize_exact_phrase(position))
        .or_else(|| attached.as_deref().and_then(ordinal));
    // Check before Hebrew spelling normalization collapses the yods in טיימר.
    let timer = crate::voice::countdown::mentions_timer(phrase);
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
            || timer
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
        let replies = narrated_replies(label);
        if attached.as_ref() == Some(&name)
            || subject.is_some_and(|id| builtin_sound_subject(label) == Some(id))
            || replies.contains(&answer)
        {
            return 2;
        }
        // “I want water” isn't an answer just because Water Buffalo is visible.
        let words: Vec<_> = name.split_whitespace().collect();
        if request && replies.is_empty() && parts.len() == 1 && words.len() > 1 {
            return 0;
        }
        // A whole distinguishing part of a branch such as “Lily Pad Island”
        // also works, but never a shared fragment or a substring of a word.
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

/// The recorded duck story uses shorter destinations and different verb
/// forms. Bind each whole reply to its visible button, never a fixed slot.
fn narrated_replies(label: &str) -> &'static [&'static str] {
    match label {
        "Swim to Lily Pad Island" => &[
            "swim to the island",
            "swim to island",
            "to the island",
            "to island",
        ],
        "Explore the Golden Meadow" => &["explore the meadow", "explore meadow"],
        "Sail Home Under the Stars" => &["sail home"],
        "Walk Home Under the Stars" => &["walk home"],
        "לשחות אל אי החבצלות" => &[
            "אי",
            "האי",
            "לאי",
            "באי",
            "לאי החבצלות",
            "באי החבצלות",
            "נלך לאי",
        ],
        "לטייל באחו הפרחים" => &[
            "שדה",
            "לשדה",
            "בשדה",
            "שדה הפרחים",
            "לשדה הפרחים",
            "בשדה הפרחים",
            "נלך לשדה הפרחים",
            "אחו",
            "לאחו",
            "אחו הפרחים",
            "לאחו הפרחים",
        ],
        "לחזור הביתה אל הכוכבים" => &["נחזור הביתה"],
        "Поплыть к острову кувшинок" => &[
            "остров",
            "остров кувшинок",
            "на остров",
            "поплывем к острову",
        ],
        "Погулять по цветочному лугу" => &[
            "луг",
            "на луг",
            "цветочный луг",
            "на цветочный луг",
            "пойдем на луг",
        ],
        "Вернуться домой под звёзды" => &[
            "поплывем домой",
            "пойдем домой",
            "пойдем домой под звездами",
            "домой под звездами",
        ],
        _ => &[],
    }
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

// One vowel, doubled letter or adjacent transposition can reflect a familiar
// pronunciation or spelling. An arbitrary edit turns “lamp” into “lamb”.
fn close_spelling(a: &str, b: &str) -> bool {
    let a: Vec<_> = a.chars().collect();
    let b: Vec<_> = b.chars().collect();
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if a.len() < 4 || a.len() - b.len() > 1 || a.first() != b.first() {
        return false;
    }
    let i = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    if i == a.len() {
        return true;
    }
    if a.len() != b.len() {
        return (a[i] == a[i - 1] || matches!(a[i], 'e' | 'י' | 'ו' | 'ь')) && a[i + 1..] == b[i..];
    }
    let vowels = ["aeiouy", "аеёиоуыэюя", "יו"];
    if a[i + 1..] == b[i + 1..] {
        // Allow lion / lyon, but a short vowel swap also turns ball into bull.
        return matches!((a[i], b[i]), ('i', 'y') | ('y', 'i'))
            || a.len() >= 5
                && vowels
                    .iter()
                    .any(|set| set.contains(a[i]) && set.contains(b[i]));
    }
    a.len() >= 5
        && i + 1 < a.len()
        && a[i] == b[i + 1]
        && a[i + 1] == b[i]
        && a[i + 2..] == b[i + 2..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas_templates::{
        FastPackPayload, build_default_story_pack, quiz::QuizHistory, sound_opening,
    };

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
            ("Tiger", "I want a tyger please"),
            ("Tiger", "tigre"),
            ("ברווז", "זֶה הַבַּרְוָז"),
            ("כלב", "אני בוחר בכלב"),
            ("סוס", "אני בוחרת את הסוס"),
            ("אריה", "ארייה"),
            ("Собака", "Я выбираю сабаку"),
            ("Кот", "кошка"),
            ("Котёнок", "это котенок"),
            ("Swim to Lily Pad Island", "lily pad island"),
            ("Explore the Golden Meadow", "meaddow"),
            ("Explore the Golden Meadow", "Meaddow, please"),
            ("לשחות אל אי החבצלות", "לשחות אל אי החבצלות"),
            ("לשחות אל אי החבצלות", "אני בוחר באי"),
            ("לטייל באחו הפרחים", "אני בוחרת בשדה הפרחים"),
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
    fn game_spoken_near_names_leave_household_requests_alone() {
        for (label, request) in [
            ("Tiger", "I want a timer please"),
            ("Tamer", "Timer!"),
            ("Lamb", "I want a lamp please"),
            ("Bull", "I want a ball please"),
            ("Water Buffalo", "I want water"),
            ("Portuguese Water Dog", "water please"),
            ("Bear", "beer"),
            ("Horse", "the house"),
            ("טיגר", "אני רוצה טיימר, בבקשה"),
            ("יונק דבש", "אני רוצה דבש"),
            ("אורז", "אני רוצה אור"),
            ("Тайгер", "таймер, пожалуйста"),
            ("Слон", "сон"),
        ] {
            assert_eq!(
                resolve(request, Targets::Labels(&[label])),
                None,
                "{request}"
            );
        }
    }

    fn assert_pick(labels: &[&str], phrase: &str, index: usize) {
        assert_eq!(
            resolve(phrase, Targets::Labels(labels)),
            Some(Action::Pick(index)),
            "{phrase}"
        );
    }

    #[test]
    fn game_spoken_paired_answer_must_agree_on_one_displayed_position() {
        for (label, spoken, number, other) in [
            ("Duck", "the duck", "Number two", "number one"),
            ("ברווז", "הברווז", "מספר שתיים", "מספר אחת"),
            ("Утка", "утка", "Номер два", "номер один"),
        ] {
            let labels = ["Tiger", label, "Cow"];
            for (a, b) in [(number, spoken), (spoken, number)] {
                assert_pick(&labels, &format!("{a}, {b}"), 1);
            }
            for (a, b) in [
                (other, spoken),
                (spoken, other),
                (number, "no"),
                (number, "Tiger"),
            ] {
                assert_eq!(
                    resolve(&format!("{a}, {b}"), Targets::Labels(&labels)),
                    None
                );
            }
        }
    }

    #[test]
    fn game_spoken_counts_match_the_cue_and_button_on_every_deal() {
        for (lang, counts, replies) in [
            (
                "en",
                ["one", "two", "three", "four"],
                ["one note", "two notes", "three notes", "four notes"],
            ),
            (
                "he",
                ["אחד", "שניים", "שלושה", "ארבעה"],
                ["צליל אחד", "שני צלילים", "שלושה צלילים", "ארבעה צלילים"],
            ),
            (
                "ru",
                ["одна", "две", "три", "четыре"],
                ["Я слышу одну ноту", "две ноты", "три ноты", "четыре ноты"],
            ),
        ] {
            let mut history = QuizHistory::default();
            let mut previous = None;
            for _ in 0..4 {
                let FastPackPayload::ChoiceQuiz(quiz) = history.deal(&[], lang, None).unwrap() else {
                    panic!()
                };
                let first = sound_opening(&quiz).unwrap().0;
                assert_ne!(previous.as_ref(), Some(&first));
                previous = Some(first);
                assert_eq!(quiz.rounds.len(), counts.len());
                for (i, cue) in ["tap", "flip", "correct", "win"].into_iter().enumerate() {
                    let round = quiz
                        .rounds
                        .iter()
                        .find(|r| {
                            r.audio_cue
                                .as_deref()
                                .and_then(crate::canvas_templates::musical_clue)
                                == Some(cue)
                        })
                        .unwrap();
                    let labels: Vec<_> = round.choices.iter().map(|c| c.label.as_str()).collect();
                    assert_eq!(round.choices[i].id, round.correct_choice_id, "{lang} {cue}");
                    for (j, count) in counts.iter().enumerate() {
                        for phrase in [*count, replies[j], &(j + 1).to_string(), labels[j]] {
                            assert_pick(&labels, phrase, j);
                        }
                    }
                }
            }
            for reply in replies {
                assert_eq!(
                    resolve(reply, Targets::Labels(&["Dog", "Cat", "Duck", "Cow"])),
                    None
                );
            }
        }
    }

    #[test]
    fn game_spoken_duck_story_accepts_narrated_and_visible_choices_only_while_offered() {
        for (lang, separator, destinations, request) in [
            (
                "en",
                " or ",
                ["island", "meadow"],
                "I want to explore the meadow",
            ),
            (
                "he",
                " או ",
                ["לאי", "לשדה הפרחים"],
                "נלך לשדה הפרחים, בבקשה",
            ),
            ("ru", " или ", ["к острову", "на луг"], "Я хочу на луг!"),
        ] {
            let FastPackPayload::SpotlightStory(story) = build_default_story_pack(lang) else {
                panic!()
            };
            for scene in &story.scenes {
                let labels: Vec<_> = scene.choices.iter().map(|c| c.label.as_str()).collect();
                if scene.id != "start" {
                    for stale in [destinations[0], destinations[1], request] {
                        assert_eq!(resolve(stale, Targets::Labels(&labels)), None, "{stale}");
                    }
                }
                if labels.is_empty() {
                    continue;
                }
                // Exercise the actual question from the built-in story scene body.
                let question = scene.body.rsplit_once(". ").unwrap().1;
                let answers: Vec<_> = trim_prefix(question, &["Should we", "Shall we"])
                    .trim_end_matches('?')
                    .split(separator)
                    .collect();
                assert_eq!(answers.len(), labels.len());
                for (i, label) in labels.iter().enumerate() {
                    for phrase in [*label, answers[i], &(i + 1).to_string()] {
                        assert_pick(&labels, phrase, i);
                    }
                    if scene.id == "start" {
                        assert_pick(&labels, destinations[i], i);
                        assert_pick(&[labels[1], labels[0]], answers[i], 1 - i);
                        assert_eq!(resolve(answers[i], Targets::Labels(&[label, label])), None);
                    }
                }
                if scene.id == "start" {
                    assert_pick(&labels, request, 1);
                    for bad in [
                        question,
                        "home",
                        "הביתה",
                        "домой",
                        "не на луг",
                        "לא לאי",
                        "probably the meadow",
                    ] {
                        assert_eq!(resolve(bad, Targets::Labels(&labels)), None, "{bad}");
                    }
                }
            }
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

    #[test]
    fn wake_prefixed_answers_and_controls_resolve_in_en_he_ru_while_coaching_stays_none() {
        let en = ["Duck", "Cow", "Dog", "Lion"];
        assert_eq!(resolve("Hey Quack, cow", Targets::Labels(&en)), Some(Action::Pick(1)));
        assert_eq!(resolve("Quack, duck!", Targets::Labels(&en)), Some(Action::Pick(0)));
        assert_eq!(resolve("Hey Quack, 3", Targets::Labels(&en)), Some(Action::Pick(2)));
        assert_eq!(resolve("Hey Quack, replay", Targets::Labels(&en)), Some(Action::Replay));
        assert_eq!(resolve("Hey Quack, give me a hint", Targets::Labels(&en)), Some(Action::Hint));
        assert_eq!(resolve("Hey Quack", Targets::Labels(&en)), None);
        assert_eq!(resolve("Hey Quack, -2", Targets::Labels(&en)), None);
        assert_eq!(resolve("Quack, -1", Targets::Labels(&en)), None);
        assert_eq!(resolve("Quack - cow", Targets::Labels(&en)), Some(Action::Pick(1)));
        assert_eq!(resolve("Hey Quack, set a 3 minute timer", Targets::Labels(&en)), None);

        let he = ["ברווז", "פרה", "כלב", "אריה"];
        assert_eq!(resolve("קוואק, פרה", Targets::Labels(&he)), Some(Action::Pick(1)));
        assert_eq!(resolve("היי קוואק, 2", Targets::Labels(&he)), Some(Action::Pick(1)));
        assert_eq!(resolve("קוואק, עוד פעם", Targets::Labels(&he)), Some(Action::Replay));
        assert_eq!(resolve("היי, איזו חיה עושה את הקול הזה?", Targets::Labels(&he)), None);

        let ru = ["Утка", "Корова", "Собака", "Лев"];
        assert_eq!(resolve("Эй Квак, утка", Targets::Labels(&ru)), Some(Action::Pick(0)));
        assert_eq!(resolve("Привет Кряк, 4", Targets::Labels(&ru)), Some(Action::Pick(3)));
        assert_eq!(resolve("Квак, повтори", Targets::Labels(&ru)), Some(Action::Replay));
    }
}
