// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A spoken rule binds one short cue for a live session. Only the cue is
//! retained. Neither the response nor the cue is logged or persisted.
//! Streaming can hold a possible quote. Only a complete rule arms the game.

use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct WordGame {
    active: Option<(String, Instant)>,
}

const MAX_CUE_BYTES: usize = 128;
const MAX_CUE_WORDS: usize = 12;

fn normalize(text: &str) -> Option<String> {
    (text.len() <= 1024).then(|| super::key(text))
}

// Recognition is broader than execution. Keep these inflections local to
// quote matching so they never widen permission to start a real countdown.
fn cue_quantity(word: &str) -> Option<u64> {
    crate::voice::countdown::quantity(word).or_else(|| {
        Some(match word {
            "zero" | "אפס" | "ноль" | "нуль" => 0,
            "одно" | "одной" | "одного" => 1,
            "שתיים" | "שתים" | "שניים" | "двух" => 2,
            "שלושה" | "שלש" | "שלשה" | "трех" => 3,
            "ארבעה" | "четырех" => 4,
            "חמישה" | "חמשה" | "пяти" => 5,
            "שישה" | "ששה" | "шести" => 6,
            "שבעה" | "семи" => 7,
            "восьми" => 8,
            "תשעה" | "девяти" => 9,
            "עשרה" | "десяти" => 10,
            "одиннадцати" => 11,
            "двенадцати" => 12,
            "thirteen" | "тринадцать" | "тринадцати" => 13,
            "fourteen" | "четырнадцать" | "четырнадцати" => 14,
            "пятнадцати" => 15,
            "sixteen" | "шестнадцать" | "шестнадцати" => 16,
            "seventeen" | "семнадцать" | "семнадцати" => 17,
            "eighteen" | "восемнадцать" | "восемнадцати" => 18,
            "nineteen" | "девятнадцать" | "девятнадцати" => 19,
            "seventy" | "שבעים" | "семьдесят" => 70,
            "eighty" | "שמונים" | "восемьдесят" => 80,
            "ninety" | "תשעים" | "девяносто" => 90,
            "hundred" | "מאה" | "сто" => 100,
            "מאתיים" | "двести" => 200,
            "триста" => 300,
            "четыреста" => 400,
            "пятьсот" => 500,
            "шестьсот" => 600,
            "семьсот" => 700,
            "восемьсот" => 800,
            "девятьсот" => 900,
            "thousand" | "אלף" | "тысяча" | "тысячу" => 1000,
            _ => return None,
        })
    })
}

// Recognizers freely alternate cardinals and digits. Use the countdown
// vocabulary so a command the appliance understands stays a quoted cue.
// Preserve separate numeric fields, including decimal components. Never
// fuzzy-match a changed quantity, verb, unit, label or negation.
fn numeric_cue(text: &str) -> String {
    use self::cue_quantity as quantity;
    let mut input = text.split_whitespace().peekable();
    let mut output = Vec::new();
    let mut timer = false;
    while let Some(mut word) = input.next() {
        if timer && word == "ל" && input.peek().is_some_and(|w| quantity(w).is_some()) {
            word = input.next().unwrap();
        }
        if timer
            && let Some(n) = word.strip_prefix('ל')
            && quantity(n).is_some()
        {
            word = n;
        }
        timer = word == "טיימר";
        if matches!(word, "a" | "an" | "the") && input.peek() == Some(&"timer") {
            continue;
        }
        let value = if matches!(word, "a" | "an")
            && !matches!(input.peek(), Some(&"second" | &"minute" | &"hour"))
        {
            None
        } else {
            quantity(word)
        };
        if let Some(mut n) = value {
            if (1..=9).contains(&n)
                && matches!(input.peek(), Some(&"עשרה" | &"עשר"))
                && word.chars().all(|c| ('א'..='ת').contains(&c))
            {
                input.next();
                n += 10;
            } else if (20..=90).contains(&n)
                && n % 10 == 0
                && word.chars().all(char::is_alphabetic)
                && let Some(&next) = input.peek()
                && !matches!(next, "a" | "an")
                && next.chars().all(char::is_alphabetic)
                && let Some(unit @ 1..=9) = quantity(next.strip_prefix('ו').unwrap_or(next))
            {
                n += unit;
                input.next();
            }
            output.push(n.to_string());
        } else {
            output.push(word.to_owned());
        }
    }
    output.join(" ")
}

