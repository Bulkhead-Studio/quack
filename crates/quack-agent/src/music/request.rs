// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Recover explicit title and performer constraints from the current utterance.
//! This cannot start playback or change an action, provider or account. A rejected
//! version does not become a positive search term on the next attempt.

use super::selection::{version, words};
use crate::music_cache::extract_play_intent;
use serde_json::Value;

/// One re-spelling after a catalog miss, with the full title and performer
/// still present. An artist-only fallback can launch an unrelated recording.
/// This state lives for one spoken turn and never stores the query.
#[derive(Default)]
pub enum RecordingRetry {
    #[default]
    Ready,
    Missing,
    RetryIssued,
    Asked,
}

impl RecordingRetry {
    pub fn observe(&mut self, result: &Value) {
        if result["code"] == "no_confident_match" && matches!(self, Self::Ready) {
            *self = Self::Missing;
        }
    }

    pub fn block(&mut self, args: &Value) -> Option<Value> {
        if matches!(self, Self::Ready) {
            return None;
        }
        if matches!(self, Self::Asked) {
            return Some(serde_json::json!({"ok":false,"deduplicated":true,"silent_ack":true}));
        }
        let query = args["query"].as_str().unwrap_or_default().trim();
        let complete = requested_pair(query).is_some()
            || super::selection::SEPARATORS.iter().any(|sep| {
                query
                    .split_once(sep)
                    .is_some_and(|(a, b)| !a.trim().is_empty() && !b.trim().is_empty())
            });
        if matches!(self, Self::Missing) && complete && args["discover"] != true {
            // Claim before dispatch. Parallel calls cannot share this retry.
            *self = Self::RetryIssued;
            return None;
        }
        *self = Self::Asked;
        Some(
            serde_json::json!({"ok":false,"code":"incomplete_recording_credits","retryable":false,
            "error":"Playback did not start. Ask which recording the speaker means. Do not guess or call another tool."}),
        )
    }
}

const CREDIT_LINKS: [&str; 7] = [
    " by ",
    " של ",
    " מאת ",
    " от ",
    " группы ",
    " в исполнении ",
    " בביצוע ",
];

fn trim_prefix<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    let lower = text.to_lowercase();
    prefixes
        .iter()
        .find_map(|p| lower.starts_with(p).then(|| text.get(p.len()..)).flatten())
        .unwrap_or(text)
        .trim()
}

pub(crate) fn requested_pair(raw: &str) -> Option<(&str, &str, &str)> {
    if raw.chars().count() > 160 || raw.contains([';', '?', '!']) {
        return None;
    }
    let split = raw.to_lowercase();
    let head = [
        " without ",
        " not ",
        " no ",
        " לא ",
        " בלי ",
        " ללא ",
        " без ",
        " не ",
    ]
    .iter()
    .filter_map(|negation| {
        let (main, rejected) = split.split_once(negation)?;
        let rejected = words(rejected);
        (rejected.iter().any(|w| version(w).is_some())
            && rejected.iter().all(|w| {
                version(w).is_some()
                    || matches!(
                        w.as_str(),
                        "a" | "the"
                            | "version"
                            | "recording"
                            | "audiotrack"
                            | "גרסת"
                            | "הגרסה"
                            | "של"
                            | "версия"
                            | "версии"
                            | "версию"
                    )
            }))
        .then_some(main.len())
    })
    .min()
    .map(|i| raw.get(..i))
    .unwrap_or(Some(raw))?
    .trim_end_matches(',')
    .trim();
    if head.contains(',') {
        return None;
    }
    let head = trim_prefix(
        head,
        &[
            "the original version of ",
            "the original ",
            "the song ",
            "the track ",
            "הגרסה המקורית של ",
            "השיר ",
            "שיר ",
            "оригинал ",
            "оригинальную версию ",
            "песню ",
            "трек ",
        ],
    );
    let lower = head.to_lowercase();
    let (i, connector) = CREDIT_LINKS
        .iter()
        .filter_map(|s| lower.rfind(s).map(|i| (i, *s)))
        .max_by_key(|item| item.0)?;
    let title = head.get(..i)?.trim();
    let artist = head.get(i + connector.len()..)?.trim();
    if title.is_empty()
        || artist.is_empty()
        || matches!(
            title.to_lowercase().as_str(),
            "a song"
                | "the song"
                | "song"
                | "songs"
                | "some songs"
                | "music"
                | "a track"
                | "some music"
                | "something"
                | "anything"
                | "שיר"
                | "שירים"
                | "משהו"
                | "מוזיקה"
                | "песню"
                | "песни"
                | "что-нибудь"
                | "музыку"
        )
    {
        return None;
    }
    Some((title, connector, artist))
}

