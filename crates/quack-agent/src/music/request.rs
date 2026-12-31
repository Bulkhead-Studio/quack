// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Recover explicit title and performer constraints from the current utterance.
//! This cannot start playback or change an action, provider or account. A rejected
//! version does not become a positive search term on the next attempt.

use super::selection::{version, words};
use crate::music_cache::extract_play_intent;
use serde_json::Value;

#[derive(Default)]
enum RetryPhase {
    #[default]
    Ready,
    AudioRequested,
    Missing,
    RetryIssued,
    Asked,
}

/// One complete re-spelling and one exact candidate pick per spoken turn.
/// Only the latest offered ids are retained, never the spoken query.
#[derive(Default)]
pub struct RecordingRetry {
    phase: RetryPhase,
    offered: Vec<String>,
    picked: bool,
}

impl RecordingRetry {
    pub fn observe(&mut self, result: &Value) {
        if result["code"] != "no_confident_match" {
            return;
        }
        if !matches!(self.phase, RetryPhase::Asked) && !self.picked {
            self.offered = result["candidates"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row["id"].as_str())
                .filter(|id| !id.is_empty())
                .take(super::MAX_OFFERED_CANDIDATES)
                .map(str::to_owned)
                .collect();
        }
        if matches!(self.phase, RetryPhase::Ready | RetryPhase::AudioRequested) {
            self.phase = RetryPhase::Missing;
        }
    }

    /// A rejected audio request cannot authorize a video as a substitute.
    /// A fresh spoken turn starts with a new choice of medium.
    pub fn block_video(&mut self) -> Option<Value> {
        match self.phase {
            RetryPhase::Ready => None,
            RetryPhase::Asked | RetryPhase::AudioRequested => {
                Some(serde_json::json!({"ok":false,"deduplicated":true,"silent_ack":true}))
            }
            RetryPhase::Missing | RetryPhase::RetryIssued => {
                self.phase = RetryPhase::Asked;
                Some(
                    serde_json::json!({"ok":false,"code":"recording_choice_required","retryable":false,
                    "error":"No recording started. Ask if the speaker wants a video instead. Wait for their answer."}),
                )
            }
        }
    }

    pub fn block(&mut self, args: &Value) -> Option<Value> {
        if matches!(self.phase, RetryPhase::Ready | RetryPhase::AudioRequested) {
            self.phase = RetryPhase::AudioRequested;
            return None;
        }
        if matches!(self.phase, RetryPhase::Asked) {
            return Some(serde_json::json!({"ok":false,"deduplicated":true,"silent_ack":true}));
        }
        if args["provider"]
            .as_str()
            .and_then(super::MusicProviderKind::from_alias)
            == Some(super::MusicProviderKind::YouTube)
        {
            return self.block_video();
        }
        let query = args["query"].as_str().unwrap_or_default().trim();
        if args["discover"] != true && !self.picked && self.offered.iter().any(|id| id == query) {
            self.offered.clear();
            self.picked = true;
            self.phase = RetryPhase::RetryIssued;
            return None;
        }
        let complete = requested_pair(query).is_some()
            || super::selection::SEPARATORS.iter().any(|sep| {
                query.split_once(sep).is_some_and(|(a, b)| {
                    let a = a.trim();
                    let b = b.trim();
                    !a.is_empty()
                        && !b.is_empty()
                        && !is_generic_or_non_music_title(a)
                        && !is_generic_or_non_music_title(b)
                })
            });
        if matches!(self.phase, RetryPhase::Missing) && complete && args["discover"] != true {
            // Claim before dispatch. Parallel calls cannot share this retry.
            self.phase = RetryPhase::RetryIssued;
            return None;
        }
        self.phase = RetryPhase::Asked;
        Some(
            serde_json::json!({"ok":false,"code":"incomplete_recording_credits","retryable":false,
            "error":"Playback did not start. Ask which recording the speaker means. Do not guess or call another tool."}),
        )
    }
}

const CREDIT_LINKS: [(&str, &str); 12] = [
    (" by ", " by "),
    (" performed by ", " by "),
    (" של ", " של "),
    (" מאת ", " מאת "),
    (" בביצוע ", " בביצוע "),
    (" בביצוע של ", " בביצוע "),
    (" от ", " от "),
    (" группы ", " группы "),
    (" от группы ", " группы "),
    (" у группы ", " группы "),
    (" в исполнении ", " в исполнении "),
    (" исполняет ", " исполняет "),
];

fn trim_prefix<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        return text.trim();
    }
    prefixes
        .iter()
        .find_map(|p| lower.starts_with(p).then(|| text.get(p.len()..)).flatten())
        .unwrap_or(text)
        .trim()
}

fn strip_polite_prefix(text: &str) -> &str {
    trim_prefix(
        text.trim_start(),
        &[
            "please, ",
            "please ",
            "בבקשה, ",
            "בבקשה ",
            "пожалуйста, ",
            "пожалуйста ",
        ],
    )
}

fn is_version_word(w: &str) -> bool {
    version(w).is_some()
        || matches!(
            w,
            "remixes"
                | "instrumentals"
                | "кавера"
                | "каверов"
                | "ремикса"
                | "ремиксов"
                | "акустики"
                | "акустической"
                | "лайва"
                | "концерта"
                | "концертной"
                | "минусовки"
                | "инструментала"
                | "קאברים"
                | "רמיקסים"
        )
}

pub(super) fn generic_music(title: &str) -> bool {
    matches!(
        title.trim().to_lowercase().as_str(),
        "a song"
            | "song"
            | "songs"
            | "some songs"
            | "a few songs"
            | "top songs"
            | "best songs"
            | "music"
            | "some music"
            | "any music"
            | "track"
            | "tracks"
            | "a track"
            | "some tracks"
            | "hits"
            | "שיר"
            | "שירים"
            | "מוזיקה"
            | "מוסיקה"
            | "קצת מוזיקה"
            | "קצת מוסיקה"
            | "песня"
            | "песню"
            | "песни"
            | "трек"
            | "треки"
            | "музыка"
            | "музыку"
            | "хиты"
    )
}