enum Rule {
    Pending,
    Bound(String),
}

struct Setup<'a> {
    body: &'a [&'a str],
    replies: &'static [&'static str],
    prompts: &'static [&'static str],
}

impl<'a> Setup<'a> {
    fn parse(words: &'a [&'a str]) -> Option<Self> {
        for i in 0..words.len() {
            let rule = match &words[i..] {
                ["when" | "whenever" | "if", "i", "say" | "speak", body @ ..] => Self {
                    body,
                    replies: &["say", "reply", "answer", "respond"],
                    prompts: &[
                        "you", "then", "please", "just", "only", "should", "will", "ll",
                    ],
                },
                ["כשאני" | "שאני", "אומר" | "אומרת" | "אגיד", body @ ..]
                | [
                    "כש" | "כאשר" | "אם",
                    "אני",
                    "אומר" | "אומרת" | "אגיד",
                    body @ ..,
                ] => Self {
                    body,
                    replies: &[
                        "תגיד",
                        "תגידי",
                        "תענה",
                        "תעני",
                        "תאמר",
                        "תאמרי",
                        "אומר",
                        "אומרת",
                    ],
                    prompts: &["אז", "אתה", "את", "ואתה", "ואת", "רק", "פשוט", "בבקשה"],
                },
                [
                    "когда" | "если",
                    "я",
                    "скажу" | "говорю" | "произнесу",
                    body @ ..,
                ] => Self {
                    body,
                    replies: &[
                        "скажи",
                        "говори",
                        "ответь",
                        "отвечай",
                        "скажешь",
                        "ответишь",
                    ],
                    prompts: &["а", "ты", "просто", "только", "тогда", "пожалуйста"],
                },
                _ => continue,
            };
            return (!negated(&words[..i])).then_some(rule);
        }
        None
    }

    fn rule(&self, mut raw: &str) -> Option<Rule> {
        // Locate the reply clause, skipping trailing asides. A title in
        // the cue can itself contain a reply verb or a pronoun.
        let mut comma = None;
        while let Some((head, part)) = raw.rsplit_once([',', '،', '—']) {
            let end = comma.unwrap_or(self.body.len());
            let Some(at @ 1..) = end.checked_sub(normalize(part)?.split_whitespace().count())
            else {
                break;
            };
            comma = Some(at);
            if self.body[at..end].iter().any(|w| self.replies.contains(w)) {
                break;
            }
            raw = head;
        }
        // Unpunctuated ASR needs the grammatical fallback.
        let end = comma.unwrap_or_else(|| {
            let mut end = (1..self.body.len())
                .find(|&i| self.replies.contains(&self.body[i]))
                .unwrap_or(self.body.len());
            while end > 1 && self.prompts.contains(&self.body[end - 1]) {
                end -= 1;
            }
            end
        });
        let (cue, mut reply) = self.body.split_at(end);
        if cue.len() > MAX_CUE_WORDS || negated(cue) {
            return None;
        }
        let cue = cue.join(" ");
        if cue.len() > MAX_CUE_BYTES {
            return None;
        }
        while let [word, rest @ ..] = reply
            && self.prompts.contains(word)
        {
            reply = rest;
        }
        let partial = |part: &str| {
            self.prompts
                .iter()
                .chain(self.replies)
                .any(|w| w.starts_with(part))
        };
        match reply {
            [] | ["reply" | "respond" | "answer", "with"] => Some(Rule::Pending),
            [part] if partial(part) => Some(Rule::Pending),
            ["answer", "the", ..] | ["respond" | "reply", "to", ..] => None,
            [verb, _, ..] if self.replies.contains(verb) && !cue.is_empty() => {
                Some(Rule::Bound(cue))
            }
            _ => None,
        }
    }
}

fn negated(words: &[&str]) -> bool {
    words.iter().enumerate().any(|(i, w)| {
        // A mid-cue "לא, בעצם" revises the quoted words themselves.
        if i > 0 && *w == "לא" && words.get(i + 1) == Some(&"בעצם") {
            return false;
        }
        matches!(
            *w,
            "not" | "never" | "dont" | "אל" | "לא" | "не" | "никогда"
        )
    }) || words.windows(2).any(|w| w == ["don", "t"])
}

fn setup(normal: &str, raw: &str) -> Option<Rule> {
    Setup::parse(&normal.split_whitespace().collect::<Vec<_>>())?.rule(raw)
}