fn is_connector(w: &str) -> bool {
    matches!(
        w,
        "by" | "של" | "מאת" | "בביצוע" | "от" | "группы" | "исполняет"
    )
}

pub fn ground_song_query(name: &str, args: &mut Value, heard: &str) {
    if !((name == "music" && args["action"] == "play")
        || (name == "music.play" && args["discover"] != true))
    {
        return;
    }
    let Some(query) = args["query"].as_str() else {
        return;
    };
    let Some(intent) = extract_play_intent(heard) else {
        return;
    };
    let Some((title, separator, artist)) = requested_pair(&intent.query) else {
        return;
    };
    let title_words = words(title);
    let artist_words = words(artist);
    if title_words.is_empty() || artist_words.is_empty() {
        return;
    }
    let mut model = words(query);
    if model.is_empty() {
        return;
    }
    let joined = [title_words.as_slice(), artist_words.as_slice()].concat();
    let reversed = [artist_words.as_slice(), title_words.as_slice()].concat();
    model.retain(|w| {
        joined.contains(w)
            || (!is_connector(w)
                && version(w).is_none()
                && !matches!(
                    w.as_str(),
                    "original"
                        | "originally"
                        | "version"
                        | "studio"
                        | "official"
                        | "audio"
                        | "recording"
                        | "without"
                        | "no"
                        | "not"
                        | "the"
                        | "оригинал"
                        | "оригинальная"
                        | "студийная"
                        | "версия"
                        | "без"
                        | "не"
                        | "מקורי"
                        | "מקורית"
                        | "המקורית"
                        | "גרסה"
                        | "הגרסה"
                        | "בלי"
                        | "ללא"
                ))
    });
    let same_credits = |proposed: &[String]| {
        [&joined, &reversed].iter().any(|credit| {
            // The full spoken credits form a boundary. A model-supplied
            // suffix can be an unwanted recording label or an extension
            // of the performer's name. Never drop a word inside a title.
            let tags = |rest: &[String]| rest.iter().all(|w| version(w).is_some());
            proposed.starts_with(credit)
                || proposed.strip_suffix(credit.as_slice()).is_some_and(tags)
        })
    };
    let shortened_artist = model
        .strip_prefix(title_words.as_slice())
        .is_some_and(|part| {
            !part.is_empty()
                && artist_words.starts_with(part)
                && !artist_words.iter().any(|w| {
                    matches!(
                        w.as_str(),
                        "and" | "then" | "instead" | "ואז" | "ותנגן" | "потом" | "затем"
                    )
                })
        });
    if !same_credits(&model) && !shortened_artist && model != title_words && model != artist_words {
        model.dedup();
        if !same_credits(&model) {
            return;
        }
    }
    args["query"] = Value::String(format!("{title}{separator}{artist}"));
}