pub(super) fn is_generic_or_non_music_title(title: &str) -> bool {
    generic_music(title) || matches!(
        title.trim().to_lowercase().as_str(),
        "the song"
            | "the music"
            | "the track"
            | "playlist"
            | "a playlist"
            | "the playlist"
            | "album"
            | "an album"
            | "the album"
            | "something"
            | "anything"
            | "game"
            | "a game"
            | "the game"
            | "games"
            | "word game"
            | "a word game"
            | "story"
            | "a story"
            | "the story"
            | "podcast"
            | "a podcast"
            | "the podcast"
            | "audiobook"
            | "an audiobook"
            | "the audiobook"
            | "video"
            | "a video"
            | "the video"
            | "videos"
            | "movie"
            | "a movie"
            | "the movie"
            | "sound"
            | "a sound"
            | "the sound"
            | "sounds"
            | "joke"
            | "a joke"
            | "השיר"
            | "השירים"
            | "משהו"
            | "המוזיקה"
            | "המוסיקה"
            | "פלייליסט"
            | "אלבום"
            | "משחק"
            | "משחק מילים"
            | "סיפור"
            | "פודקאסט"
            | "סרטון"
            | "סרט"
            | "קול"
            | "צליל"
            | "צלילים"
            | "בדיחה"
            | "что-нибудь"
            | "что нибудь"
            | "альбом"
            | "плейлист"
            | "игра"
            | "игру"
            | "в слова"
            | "историю"
            | "сказку"
            | "подкаст"
            | "аудиокнигу"
            | "видео"
            | "фильм"
            | "звук"
            | "звуки"
            | "шутку"
    )
}

pub(super) fn is_non_artist_by_target(artist: &str) -> bool {
    matches!(
        artist.trim().to_lowercase().as_str(),
        "myself"
            | "yourself"
            | "himself"
            | "herself"
            | "itself"
            | "ourselves"
            | "themselves"
            | "hand"
            | "heart"
            | "mistake"
            | "accident"
            | "chance"
            | "now"
            | "then"
            | "today"
            | "tonight"
            | "tomorrow"
            | "here"
            | "there"
            | "someone"
            | "anyone"
            | "an artist"
    )
}

pub(super) fn is_literal_by_phrase(title: &str, artist: &str) -> bool {
    let title_words = words(title);
    let artist_words = words(artist);
    let (Some(last_title), Some(first_artist)) = (title_words.last(), artist_words.first()) else {
        return false;
    };
    matches!(
        first_artist.as_str(),
        "me" | "you"
            | "us"
            | "him"
            | "her"
            | "them"
            | "my"
            | "your"
            | "our"
            | "his"
            | "their"
            | "its"
            | "day"
            | "night"
    ) || (matches!(
        last_title.as_str(),
        "down"
            | "up"
            | "over"
            | "out"
            | "here"
            | "there"
            | "stand"
            | "standing"
            | "sit"
            | "sitting"
            | "wait"
            | "waiting"
            | "walk"
            | "walking"
            | "passing"
            | "blinded"
            | "saved"
    ) && first_artist == "the")
        || (last_title == first_artist && version(last_title).is_none())
}

const ORIGINAL_RECORDING_WRAPPERS: &[&str] = &[
    "the original version of ",
    "original version of ",
    "the original recording of ",
    "original recording of ",
    "the studio version of ",
    "studio version of ",
    "the studio recording of ",
    "studio recording of ",
    "the original ",
    "הגרסה המקורית של ",
    "גרסה מקורית של ",
    "הגרסה המקורית ",
    "גרסה מקורית ",
    "ההקלטה המקורית של ",
    "הקלטה מקורית של ",
    "גרסת האולפן של ",
    "גרסת אולפן של ",
    "оригинальную версию песни ",
    "оригинальную версию трека ",
    "оригинальную версию ",
    "студийную версию песни ",
    "студийную версию трека ",
    "студийную версию ",
    "оригинал песни ",
    "оригинал трека ",
    "оригинал ",
];

pub(super) fn requests_original_recording(raw: &str) -> bool {
    let trimmed = raw.trim();
    trim_prefix(trimmed, ORIGINAL_RECORDING_WRAPPERS) != trimmed
}

pub(super) fn strip_song_wrappers(raw: &str) -> &str {
    let head = trim_prefix(raw.trim(), ORIGINAL_RECORDING_WRAPPERS);
    let stripped = trim_prefix(
        head,
        &[
            "the song ",
            "the track ",
            "את השיר ",
            "השיר ",
            "שיר ",
            "песню ",
            "песня ",
            "трек ",
            "композицию ",
        ],
    );
    let starts_with_link = {
        let lower = stripped.to_lowercase();
        [
            "by ",
            "performed by ",
            "של ",
            "מאת ",
            "בביצוע ",
            "от ",
            "группы ",
            "у группы ",
            "в исполнении ",
            "исполняет ",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
    };
    if stripped.is_empty() || starts_with_link {
        head
    } else {
        stripped
    }
}

/// Strip a trailing English `" song"` / `" track"` wrapper ONLY when at least 2
/// non-article core words remain in the title (`"Baby Shark song"` -> `"Baby Shark"`,
/// `"The Happy Birthday song"` -> `"The Happy Birthday"`), so literal titles like
/// `"Love Song"`, `"The Happy Song"`, `"The Duck Song"`, or `"Theme Song"` are never
/// truncated. Caller runs the untouched literal query first.
fn strip_trailing_english_song_suffix(title: &str) -> Option<&str> {
    let trimmed = title.trim();
    let head = [" song", " track"].iter().find_map(|suffix| {
        let cut = trimmed.len().checked_sub(suffix.len())?;
        (trimmed.is_char_boundary(cut) && trimmed[cut..].eq_ignore_ascii_case(suffix))
            .then(|| trimmed[..cut].trim())
    })?;
    let core_words = words(head)
        .into_iter()
        .filter(|w| !matches!(w.as_str(), "the" | "a" | "an"))
        .count();
    (core_words >= 2).then_some(head)
}

/// Strip leading song/recording wrappers and, when safe (`>= 2` core words remain),
/// trailing `" song"` / `" track"` on either a title-only query or the title side
/// of a credit pair (`"Baby Shark song by Pinkfong"` -> `"Baby Shark by Pinkfong"`).
pub(super) fn strip_song_wrappers_with_trailing(raw: &str) -> std::borrow::Cow<'_, str> {
    let base = strip_song_wrappers(raw);
    if let Some((title_part, raw_conn, canonical, artist_part)) = split_credit_parts(base)
        && !(canonical == " by " && is_literal_by_phrase(title_part, artist_part))
    {
        if let Some(stripped_title) = strip_trailing_english_song_suffix(title_part) {
            return std::borrow::Cow::Owned(format!("{stripped_title}{raw_conn}{artist_part}"));
        }
        return std::borrow::Cow::Borrowed(base);
    }
    if let Some(stripped_title) = strip_trailing_english_song_suffix(base) {
        return std::borrow::Cow::Borrowed(stripped_title);
    }
    std::borrow::Cow::Borrowed(base)
}