// Permit ASR word splits/joins, but keep number boundaries (e.g. 1.5 vs 15).
fn compact(text: &str) -> String {
    let joined = if text.chars().any(char::is_numeric) {
        text.to_owned()
    } else {
        text.replace(' ', "")
    };
    joined.replace("מוסיקה", "מוזיקה")
}

// Only vary the command frame. The entire target, including any qualifiers,
// must still agree. Never use edit distance on an action, title or duration.
fn control(text: &str, prefix: bool) -> Option<(&str, &str)> {
    let (verb, tail) = text.split_once(' ')?;
    Some(match verb {
        "pause" | "resume" | "stop" if prefix && "the".starts_with(tail) => (verb, ""),
        "pause" | "resume" | "stop" => (verb, tail.strip_prefix("the ").unwrap_or(tail)),
        "תעצור" | "תעצר" | "עצור" | "עצר" | "תעצרי" | "עצרי" => {
            let tail = tail.strip_prefix("רגע ").unwrap_or(tail);
            let target = tail.strip_prefix("את ").unwrap_or(tail);
            (
                "עצור",
                match target {
                    "המוזיקה" | "המוסיקה" => "מוזיקה",
                    _ => target,
                },
            )
        }
        "поставь" => (
            "приостанови",
            tail.strip_suffix(" на паузу")
                .or_else(|| tail.strip_prefix("на паузу "))?,
        ),
        "приостанови" => (verb, tail),
        _ => return None,
    })
}

impl WordGame {
    fn matches(&self, normal: &str, prefix: bool) -> bool {
        let Some((spoken, since)) = &self.active else {
            return false;
        };
        if normal.is_empty() || since.elapsed() >= Duration::from_secs(60) {
            return false;
        }
        if spoken == normal || (prefix && spoken.starts_with(normal)) {
            return true;
        }
        // Joining ASR fragments must never absorb a newly spoken negation.
        if negated(&normal.split_whitespace().collect::<Vec<_>>()) {
            return false;
        }
        let agrees = |a: &str, b: &str| {
            // Limit the difference to two word boundaries on a final.
            if !prefix
                && a.split_whitespace()
                    .count()
                    .abs_diff(b.split_whitespace().count())
                    > 2
            {
                return false;
            }
            let (a, b) = (compact(a), compact(b));
            a == b
                || (prefix && (a.starts_with(&b) || a.replace("מוזיקה", "מוסיקה").starts_with(&b)))
        };
        agrees(spoken, normal)
            || ((spoken.chars().any(char::is_numeric) || normal.chars().any(char::is_numeric))
                && agrees(&numeric_cue(spoken), &numeric_cue(normal)))
            || matches!((control(spoken, false), control(normal, prefix)),
                (Some((a, left)), Some((b, right))) if a == b && agrees(left, right))
    }

    pub fn observe(&mut self, text: &str) {
        let Some(normal) = normalize(text) else {
            self.active = None;
            return;
        };
        if let Some(Rule::Bound(cue)) = setup(&normal, text) {
            self.active = Some((cue, Instant::now()));
        } else if !normal.is_empty() && !self.matches(&normal, false) {
            self.active = None;
        }
    }

    pub fn protects(&self, text: &str) -> bool {
        normalize(text).is_some_and(|s| {
            self.matches(&s, false) || matches!(setup(&s, text), Some(Rule::Bound(_)))
        })
    }

