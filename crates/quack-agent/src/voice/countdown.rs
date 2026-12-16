// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Parse one fully specified, anonymous countdown. No unit inference, corrections,
//! named timers or combinations. Complex speech stays with the model.
//! The parser has no authority to start or confirm anything.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Countdown {
    pub seconds: u64,
    pub language: &'static str,
}

fn quantity(token: &str) -> Option<u64> {
    Some(match token {
        "a" | "an" | "one" | "אחת" | "אחד" | "один" | "одну" => 1,
        "two" | "שתי" | "שני" | "два" | "две" => 2,
        "three" | "שלוש" | "три" => 3,
        "four" | "ארבע" | "четыре" => 4,
        "five" | "חמש" | "пять" => 5,
        "six" | "שש" | "шесть" => 6,
        "seven" | "שבע" | "семь" => 7,
        "eight" | "שמונה" | "восемь" => 8,
        "nine" | "תשע" | "девять" => 9,
        "ten" | "עשר" | "десять" => 10,
        "eleven" | "одиннадцать" => 11,
        "twelve" | "двенадцать" => 12,
        "fifteen" | "пятнадцать" => 15,
        "twenty" | "עשרים" | "двадцать" => 20,
        "thirty" | "שלושים" | "тридцать" => 30,
        "forty" | "ארבעים" | "сорок" => 40,
        "fifty" | "חמישים" | "пятьдесят" => 50,
        "sixty" | "שישים" | "шестьдесят" => 60,
        _ if token.bytes().all(|b| b.is_ascii_digit()) => token.parse().ok()?,
        _ => return None,
    })
}

pub(crate) fn explicit_countdown(request: &str) -> Option<Countdown> {
    if request.len() > 256 {
        return None;
    }
    let lower = request.trim().trim_end_matches(['.', '!']).to_lowercase();
    let plain = lower.strip_prefix("please ").unwrap_or(&lower);
    let plain = plain.strip_suffix(" please").unwrap_or(plain);
    let tokens: Vec<_> = plain.split_whitespace().collect();
    let (language, count, unit) = match tokens.as_slice() {
        ["set" | "start", "a" | "the", "timer", "for", n, unit]
        | ["set" | "start", "timer", "for", n, unit]
        | ["set" | "start", "a" | "an", n, unit, "timer"] => ("en", *n, *unit),
        ["set" | "start", "a" | "an", pair, "timer"] => {
            let (n, unit) = pair.split_once('-')?;
            ("en", n, unit)
        }
        ["תפעיל" | "הפעל" | "שים" | "תתחיל", "טיימר", n, unit]
        | ["תפעיל" | "הפעל" | "שים" | "תתחיל", "לי", "טיימר", n, unit] => {
            let n = n
                .strip_prefix("ל-")
                .or_else(|| n.strip_prefix('ל'))
                .unwrap_or(n);
            ("he", n, *unit)
        }
        ["поставь" | "установи" | "запусти", "таймер", "на", n, unit] => {
            ("ru", *n, *unit)
        }
        _ => return None,
    };
    let multiplier = match (language, unit) {
        ("en", "second" | "seconds")
        | ("he", "שניות")
        | ("ru", "секунд" | "секунды" | "секунду") => 1,
        ("en", "minute" | "minutes")
        | ("he", "דקה" | "דקות")
        | ("ru", "минут" | "минуты" | "минуту") => 60,
        ("en", "hour" | "hours") | ("he", "שעה" | "שעות") | ("ru", "час" | "часа" | "часов") => {
            3600
        }
        _ => return None,
    };
    let seconds = quantity(count)?.checked_mul(multiplier)?;
    (1..=86400)
        .contains(&seconds)
        .then_some(Countdown { seconds, language })
}

#[test]
fn exact_countdowns_respect_units_ranges_and_compound_turns() {
    for (text, seconds) in [
        ("Set a timer for 1 second", 1),
        ("Start a 20-minute timer.", 1200),
        ("Please set a timer for 24 hours!", 86400),
        ("תפעיל טיימר ל-12 דקות", 720),
        ("הפעל לי טיימר לשתי שעות", 7200),
        ("Запусти таймер на десять минут.", 600),
        ("Поставь таймер на две секунды", 2),
    ] {
        assert_eq!(explicit_countdown(text).map(|t| t.seconds), Some(seconds));
    }
    for text in [
        "Set a timer for -10 seconds",
        "Set a timer for 1.5 hours",
        "Start a timer for 0 hours",
        "Set a timer for 25 hours",
        "Set a timer for 18446744073709551615 minutes",
        "Set a timer for 3 hours 20 minutes",
        "Set a timer for 5 minutes and play a song",
        "Start a timer for three minutes, no, four",
        "Set a timer for 20 minutes for pasta",
        "שים טיימר לשש",
        "תפעיל טיימר ל-0 דקות",
        "Поставь таймер на пять минут и спой",
    ] {
        assert!(explicit_countdown(text).is_none(), "{text}");
    }
}