pub(super) fn split_credit_parts(raw: &str) -> Option<(&str, &str, &str, &str)> {
    if raw.chars().count() > 160 || raw.contains([';', '?', '!']) {
        return None;
    }
    let head = raw.trim();
    let lower = head.to_lowercase();
    if lower.len() != head.len() {
        return None;
    }
    let (i, raw_connector, connector) = CREDIT_LINKS
        .iter()
        .filter_map(|&(raw_link, canonical)| {
            lower.rfind(raw_link).map(|i| (i, raw_link, canonical))
        })
        .max_by_key(|(i, raw_link, _)| (i + raw_link.len(), raw_link.len()))?;
    let title = head.get(..i)?.trim();
    let artist = head.get(i + raw_connector.len()..)?.trim();
    if title.is_empty() || artist.is_empty() {
        return None;
    }
    Some((title, raw_connector, connector, artist))
}

const NEGATION_PREFIXES: &[&str] = &[
    "without ", "not ", "no ", "לא ", "בלי ", "ללא ", "без ", "не ",
];

const INLINE_NEGATIONS: &[&str] = &[
    " without ", " not ", " no ", " לא ", " בלי ", " ללא ", " без ", " не ",
];

fn is_rejected_version_clause(clause: &str) -> bool {
    let rejected = words(clause);
    rejected.iter().any(|w| is_version_word(w))
        && rejected.iter().all(|w| {
            is_version_word(w)
                || matches!(
                    w.as_str(),
                    "a" | "the"
                        | "or"
                        | "and"
                        | "version"
                        | "recording"
                        | "track"
                        | "audiotrack"
                        | "גרסת"
                        | "גרסה"
                        | "הגרסה"
                        | "הקלטה"
                        | "הקלטת"
                        | "של"
                        | "או"
                        | "версия"
                        | "версии"
                        | "версию"
                        | "запись"
                        | "записи"
                        | "или"
                        | "и"
                )
        })
}

fn is_prefixed_rejected_version_clause(segment: &str) -> bool {
    let trimmed = segment.trim();
    let lower = trimmed.to_lowercase();
    let body = ["и ", "или ", "and ", "or ", "או ", "ו"]
        .iter()
        .find_map(|conj| lower.strip_prefix(conj))
        .unwrap_or(lower.as_str());
    NEGATION_PREFIXES.iter().any(|prefix| {
        body.strip_prefix(prefix)
            .is_some_and(is_rejected_version_clause)
    })
}

/// Split a negated tail on clause delimiters (`,`, ` – `, ` — `, ` - `) and conjunction-linked
/// repeated negations (e.g. ` и без `, ` and without `, ` או בלי `) so repeated negations strip
/// cleanly while non-negated trailing clauses (e.g. `– live version`, `, live version`) survive.
fn split_negated_tail_segments(rest: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let slice = &rest[i..];
        let slice_lower = slice.to_lowercase();
        if bytes[i] == b',' {
            out.push(rest[start..i].trim());
            i += 1;
            start = i;
            continue;
        }
        if bytes[i] == b'(' || bytes[i] == b'[' {
            let before = rest[start..i].trim();
            if !before.is_empty() {
                out.push(before);
                start = i;
            }
            i += 1;
            continue;
        }
        if let Some(sep_len) = [" – ", " — ", " - ", "–", "—"]
            .iter()
            .find_map(|sep| slice.starts_with(sep).then_some(sep.len()))
        {
            out.push(rest[start..i].trim());
            i += sep_len;
            start = i;
            continue;
        }
        if let Some(conj_len) = [
            " и без ",
            " и не ",
            " или без ",
            " and without ",
            " and no ",
            " and not ",
            " or without ",
            " או בלי ",
            " או ללא ",
            " ובלי ",
        ]
        .iter()
        .find_map(|pat| {
            slice_lower
                .starts_with(pat)
                .then_some(pat.len())
        }) {
            // Keep the leading conjunction+negation at the start of the next segment so
            // `is_prefixed_rejected_version_clause` recognizes it as a negated clause.
            let _ = conj_len;
            out.push(rest[start..i].trim());
            start = i + 1;
            i += 1;
            continue;
        }
        let ch_len = slice.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    out.push(rest[start..].trim());
    out
}

fn is_rejected_version_clauses(clause: &str) -> bool {
    let segs = split_negated_tail_segments(clause);
    let Some((first, rest)) = segs.split_first() else {
        return false;
    };
    is_rejected_version_clause(first) && rest.iter().all(|s| is_prefixed_rejected_version_clause(s))
}

fn strip_explicit_version_prefix(raw: &str) -> &str {
    let mut cur = raw.trim();
    for _ in 0..3 {
        let lower = cur.to_lowercase();
        let mut stripped = None;
        for prefix in [
            "the original version of the song ",
            "the original version of ",
            "original version of the song ",
            "original version of ",
            "the original recording of ",
            "original recording of ",
            "the studio version of ",
            "studio version of ",
            "studio recording of ",
            "הגרסה המקורית של השיר ",
            "הגרסה המקורית של ",
            "הגרסה המקורית ",
            "גרסה מקורית של השיר ",
            "גרסה מקורית של ",
            "גרסה מקורית ",
            "ההקלטה המקורית של ",
            "הקלטה מקורית של ",
            "גרסת האולפן של ",
            "גרסת אולפן של ",
            "оригинальную версию песни ",
            "оригинальную версию трека ",
            "оригинальную версию ",
            "оригинальная версия песни ",
            "оригинальная версия трека ",
            "оригинальная версия ",
            "студийную версию песни ",
            "студийную версию трека ",
            "студийную версию ",
            "оригинал песни ",
            "оригинал трека ",
            "оригинал ",
        ] {
            if lower.starts_with(prefix)
                && lower.len() == cur.len()
                && let Some(rest) = cur.get(prefix.len()..).map(str::trim_start)
                && !rest.is_empty()
            {
                let rest_lower = rest.to_lowercase();
                let starts_with_connector = ["by ", "של ", "от ", "группы ", "- ", "— ", "– "]
                    .iter()
                    .any(|c| rest_lower.starts_with(c));
                if !starts_with_connector {
                    stripped = Some(rest);
                    break;
                }
            }
        }
        match stripped {
            Some(rest) => cur = rest,
            None => break,
        }
    }
    cur
}