/// Exact token multiset, including repetitions, with only optional credit syntax.
/// No extra versions, credits, translated substitutes or dropped names can pass.
pub(crate) fn matches_requested_song(expected: &str, actual: &str) -> bool {
    let mut expected = words(expected);
    let mut actual = words(actual);
    if actual.len() == expected.len() + 2
        && let Some(at) = actual.windows(2).position(|p| p == ["в", "исполнении"])
        && at > 0
        && at + 2 < actual.len()
    {
        actual.drain(at..at + 2);
    }
    actual.retain(|w| !is_connector(w) || expected.contains(w));
    expected.sort_unstable();
    actual.sort_unstable();
    !expected.is_empty() && expected == actual
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_miss_preserves_credit_boundaries_and_asks_only_once() {
        use serde_json::json;
        let miss = json!({"code":"no_confident_match"});
        for incomplete in [
            "North",
            "North Sea",
            "music by North Sea",
            "by North Sea",
            "Song by",
        ] {
            let mut state = RecordingRetry::default();
            let args = json!({"query":incomplete});
            assert!(state.block(&args).is_none());
            state.observe(&miss);
            assert_eq!(state.block(&args).unwrap()["retryable"], false);
            assert_eq!(state.block(&args).unwrap()["silent_ack"], true);
        }
        for corrected in [
            "Meadow by North Sea",
            "שביל של צפון",
            "Маяк группы Север",
            "North Sea — Meadow",
        ] {
            let mut state = RecordingRetry::default();
            let args = json!({"query":corrected});
            state.observe(&miss);
            state.observe(&miss); // a duplicate failure cannot spend the retry
            assert!(state.block(&args).is_none());
            assert_eq!(state.block(&args).unwrap()["retryable"], false);
            state.observe(&miss);
            assert_eq!(state.block(&args).unwrap()["silent_ack"], true);
        }
        let mut state = RecordingRetry::default();
        state.observe(&miss);
        assert!(
            state
                .block(&json!({"query":"Meadow by North Sea","discover":true}))
                .is_some()
        );
    }

    #[test]
    fn full_russian_credit_link_is_syntax_only_at_the_boundary() {
        assert!(matches_requested_song(
            "Tide Indigo",
            "Tide в исполнении Indigo"
        ));
        assert!(!matches_requested_song("Tide Indigo", "Tide в Indigo"));
        assert!(!matches_requested_song(
            "Tide Indigo",
            "Tide в исполнении Indigo remix"
        ));
        assert!(matches_requested_song(
            "Путь в горах Лес",
            "Путь в горах группы Лес"
        ));
    }

    #[test]
    fn the_title_cannot_license_an_extra_recording_tag_on_the_wire() {
        for (heard, model, expected) in [
            (
                "Play the original Live Current by Valley, without a live version.",
                "Live Current Valley live",
                "Live Current by Valley",
            ),
            (
                "תנגן את הגרסה המקורית של Live Current של Valley, בלי הופעה חיה.",
                "Valley Live Current בהופעה חיה",
                "Live Current של Valley",
            ),
            (
                "Включи оригинал Live Current группы Valley, без живого исполнения.",
                "Live Current Valley live",
                "Live Current группы Valley",
            ),
            (
                "Play the live version of Live Current by Valley.",
                "live version of Live Current by Valley",
                "live version of Live Current by Valley",
            ),
            (
                "Play Live Current by Valley Orchestra.",
                "Live Current Valley",
                "Live Current by Valley Orchestra",
            ),
            (
                "Play Live Current by Valley.",
                "Live Current Valley Orchestra",
                "Live Current by Valley",
            ),
        ] {
            let mut args = serde_json::json!({"action":"play","query":model});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args["query"], expected);
        }
    }

    #[test]
    fn correction_language_is_not_a_recording_title() {
        for (heard, model, expected) in [
            (
                "No, play the original Paper by Pine, without karaoke.",
                "Paper Pine original studio version",
                "Paper by Pine",
            ),
            (
                "Play Live Current by Valley not a live version.",
                "Live Current by Valley",
                "Live Current by Valley",
            ),
            (
                "Включи Ручей группы Новый День не караоке.",
                "Ручей группы Новый День",
                "Ручей группы Новый День",
            ),
            (
                "תנגן שביל של הר ירוק לא קריוקי.",
                "שביל של הר ירוק",
                "שביל של הר ירוק",
            ),
            (
                "Play Paper by Pine, not a cover.",
                "Pine Paper official audio",
                "Paper by Pine",
            ),
            (
                "Нет, включи оригинал Ручей группы Новый День, без караоке.",
                "Ручей Новый День оригинальная версия",
                "Ручей группы Новый День",
            ),
            (
                "לא, תנגן את הגרסה המקורית של שביל של הר ירוק, בלי קריוקי.",
                "שביל הר ירוק גרסה מקורית",
                "שביל של הר ירוק",
            ),
            (
                "Play Original Sin by Meadow.",
                "Original Sin Meadow",
                "Original Sin by Meadow",
            ),
            (
                "Play Paper by Pine, without karaoke, then play River.",
                "River",
                "River",
            ),
        ] {
            let mut args = serde_json::json!({"action":"play","query":model});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args["query"], expected, "{heard}");
        }
    }

    #[test]
    fn music_grader_rejects_an_extra_version_with_both_names_present() {
        for actual in [
            "Meadow by Silver Valley",
            "Silver Valley — Meadow",
            "Meadow של Silver Valley",
        ] {
            assert!(matches_requested_song("Meadow Silver Valley", actual));
        }
        for extra in [
            "cover",
            "karaoke",
            "караоке",
            "קריוקי",
            "acoustic",
            "orchestra",
            "Meadow",
        ] {
            assert!(!matches_requested_song(
                "Meadow Silver Valley",
                &format!("Meadow Silver Valley {extra}")
            ));
        }
    }
}