    /// Native calls can race the first transcript. Until the rule expires,
    /// a quoted command and a genuine request need words to distinguish them.
    pub fn awaiting_cue(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(60))
    }

    pub fn holds_prefix(&self, text: &str) -> bool {
        self.active.is_some() && normalize(text).is_some_and(|s| self.matches(&s, true))
    }

    /// A full first-person quote opener can precede the reply verb by
    /// several deltas. This provisional check never authorizes a final veto.
    pub fn setup_prefix(text: &str) -> bool {
        normalize(text).is_some_and(|s| setup(&s, text).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_cue_equivalence_never_applies_the_example_command() {
        for (rule, same, different) in [
            (
                "When I say set a timer for seven minutes, just say rainbow.",
                "Set a timer for 7 minutes",
                "Set a timer for 17 minutes",
            ),
            (
                "When I say set a timer for 7 minutes, say rainbow.",
                "Set a timer for seven minutes",
                "Set a timer for seven seconds",
            ),
            (
                "כשאני אומר שים טיימר לשבע דקות אתה תגיד קשת",
                "שים טיימר ל-7 דקות",
                "שים טיימר ל-8 דקות",
            ),
            (
                "כשאני אומר שים טיימר ל7 דקות, תגיד קשת",
                "שים טיימר לשבע דקות",
                "שים טיימר לשבע דקות וחצי",
            ),
            (
                "Когда я скажу поставь таймер на семь минут, а ты отвечай радуга.",
                "Поставь таймер на 7 минут.",
                "Поставь таймер на 7 минут для чая",
            ),
            (
                "Когда я скажу поставь таймер на 7 минут, скажи радуга.",
                "Поставь таймер на семь минут",
                "Не поставь таймер на семь минут",
            ),
            (
                "When I say set a timer for 1.5 minutes, say rainbow.",
                "Set a timer for 1.5 minutes",
                "Set a timer for 15 minutes",
            ),
            (
                "When I say set a timer for twenty five minutes, say rainbow.",
                "Set a timer for 25 minutes",
                "Set a timer for twenty minutes",
            ),
        ] {
            let mut game = WordGame::default();
            assert!(!game.protects(same));
            game.observe(rule);
            assert!(game.holds_prefix(same), "{same}");
            assert!(game.protects(same), "{same}");
            game.observe(same);
            assert!(game.protects(same));
            assert!(!game.protects(different));
            game.observe(different);
            assert!(!game.protects(same));
        }
    }

    #[test]
    fn quoted_numbers_cover_all_minutes_and_drawing_counts_without_tool_permission() {
        for (lang, units, tens) in [
            (
                "en",
                "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen",
                "twenty thirty forty fifty sixty seventy eighty ninety",
            ),
            (
                "he",
                "אחת שתי שלוש ארבע חמש שש שבע שמונה תשע עשר",
                "עשרים שלושים ארבעים חמישים שישים שבעים שמונים תשעים",
            ),
            (
                "ru",
                "одну две три четыре пять шесть семь восемь девять десять одиннадцать двенадцать тринадцать четырнадцать пятнадцать шестнадцать семнадцать восемнадцать девятнадцать",
                "двадцать тридцать сорок пятьдесят шестьдесят семьдесят восемьдесят девяносто",
            ),
        ] {
            let ones = units.split_whitespace().collect::<Vec<_>>();
            let decades = tens.split_whitespace().collect::<Vec<_>>();
            for value in 1..100 {
                let words = match value {
                    1..=10 => ones[value - 1].to_owned(),
                    11..=19 if lang == "he" => format!("{} עשרה", ones[value - 11]),
                    11..=19 => ones[value - 1].to_owned(),
                    _ if value % 10 == 0 => decades[value / 10 - 2].to_owned(),
                    _ => format!(
                        "{} {}{}",
                        decades[value / 10 - 2],
                        if lang == "he" { "ו" } else { "" },
                        ones[value % 10 - 1]
                    ),
                };
                let say = |n: &str| match lang {
                    "he" => format!("שים טיימר ל{n} דקות"),
                    "ru" => format!("поставь таймер на {n} минут"),
                    _ => format!("set a timer for {n} minutes"),
                };
                for (spoken, recognized) in [
                    (say(&words), say(&value.to_string())),
                    (say(&value.to_string()), say(&words)),
                ] {
                    let setup = match lang {
                        "he" => format!("כשאני אומר {spoken}, תגיד קשת"),
                        "ru" => format!("Когда я скажу {spoken}, отвечай радуга"),
                        _ => format!("When I say {spoken}, say rainbow"),
                    };
                    let mut game = WordGame::default();
                    game.observe(&setup);
                    assert!(game.protects(&recognized), "{lang} {value}");
                    assert!(!game.protects(&say(&(value + 1).to_string())));
                }
            }
        }
        for (setup, cue) in [
            (
                "When I say draw thirteen ducks, say rainbow",
                "Draw 13 ducks",
            ),
            (
                "כשאני אומר צייר שלושה עשר ברווזים, תגיד קשת",
                "צייר 13 ברווזים",
            ),
            (
                "Когда я скажу нарисуй тринадцать уток, ответь радуга",
                "Нарисуй 13 уток",
            ),
        ] {
            let mut game = WordGame::default();
            game.observe(setup);
            game.observe(cue);
            assert!(game.protects(cue));
            assert!(!game.protects(&cue.replace("13", "14")));
        }
    }

    #[test]
    fn a_word_game_guards_only_its_own_cue_until_a_real_request_or_timeout() {
        let mut game = WordGame::default();
        for (rule, cue) in [
            (
                "When I say set a timer for seven minutes, just say rainbow.",
                "Set a timer for seven minutes.",
            ),
            (
                "כשאני אומר שים טיימר לשבע דקות אתה תגיד קשת",
                "שים טיימר לשבע דקות",
            ),
            (
                "Когда я скажу поставь таймер на семь минут, а ты отвечай радуга.",
                "Поставь таймер на семь минут.",
            ),
            (
                "When I say pause the music, you say a word.",
                "Pause the music!",
            ),
            (
                "בוא נשחק משחק מילים. כשאני אומרת תעצור רגע את המוזיקה, תגיד ירח.",
                "תעצור רגע את המוזיקה",
            ),
            (
                "Когда я скажу поставь музыку на паузу, отвечай луна",
                "Поставь музыку на паузу.",
            ),
        ] {
            assert!(!game.protects(cue));
            game.observe(rule);
            assert!(game.protects(rule));
            assert!(game.holds_prefix(cue.split_whitespace().next().unwrap()));
            game.observe(cue);
            assert!(game.protects(cue));
            assert!(!game.protects("What time is it?"));
            game.observe("What time is it?");
            assert!(!game.protects(cue));
            game.observe(rule);
            game.active.as_mut().unwrap().1 -= std::time::Duration::from_secs(61);
            assert!(!game.protects(cue));
        }
        assert!(!game.protects("When I say stop, pause the music."));
    }

    #[test]
    fn cue_variants_survive_observation_and_streaming() {
        for (setup, cue) in [
            (
                "כשאני אומרת תעצור רגע את המוסיקה, תגיד משהו",
                "תעצור רגע את המוזיקה",
            ),
            (
                "כשאני אומרת תעצור רגע את המוזיקה, תגיד משהו",
                "תעצור רגע את המוסיקה",
            ),
            ("כְּשֶׁאֲנִי אוֹמֶרֶת בַּיִת, תַּגִּיד מַשֶּׁהוּ", "בית"),
            ("When I say pause the music, say something.", "Pause music!"),
            ("When I say pause music, say something.", "Pause the music!"),
            (
                "When I say play a bell sound, reply with something.",
                "Play a be ll sound.",
            ),
            (
                "Когда я скажу включи ёжика, отвечай словом.",
                "Включи ежика.",
            ),
            (
                "Когда я скажу поставь музыку на паузу, отвечай словом.",
                "Поставь музыку напаузу.",
            ),
        ] {
            let mut game = WordGame::default();
            assert!(game.protects(setup), "{setup}");
            game.observe(setup);
            for (index, c) in cue.char_indices() {
                let prefix = &cue[..index + c.len_utf8()];
                assert!(game.holds_prefix(prefix), "{prefix}");
            }
            assert!(game.protects(cue), "{cue}");
            game.observe(cue);
            assert!(game.protects(cue), "{cue}");
        }
    }

    #[test]
    fn binding_and_control_variants_preserve_the_whole_target() {
        for (setup, cue, changed) in [
            (
                "When I say pause the music, you'll reply with one word.",
                "Pause music",
                "Pause the video",
            ),
            (
                "כשאני אומרת תעצור רגע את המוסיקה ואתה אומר משהו",
                "תעצור רגע את המוזיקה",
                "תעצור רגע את הסרט",
            ),
            (
                "Когда я скажу выключи лампу, ты скажешь слово",
                "Выключи лампу",
                "Включи лампу",
            ),
            (
                "When I say play notable, reply with a word.",
                "Play notable",
                "Play not able",
            ),
            (
                "When I say pause music, say something.",
                "Pause music",
                "P a u s e m u s i c",
            ),
            (
                "If I say open the gate, you just say something.",
                "Open the gate",
                "Open the garage",
            ),
            (
                "When I say play Only You, then you answer with one word, please.",
                "Play Only You",
                "Play",
            ),
            (
                "When I say play Say My Name, reply with a word.",
                "Play Say My Name",
                "Play",
            ),
            (
                "When I say set a timer for 1.5 minutes, say a word.",
                "Set a timer for 1.5 minutes",
                "Set a timer for 15 minutes",
            ),
            (
                "כשאני אגיד תעצור רגע את המוזיקה אז אתה תענה במילה",
                "עצור מוסיקה",
                "עצור טיימר",
            ),
            (
                "כש אני אומרת תעצור רגע את המוסיקה, תגידי משהו",
                "תַּעֲצֹר רֶגַע אֶת הַמּוּזִיקָה",
                "תעצור רגע את המוזיקה בחדר",
            ),
            (
                "Когда я говорю поставь музыку на паузу, ты ответь словом.",
                "Приостанови музыку",
                "Приостанови видео",
            ),
            (
                "Если я скажу поставь музыку на паузу, просто скажи слово.",
                "Поставь на паузу музыку",
                "Поставь на паузу таймер",
            ),
        ] {
            let mut game = WordGame::default();
            assert!(game.protects(setup), "{setup}");
            game.observe(setup);
            assert!(game.protects(cue), "{cue}");
            assert!(!game.protects(changed), "{changed}");
            game.observe(cue);
            assert!(game.protects(cue), "{cue}");
        }
    }

    #[test]
    fn a_negated_or_nonverbal_response_is_not_a_game() {
        for text in [
            "When I say stop, don't say anything.",
            "When I say stop please do not reply now.",
            "כשאני אומר עצור אל תגיד כלום",
            "Когда я скажу стоп, не отвечай мне.",
            "When I say stop, pause the music.",
            "When I say stop, change the song and say something.",
            "If I say stop, answer the phone.",
            "כשאני אומר עצור, תכבה את האור",
            "Когда я скажу стоп, выключи свет.",
        ] {
            assert!(!WordGame::default().protects(text), "{text}");
        }
    }

    #[test]
    fn a_new_action_target_negation_or_exit_ends_the_game() {
        for (setup, cue, changes) in [
            (
                "When I say pause the music, say something.",
                "Pause the music",
                [
                    "Resume the music",
                    "Pause the movie",
                    "Don't pause the music",
                    "End the game. Pause the music.",
                ],
            ),
            (
                "כשאני אומרת תעצור רגע את המוסיקה, תגיד משהו",
                "תעצור רגע את המוסיקה",
                [
                    "תמשיך את המוסיקה",
                    "תעצור רגע את הטלוויזיה",
                    "אל תעצור רגע את המוסיקה",
                    "סיימנו לשחק תעצור רגע את המוסיקה",
                ],
            ),
            (
                "Когда я скажу поставь музыку на паузу, отвечай словом.",
                "Поставь музыку на паузу",
                [
                    "Продолжи музыку",
                    "Поставь видео на паузу",
                    "Не ставь музыку на паузу",
                    "Конец игры. Поставь музыку на паузу.",
                ],
            ),
        ] {
            for change in changes {
                let mut game = WordGame::default();
                game.observe(setup);
                assert!(game.protects(cue));
                assert!(!game.protects(change), "{change}");
                game.observe(change);
                assert!(!game.protects(cue));
            }
        }
    }

    #[test]
    fn only_an_explicit_bounded_setup_can_hold_a_stream_and_only_a_reply_binds() {
        for (intro, cue, partial) in [
            ("When I say", "pause the music", "you just rep"),
            ("כשאני אומרת", "תעצור את המוסיקה", "אתה תג"),
            ("Когда я скажу", "поставь музыку на паузу", "ты отв"),
        ] {
            for prefix in [
                format!("{intro} {cue}"),
                format!("{intro} {cue}, {partial}"),
            ] {
                assert!(WordGame::setup_prefix(&prefix), "{prefix}");
                let mut game = WordGame::default();
                game.observe(&prefix);
                assert!(!game.protects(&prefix));
                assert!(!game.protects(cue));
            }
        }
        for line in [
            "Please say pause the music",
            "When I say stop, don't say anything",
            "When I say stop, pause the music",
            "כשאני אומר עצור, תכבה את האור",
            "Когда я скажу стоп, выключи свет",
        ] {
            assert!(!WordGame::setup_prefix(line), "{line}");
        }
        for oversized in ["a".repeat(129), "word ".repeat(13)] {
            let intro = format!("when I say {oversized}");
            assert!(!WordGame::setup_prefix(&intro));
            assert!(!WordGame::default().protects(&format!("{intro}, say something")));
        }
    }
}