fn strip_negated_version_clauses(raw: &str) -> (String, bool) {
    let trimmed = raw.trim().trim_end_matches(['.', '!', ',']);
    let lower = trimmed.to_lowercase();
    if lower.len() != trimmed.len() {
        return (trimmed.to_string(), false);
    }

    // Handle trailing parenthetical clauses: strip negated ones like "(without karaoke)",
    // and peel off non-negated ones like "(live version)" so an inline negation before them
    // never swallows the user's positive version request.
    let mut working = trimmed;
    let mut preserved_paren: Option<&str> = None;
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let Some(inner) = working.strip_suffix(close)
            && let Some(open_idx) = inner.rfind(open)
        {
            let content = inner[open_idx + 1..].trim();
            let content_lower = content.to_lowercase();
            if let Some(after_neg) = NEGATION_PREFIXES
                .iter()
                .find_map(|p| content_lower.strip_prefix(p))
                && is_rejected_version_clauses(after_neg)
            {
                let head = working[..open_idx]
                    .trim_end()
                    .trim_end_matches([',', '-', '—', '–'])
                    .trim();
                return (head.to_string(), true);
            }
            if !content.is_empty() {
                preserved_paren = Some(working[open_idx..].trim());
                working = working[..open_idx].trim_end();
                break;
            }
        }
    }

    let work_lower = working.to_lowercase();
    if work_lower.len() != working.len() {
        return (trimmed.to_string(), false);
    }

    // Handle inline negated version clauses, stripping repeated comma/dash/conjunction-chained
    // negations (e.g. "без караоке и без ремикса") while preserving any non-negated positive
    // version clause that follows a delimiter (e.g. "without karaoke – live version").
    let match_pos = INLINE_NEGATIONS
        .iter()
        .filter_map(|negation| {
            let (main, rest) = work_lower.split_once(negation)?;
            let first_seg = split_negated_tail_segments(rest).into_iter().next().unwrap_or("");
            is_rejected_version_clause(first_seg).then_some((main.len(), negation.len()))
        })
        .min_by_key(|(idx, _)| *idx);

    if let Some((i, neg_len)) = match_pos
        && let Some(head) = working.get(..i)
        && let Some(rest_orig) = working.get(i + neg_len..)
    {
        let cleaned_head = head
            .trim_end()
            .trim_end_matches([',', '-', '—', '–', '(', '['])
            .trim();
        let mut kept_tail: Vec<&str> = split_negated_tail_segments(rest_orig)
            .into_iter()
            .skip(1)
            .filter(|seg| !seg.is_empty() && !is_prefixed_rejected_version_clause(seg))
            .collect();
        if let Some(paren) = preserved_paren {
            kept_tail.push(paren);
        }
        if kept_tail.is_empty() {
            return (cleaned_head.to_string(), true);
        }
        return (format!("{cleaned_head} {}", kept_tail.join(" ")), true);
    }

    (trimmed.to_string(), false)
}

fn strip_trailing_original_descriptor(raw: &str, allow_bare_original: bool) -> (&str, bool) {
    let trimmed = raw.trim().trim_end_matches(['.', '!', ',']).trim();
    let lower = trimmed.to_lowercase();
    if lower.len() != trimmed.len() {
        return (trimmed, false);
    }
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let Some(inner) = trimmed.strip_suffix(close)
            && let Some(open_idx) = inner.rfind(open)
        {
            let content = inner[open_idx + 1..].trim().to_lowercase();
            if matches!(
                content.as_str(),
                "original"
                    | "original version"
                    | "the original"
                    | "the original version"
                    | "original recording"
                    | "studio"
                    | "studio version"
                    | "studio recording"
                    | "official audio"
                    | "official version"
                    | "מקורי"
                    | "מקורית"
                    | "המקורית"
                    | "הגרסה המקורית"
                    | "גרסה מקורית"
                    | "גרסת אולפן"
                    | "הקלטה מקורית"
                    | "оригинал"
                    | "оригинальная версия"
                    | "студийная версия"
            ) {
                let head = trimmed[..open_idx]
                    .trim_end()
                    .trim_end_matches([',', '-', '—', '–'])
                    .trim();
                return (head, true);
            }
        }
    }
    for suffix in [
        " original studio version",
        " the original version",
        " original version",
        " the original recording",
        " original recording",
        " the studio version",
        " studio version",
        " studio recording",
        " official audio",
        " official version",
        " official track",
        " הגרסה המקורית",
        " גרסה מקורית",
        " גרסת האולפן",
        " גרסת אולפן",
        " ההקלטה המקורית",
        " הקלטה מקורית",
        " оригинальная версия",
        " оригинальную версию",
        " студийная версия",
        " студийную версию",
        " студийная запись",
        " официальная версия",
        ", original",
        ", the original",
        ", מקורי",
        ", מקורית",
        ", המקורית",
        ", оригинал",
    ] {
        if lower.ends_with(suffix)
            && let Some(head) = trimmed.get(..trimmed.len() - suffix.len())
        {
            let cleaned = head.trim_end().trim_end_matches([',', '-', '—', '–']).trim();
            return (cleaned, true);
        }
    }
    if allow_bare_original {
        for suffix in [
            " the original",
            " original",
            " המקורית",
            " מקורית",
            " מקורי",
            " оригинал",
        ] {
            if lower.ends_with(suffix)
                && let Some(head) = trimmed.get(..trimmed.len() - suffix.len())
            {
                let cleaned = head.trim_end().trim_end_matches([',', '-', '—', '–']).trim();
                return (cleaned, true);
            }
        }
    }
    (trimmed, false)
}

/// Clean model-emitted music queries that carry explicit original/studio wrappers or
/// negated version clauses (e.g. Hebrew/Russian cross-script corrections where the spoken
/// transcript transliterated the English title/artist so transcript-matching skipped).
/// Never strips positive requested versions (live/acoustic/remix/karaoke/cover) or
/// bare leading "original" words that can be part of a real song title ("Original Sin").
fn canonicalize_qualified_model_query(raw: &str) -> Option<String> {
    let original = raw.trim();
    if original.is_empty() || original.chars().count() > 160 || original.contains([';', '?', '!']) {
        return None;
    }
    let mut cur = original.to_string();
    let mut changed = false;
    let mut had_negation = false;

    // Strip a leading correction/play interjection only when followed by an explicit version wrapper.
    let lower = cur.to_lowercase();
    if lower.len() == cur.len() {
        for prefix in [
            "no, play ",
            "no, ",
            "play ",
            "לא, תנגן את ",
            "לא, תנגן ",
            "לא, ",
            "תנגן את ",
            "תנגן ",
            "נגן את ",
            "нет, включи ",
            "нет, ",
            "включи ",
        ] {
            if lower.starts_with(prefix)
                && let Some(rest) = cur.get(prefix.len()..).map(str::trim_start)
                && strip_explicit_version_prefix(rest) != rest
            {
                cur = rest.to_string();
                changed = true;
                break;
            }
        }
    }

    for _ in 0..4 {
        let mut step = false;
        let (after_neg, neg_changed) = strip_negated_version_clauses(&cur);
        if neg_changed {
            cur = after_neg;
            had_negation = true;
            step = true;
        }
        let (after_desc, desc_changed) = strip_trailing_original_descriptor(&cur, had_negation);
        if desc_changed {
            cur = after_desc.to_string();
            step = true;
        }
        let after_wrap = strip_explicit_version_prefix(&cur);
        if after_wrap != cur {
            cur = after_wrap.to_string();
            step = true;
        }
        if step {
            changed = true;
        } else {
            break;
        }
    }

    let cleaned = cur.trim().trim_end_matches(',').trim();
    if !changed
        || cleaned.is_empty()
        || cleaned == original
        || cleaned.chars().count() < 2
        || is_generic_or_non_music_title(cleaned)
        || words(cleaned).is_empty()
    {
        return None;
    }
    Some(cleaned.to_string())
}

fn split_credit_link(raw: &str) -> Option<(&str, &str, &str, &str)> {
    if raw.chars().count() > 160 || raw.contains([';', '?', '!']) {
        return None;
    }
    let split = raw.to_lowercase();
    if split.len() != raw.len() {
        return None;
    }
    let head = INLINE_NEGATIONS
        .iter()
        .filter_map(|negation| {
            let (main, rejected) = split.split_once(negation)?;
            is_rejected_version_clauses(rejected).then_some(main.len())
        })
        .min()
        .map(|i| raw.get(..i))
        .unwrap_or(Some(raw))?
        .trim_end_matches(',')
        .trim();
    if head.contains(',') {
        return None;
    }
    let head = strip_song_wrappers(head);
    split_credit_parts(head)
}

pub(super) fn is_literal_by_query(raw: &str) -> bool {
    split_credit_link(raw).is_some_and(|(title, raw_connector, _, artist)| {
        raw_connector == " by " && is_literal_by_phrase(title, artist)
    })
}

pub(crate) fn requested_pair(raw: &str) -> Option<(&str, &str, &str)> {
    let (title, raw_connector, connector, artist) = split_credit_link(raw)?;
    if is_generic_or_non_music_title(title)
        || (connector == " by " && is_non_artist_by_target(artist))
        || (raw_connector == " by " && is_literal_by_phrase(title, artist))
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

fn strip_boundary_phrase(tokens: &mut Vec<String>, joined: &[String], phrase: [&str; 2]) {
    if joined.windows(2).any(|p| p == phrase) {
        return;
    }
    while let Some(at) = tokens.windows(2).position(|p| p == phrase)
        && at > 0
        && at + 2 < tokens.len()
    {
        tokens.drain(at..at + 2);
    }
}

pub fn ground_song_query(name: &str, args: &mut Value, heard: &str) {
    let discovery = match (name, args["action"].as_str()) {
        ("music", Some("play")) => false,
        ("music", Some("discover")) => true,
        ("music.play", _) => args["discover"] == true,
        _ => return,
    };
    let missing = match args.get("query") {
        None => true,
        Some(Value::String(q)) => q.trim().is_empty(),
        _ => return,
    };
    let Some(intent) =
        extract_play_intent(heard).or_else(|| extract_play_intent(strip_polite_prefix(heard)))
    else {
        if !missing
            && !discovery
            && let Some(cleaned) = args["query"]
                .as_str()
                .and_then(canonicalize_qualified_model_query)
        {
            args["query"] = Value::String(cleaned);
        }
        return;
    };
    let Value::Object(fields) = args else {
        return;
    };
    if let Some(provider) = intent.provider_hint {
        fields.entry("provider").or_insert(Value::String(provider));
    }
    let target = &intent.query;
    let pair = requested_pair(target);
    // Discovery may choose any candidate, so a named recording or performer
    // must enter ordinary verified playback even if the proposed action was discover.
    if missing || discovery {
        if target.chars().count() > 160 {
            return;
        }
        let terms = words(target);
        let (route, discover, query) = if generic_music(target) {
            ("discover", true, None)
        } else if let Some((title, link, artist)) = pair {
            ("recording", false, Some(format!("{title}{link}{artist}")))
        } else if super::selection::linked_artist_request(&terms) {
            ("artist", false, Some(intent.query))
        } else if super::selection::style_request(&terms) {
            ("style", discovery, Some(intent.query))
        } else {
            return;
        };
        if let Some(query) = query {
            fields.insert("query".into(), Value::String(query));
        } else {
            fields.remove("query");
        }
        if name == "music" {
            fields.insert("action".into(), Value::from(if discover { "discover" } else { "play" }));
        } else if discover {
            fields.insert("discover".into(), Value::Bool(true));
        } else {
            fields.remove("discover");
        }
        log::info!(event = "music_voice_target_recovered", route, missing, discovery;
            "Grounded music playback in the final spoken request");
        return;
    }
    let Some(query) = args["query"].as_str() else {
        return;
    };
    let Some((title, separator, artist)) = pair else {
        if let Some(cleaned) = canonicalize_qualified_model_query(query) {
            args["query"] = Value::String(cleaned);
        }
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
    strip_boundary_phrase(&mut model, &joined, ["в", "исполнении"]);
    strip_boundary_phrase(&mut model, &joined, ["у", "группы"]);
    strip_boundary_phrase(&mut model, &joined, ["performed", "by"]);
    model.retain(|w| {
        joined.contains(w)
            || (!is_connector(w)
                && !is_version_word(w)
                && !matches!(
                    w.as_str(),
                    "original"
                        | "originally"
                        | "version"
                        | "studio"
                        | "official"
                        | "audio"
                        | "recording"
                        | "track"
                        | "album"
                        | "song"
                        | "of"
                        | "without"
                        | "no"
                        | "not"
                        | "the"
                        | "песня"
                        | "песню"
                        | "трек"
                        | "оригинал"
                        | "оригинальная"
                        | "оригинальную"
                        | "студийная"
                        | "студийную"
                        | "официальная"
                        | "версия"
                        | "версию"
                        | "запись"
                        | "без"
                        | "не"
                        | "שיר"
                        | "השיר"
                        | "מקורי"
                        | "מקורית"
                        | "המקורית"
                        | "גרסה"
                        | "גרסת"
                        | "הגרסה"
                        | "הקלטה"
                        | "אולפן"
                        | "בלי"
                        | "ללא"
                ))
    });
    let tags = |rest: &[String]| rest.iter().all(|w| is_version_word(w));
    let split_with_tags = |proposed: &[String], first: &[String], second: &[String]| {
        (0..=proposed.len()).any(|start| {
            tags(&proposed[..start])
                && proposed[start..]
                    .strip_prefix(first)
                    .is_some_and(|after_first| {
                        (0..=after_first.len()).any(|mid| {
                            tags(&after_first[..mid])
                                && after_first[mid..].strip_prefix(second).is_some_and(tags)
                        })
                    })
        })
    };
    let same_credits = |proposed: &[String]| {
        [&joined, &reversed].iter().any(|credit| {
            // The full spoken credits form a boundary. A model-supplied
            // suffix can be an unwanted recording label or an extension
            // of the performer's name. Never drop a word inside a title.
            proposed.starts_with(credit)
                || proposed.strip_suffix(credit.as_slice()).is_some_and(tags)
        }) || split_with_tags(proposed, &title_words, &artist_words)
            || split_with_tags(proposed, &artist_words, &title_words)
    };
    let safe_artist = !artist_words.iter().any(|w| {
        matches!(
            w.as_str(),
            "and" | "then" | "instead" | "ואז" | "ותנגן" | "потом" | "затем"
        )
    });
    let shortened_artist = safe_artist
        && model
            .strip_prefix(title_words.as_slice())
            .or_else(|| model.strip_suffix(title_words.as_slice()))
            .is_some_and(|part| !part.is_empty() && artist_words.starts_with(part));
    if !same_credits(&model) && !shortened_artist && model != title_words && model != artist_words {
        model.dedup();
        if !same_credits(&model) {
            if let Some(cleaned) = canonicalize_qualified_model_query(query) {
                args["query"] = Value::String(cleaned);
            }
            return;
        }
    }
    let grounded = format!("{title}{separator}{artist}");
    args["query"] = Value::String(
        canonicalize_qualified_model_query(&grounded).unwrap_or(grounded),
    );
}

/// Exact token multiset, including repetitions, with only optional credit syntax.
/// No extra versions, credits, translated substitutes or dropped names can pass.
pub(crate) fn matches_requested_song(expected: &str, actual: &str) -> bool {
    let mut expected = words(expected);
    let mut actual = words(actual);
    if actual.len() == expected.len() + 2
        && let Some(at) = actual
            .windows(2)
            .position(|p| p == ["в", "исполнении"] || p == ["у", "группы"])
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
    fn music_voice_recovers_omitted_queries_only_from_clear_requests() {
        use crate::voice_facade::resolve_voice_facade_call;
        use serde_json::json;

        for heard in [
            "Play some music.",
            "Please play music",
            "תנגן לי מוזיקה",
            "Включи музыку",
        ] {
            let mut args = json!({"action":"play","provider":"spotify"});
            ground_song_query("music", &mut args, heard);
            let (tool, applied) = resolve_voice_facade_call("music", args).unwrap();
            assert_eq!(tool, "music.play");
            assert_eq!(applied, json!({"discover":true,"provider":"spotify"}), "{heard}");
        }
        for (heard, target) in [
            ("Play Meadow by Silver Valley", "Meadow by Silver Valley"),
            ("תנגן לי את השיר שביל של צפון", "שביל של צפון"),
            ("Включи спокойную музыку", "спокойную музыку"),
            ("Play songs by Silver Valley", "songs by Silver Valley"),
            ("Play hip hop", "hip hop"),
            ("Play sleep music", "sleep music"),
            ("Включи музыку для сна", "музыку для сна"),
            ("תנגן מוזיקה לשינה", "מוזיקה לשינה"),
        ] {
            let mut args = json!({"action":"play","query":" "});
            ground_song_query("music", &mut args, heard);
            let (_, applied) = resolve_voice_facade_call("music", args).unwrap();
            assert_eq!(applied, json!({"query":target}), "{heard}");
        }
        for heard in [
            "", "Play", "I like music", "Play a game", "Play a sound", "Don't play music",
            "תנגן צליל", "Включи видео", "Play music trivia", "Play a music video",
        ] {
            let mut args = json!({"action":"play"});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args, json!({"action":"play"}), "{heard}");
        }
        let mut args = json!({"action":"play","query":42});
        ground_song_query("music", &mut args, "Play music");
        assert_eq!(args["query"], 42);
        let mut args = json!({});
        ground_song_query("music.play", &mut args, "Play music");
        assert_eq!(args, json!({"discover":true}));
    }

    #[test]
    fn music_voice_discovery_preserves_the_spoken_target_and_provider() {
        use crate::voice_facade::resolve_voice_facade_call;
        use serde_json::json;

        for (heard, expected) in [
            ("Play reggae on Spotify", json!({"discover":true,"query":"reggae","provider":"spotify"})),
            ("Play music on Spotify", json!({"discover":true,"provider":"spotify"})),
            ("Play songs by Silver Valley", json!({"query":"songs by Silver Valley"})),
            ("Play Meadow by Silver Valley on Spotify", json!({"query":"Meadow by Silver Valley","provider":"spotify"})),
        ] {
            for (name, mut args) in [
                ("music", json!({"action":"discover"})),
                ("music.play", json!({"discover":true})),
            ] {
                ground_song_query(name, &mut args, heard);
                let (tool, applied) = resolve_voice_facade_call(name, args).unwrap();
                assert_eq!(tool, "music.play");
                assert_eq!(applied, expected, "{name}: {heard}");
            }
        }
        let mut args = json!({"action":"discover","query":"Meadow"});
        ground_song_query("music", &mut args, "Play Meadow by Silver Valley on Spotify");
        assert_eq!(args, json!({"action":"play","query":"Meadow by Silver Valley","provider":"spotify"}));
        for action in ["discover", "play"] {
            let mut args = json!({"action":action,"query":"reggae"});
            ground_song_query("music", &mut args, "Play reggae on Spotify");
            assert_eq!(args, json!({"action":action,"query":"reggae","provider":"spotify"}));
        }
    }

    #[test]
    fn retry_admits_one_offered_id_with_or_without_a_complete_respell() {
        use serde_json::json;

        let first = json!({"code":"no_confident_match","candidates":[{"id":"Ab-_Cd12345"}]});
        let second = json!({"code":"no_confident_match","candidates":[{"id":"ma:2"}]});
        for respell in [false, true] {
            let mut retry = RecordingRetry::default();
            assert!(retry.block(&json!({"query":"Sky by North Sea"})).is_none());
            retry.observe(&first);
            let id = if respell {
                assert!(retry.block(&json!({"query":"Skye by North Sea"})).is_none());
                retry.observe(&second);
                "ma:2"
            } else {
                "Ab-_Cd12345"
            };
            let pick = json!({"query":format!(" {id} ")});
            assert!(retry.block(&pick).is_none());
            retry.observe(&second);
            assert_eq!(retry.block(&pick).unwrap()["retryable"], false);
            assert_eq!(
                retry.block(&json!({"query":"ma:2"})).unwrap()["silent_ack"],
                true
            );
        }
    }

    #[test]
    fn retry_rejects_unlisted_stale_wrong_case_and_discovery_picks() {
        use serde_json::json;

        let miss = json!({"code":"no_confident_match","candidates":[
            {"id":""},{"id":42},{"id":"One"},{"id":"two"},{"id":"three"},
            {"id":"four"},{"id":"five"},{"id":"six"}
        ]});
        for args in [
            json!({"query":"unlisted"}),
            json!({"query":"one"}),
            json!({"query":"six"}),
            json!({"query":"One","discover":true}),
        ] {
            let mut retry = RecordingRetry::default();
            retry.observe(&miss);
            assert_eq!(retry.block(&args).unwrap()["retryable"], false);
            retry.observe(&miss);
            assert_eq!(
                retry.block(&json!({"query":"One"})).unwrap()["silent_ack"],
                true
            );
        }
        for newer in [
            json!({"code":"no_confident_match"}),
            json!({"code":"no_confident_match","candidates":[{"id":"ma:1"}]}),
        ] {
            let mut retry = RecordingRetry::default();
            retry.observe(&miss);
            assert!(retry.block(&json!({"query":"Sky by North Sea"})).is_none());
            retry.observe(&newer);
            assert_eq!(
                retry.block(&json!({"query":"One"})).unwrap()["retryable"],
                false
            );
        }
    }

    #[test]
    fn retry_blocks_video_after_a_miss_or_failed_pick() {
        use serde_json::json;

        for pick in [false, true] {
            let mut retry = RecordingRetry::default();
            assert!(retry.block_video().is_none());
            retry.observe(&json!({"code":"no_confident_match","candidates":[{"id":"ma:1"}]}));
            if pick {
                assert!(retry.block(&json!({"query":"ma:1"})).is_none());
                retry.observe(&json!({"code":"provider_unavailable"}));
            }
            assert_eq!(
                retry.block_video().unwrap()["code"],
                "recording_choice_required"
            );
            assert_eq!(retry.block_video().unwrap()["silent_ack"], true);
        }
        // Video-only provider retries via music.play(provider="youtube") are also blocked after a
        // miss, while audio YouTube Music retries stay allowed.
        for video_provider in ["youtube", "yt", "יוטיוב", "ютуб"] {
            let mut retry = RecordingRetry::default();
            retry.observe(&json!({"code":"no_confident_match"}));
            assert_eq!(
                retry
                    .block(&json!({"query":"Sky by North Sea","provider":video_provider}))
                    .unwrap()["code"],
                "recording_choice_required",
                "provider={video_provider}"
            );
        }
        let mut ytm_retry = RecordingRetry::default();
        ytm_retry.observe(&json!({"code":"no_confident_match"}));
        assert!(ytm_retry
            .block(&json!({"query":"Sky by North Sea","provider":"youtube_music"}))
            .is_none());
    }

    #[test]
    fn grounding_preserves_provider_ids_across_spoken_languages() {
        for heard in [
            "Play Meadow by Silver Valley",
            "Play Blue River by Mountains",
            "תנגן את השיר שביל של צפון",
            "Включи Маяк группы Север",
        ] {
            for id in ["Ab-_Cd12345", "spotify:track:AbC123", "itunes:42", "ma:1"] {
                for name in ["music", "music.play"] {
                    let mut args = serde_json::json!({"action":"play","query":id});
                    ground_song_query(name, &mut args, heard);
                    assert_eq!(args["query"], id);
                }
            }
        }
        // Hyphenated 11-char titles and colon titles must still recover a dropped spoken artist.
        for (heard, model_query, expected) in [
            (
                "Play Self-Esteem by North Sea",
                "Self-Esteem",
                "Self-Esteem by North Sea",
            ),
            (
                "Play Re:Stacks by Bon Iver",
                "Re:Stacks",
                "Re:Stacks by Bon Iver",
            ),
        ] {
            let mut args = serde_json::json!({"action":"play","query":model_query});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args["query"], expected, "{heard}");
        }
    }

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
        assert_eq!(
            requested_pair("Река у группы Берег"),
            Some(("Река", " группы ", "Берег"))
        );
        assert!(matches_requested_song("Река Берег", "Река у группы Берег"));
        assert!(!matches_requested_song("Река Берег", "Река у Берег"));
        assert_eq!(
            requested_pair("Дом у моря группы Север"),
            Some(("Дом у моря", " группы ", "Север"))
        );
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

    #[test]
    fn localized_credit_ordering_compound_links_and_interleaved_tags_ground_safely() {
        for (heard, model, expected) in [
            (
                "Включи оригинал Live Current в исполнении Valley, без живого исполнения.",
                "Live Current в исполнении Valley live",
                "Live Current в исполнении Valley",
            ),
            (
                "Play the original Live Current by Valley, without a live version.",
                "Live Current (Live) by Valley",
                "Live Current by Valley",
            ),
            (
                "Play the original Live Current by Valley, without a live version.",
                "live version of Live Current by Valley",
                "Live Current by Valley",
            ),
            (
                "Play Live Current by Valley Orchestra.",
                "Valley — Live Current",
                "Live Current by Valley Orchestra",
            ),
            (
                "Включи песню Маяк группы Тихая Вода.",
                "Тихая — Маяк",
                "Маяк группы Тихая Вода",
            ),
            (
                "Включи оригинал песни Ручей от группы Новый День, без кавера и ремикса.",
                "Ручей группы Новый День студийная запись",
                "Ручей группы Новый День",
            ),
            (
                "תנגן את הגרסה המקורית של השיר שביל בביצוע של הר ירוק, בלי קאברים או רמיקסים.",
                "שביל בביצוע הר ירוק גרסת אולפן",
                "שביל בביצוע הר ירוק",
            ),
            (
                "Please play the original version of the song Paper performed by Pine, without karaoke or cover.",
                "Pine — Paper official track",
                "Paper by Pine",
            ),
            // Cross-script model resolution must never be clobbered back to phonetic text.
            (
                "Включи Йеллоу группы Колдплей.",
                "Yellow by Coldplay",
                "Yellow by Coldplay",
            ),
            (
                "תנגן את ילו של קולדפליי.",
                "Yellow by Coldplay",
                "Yellow by Coldplay",
            ),
            // Cross-script correction with Hebrew/Russian/English original + negated version qualifiers
            // must strip qualifiers without clobbering the model's Latin spelling back to phonetic text.
            (
                "לא, תנגן את הגרסה המקורית של יילו של קולדפליי, בלי קריוקי.",
                "הגרסה המקורית של Yellow של Coldplay בלי קריוקי",
                "Yellow של Coldplay",
            ),
            (
                "לא תנגן את הגרסה המקורית של יילו של קולדפליי בלי קריוקי",
                "Yellow של Coldplay, הגרסה המקורית, בלי קריוקי",
                "Yellow של Coldplay",
            ),
            (
                "לא, תנגן את הגרסה המקורית של יילו של קולדפליי, בלי הופעה חיה.",
                "הגרסה המקורית של השיר Yellow של Coldplay (בלי הופעה חיה)",
                "Yellow של Coldplay",
            ),
            (
                "Нет, включи оригинал Йеллоу группы Колдплей, без караоке.",
                "оригинал Yellow группы Coldplay без караоке",
                "Yellow группы Coldplay",
            ),
            (
                "לא, תנגן את הגרסה המקורית של יילו של קולדפליי, בלי קריוקי.",
                "Yellow Coldplay original version without karaoke",
                "Yellow Coldplay",
            ),
            (
                "לא, תנגן את הגרסה המקורית של יילו של קולדפליי, בלי קריוקי.",
                "Yellow by Coldplay original without karaoke",
                "Yellow by Coldplay",
            ),
            (
                "לא, תנגן את הגרסה המקורית של יילו של קולדפליי, בלי קריוקי.",
                "לא, תנגן את הגרסה המקורית של Yellow של Coldplay בלי קריוקי",
                "Yellow של Coldplay",
            ),
            // Positive version requests and literal "Original" song titles must stay intact.
            (
                "תנגן את גרסת הלייב של יילו של קולדפליי.",
                "Yellow by Coldplay live version",
                "Yellow by Coldplay live version",
            ),
            (
                "תנגן את אוריג'ינל סין של אינקסס.",
                "Original Sin by INXS",
                "Original Sin by INXS",
            ),
            // Literal "The Original" / "The Song" titles must never be truncated.
            (
                "תנגן את דה אוריג'ינל של סוויטצ'פוט.",
                "The Original by Switchfoot",
                "The Original by Switchfoot",
            ),
            (
                "תנגן את דה סונג רימיינס דה סיים של לד זפלין.",
                "The Song Remains the Same by Led Zeppelin",
                "The Song Remains the Same by Led Zeppelin",
            ),
            // Positive version after negation must stay intact; repeated negations and single-word
            // titles with explicit negations must strip cleanly.
            (
                "תנגן את יילו של קולדפליי בלי קריוקי, גרסת לייב.",
                "Yellow by Coldplay without karaoke, live version",
                "Yellow by Coldplay live version",
            ),
            (
                "Включи Йеллоу без караоке.",
                "Yellow без караоке",
                "Yellow",
            ),
            (
                "Включи Йеллоу группы Колдплей без караоке, без ремикса.",
                "Yellow by Coldplay без караоке, без ремикса",
                "Yellow by Coldplay",
            ),
            (
                "Включи Йеллоу группы Колдплей без караоке и без ремикса.",
                "Yellow by Coldplay без караоке и без ремикса",
                "Yellow by Coldplay",
            ),
            (
                "תנגן את יילו של קולדפליי בלי קריוקי (גרסת לייב).",
                "Yellow by Coldplay without karaoke (live version)",
                "Yellow by Coldplay (live version)",
            ),
            (
                "תנגן את יילו של קולדפליי בלי קריוקי - גרסת לייב.",
                "Yellow by Coldplay without karaoke – live version",
                "Yellow by Coldplay live version",
            ),
            (
                "תנגן את יילו של קולדפליי בלי קריוקי - גרסת לייב.",
                "Yellow by Coldplay without karaoke—live version",
                "Yellow by Coldplay live version",
            ),
            (
                "Play Yellow by Coldplay without karaoke (live version).",
                "Yellow by Coldplay without karaoke (live version)",
                "Yellow by Coldplay (live version)",
            ),
            (
                "Play Yellow by Coldplay without karaoke – live version.",
                "Yellow by Coldplay without karaoke – live version",
                "Yellow by Coldplay live version",
            ),
            (
                "תנגן את יילו בגרסה המקורית.",
                "Yellow (original version)",
                "Yellow",
            ),
            (
                "תנגן את יילו בגרסת האולפן.",
                "Yellow studio version",
                "Yellow",
            ),
            // Unrelated extra words inside a title cannot be discarded as version tags.
            (
                "Play Live Current by Valley.",
                "Live Current Remix Band by Valley",
                "Live Current Remix Band by Valley",
            ),
        ] {
            let mut args = serde_json::json!({"action":"play","query":model});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args["query"], expected, "{heard} | {model}");
        }
    }

    #[test]
    fn generic_non_music_titles_and_reflexive_by_targets_are_rejected() {
        for rejected in [
            "a game by myself",
            "a podcast by Maple Grove",
            "a story by Hans Andersen",
            "tracks by Maple Grove",
            "hits by Maple Grove",
            "an album by Maple Grove",
            "sounds by Nature",
            "something by someone",
            "outside by myself",
            "Paper by hand",
            "Paper by mistake",
            "מוסיקה של Maple Grove",
            "треки группы Maple Grove",
            "хиты группы Maple Grove",
        ] {
            assert!(requested_pair(rejected).is_none(), "{rejected}");
        }
        assert_eq!(
            requested_pair("Wicked Game by Chris Isaak"),
            Some(("Wicked Game", " by ", "Chris Isaak"))
        );
        assert_eq!(
            requested_pair("Stand by Me performed by Ben E King"),
            Some(("Stand by Me", " by ", "Ben E King"))
        );
        assert_eq!(
            requested_pair("Маяк исполняет Тихая Вода"),
            Some(("Маяк", " исполняет ", "Тихая Вода"))
        );
        let mut retry = RecordingRetry::default();
        retry.observe(&serde_json::json!({"code":"no_confident_match"}));
        assert_eq!(
            retry
                .block(&serde_json::json!({"query":"music — North Sea"}))
                .unwrap()["retryable"],
            false
        );
    }

    #[test]
    fn literal_by_phrases_are_excluded_from_requested_pair_without_guessing_ambiguous_titles() {
        for literal in [
            "Stand by Me",
            "Stand by Me Ben E. King",
            "Stand by Me, without karaoke",
            "Down by the River",
            "Down by the Cove",
            "Down by the River Neil Young",
            "Step by Step",
            "Step by Step New Kids",
            "Side by Side",
        ] {
            assert!(requested_pair(literal).is_none(), "{literal}");
            assert!(is_literal_by_query(literal), "{literal}");
        }
        for (query, expected) in [
            (
                "Stand by Me by Ben E. King",
                ("Stand by Me", " by ", "Ben E. King"),
            ),
            (
                "Stand by Me performed by Ben E King",
                ("Stand by Me", " by ", "Ben E King"),
            ),
            (
                "Down by the River by Neil Young",
                ("Down by the River", " by ", "Neil Young"),
            ),
            (
                "Step by Step by New Kids",
                ("Step by Step", " by ", "New Kids"),
            ),
            (
                "Yesterday by The Beatles",
                ("Yesterday", " by ", "The Beatles"),
            ),
            ("Live by Live", ("Live", " by ", "Live")),
            (
                "Harbor by Silver Valley",
                ("Harbor", " by ", "Silver Valley"),
            ),
            ("לילה של כוכבים", ("לילה", " של ", "כוכבים")),
            (
                "לילה של כוכבים של נטע רקיע",
                ("לילה של כוכבים", " של ", "נטע רקיע"),
            ),
            ("Письмо от мамы", ("Письмо", " от ", "мамы")),
            (
                "Письмо от мамы от Тася Заря",
                ("Письмо от мамы", " от ", "Тася Заря"),
            ),
        ] {
            assert_eq!(requested_pair(query), Some(expected), "{query}");
            assert!(!is_literal_by_query(query), "{query}");
        }
    }
}
