// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Free, keyless synced & static plain lyrics lookup for Apple Music / Spotify / YouTube / AirPlay via LRCLIB.
//!
//! Normalizes noisy YouTube titles and channel names (`clean_youtube_track_metadata`), queries
//! `GET https://lrclib.net/api/get` (passing `artist_name`, `track_name`, optional `album_name`
//! and `duration`), and falls back to `GET https://lrclib.net/api/search` with normalized
//! punctuation/edition matching and first-3-line lyric fingerprint clustering.
//! Falls back cleanly to static `plainLyrics` (never fake-timed scrolling) or `None` when
//! instrumental, missing, or offline so the Now Playing UI never surfaces an error.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_LRCLIB_BASE_URL: &str = "https://lrclib.net";
pub const DEFAULT_LYRICS_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum duration delta (seconds) accepted for verified high-overlap synced LRC matches.
pub const MAX_SYNCED_DURATION_DELTA_SECS: i64 = 25;

/// Metadata query for LRCLIB lyrics lookup.
#[derive(Debug, Clone, Default)]
pub struct LyricsQuery<'a> {
    pub artist: &'a str,
    pub title: &'a str,
    pub album: Option<&'a str>,
    pub duration_secs: Option<u64>,
}

/// One timestamped lyric line parsed from an LRC file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    pub at_ms: u64,
    pub text: String,
}

/// Four-line Apple Music–style display window around the active playback position.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricWindow {
    pub prev_line: Option<String>,
    pub current_line: Option<String>,
    pub next_line: Option<String>,
    pub next_line_2: Option<String>,
}

/// Resolved lyrics payload (`synced == true` for timestamped LRC, `false` for static plain fallback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedLyrics {
    pub synced: bool,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    pub lines: Vec<LyricLine>,
    #[serde(default)]
    pub plain_text: Option<String>,
}

/// Parse standard LRC text supporting `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss]`, and multi-tag lines.
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    for raw_line in lrc.lines() {
        let mut rest = raw_line.trim();
        let mut stamps = Vec::new();
        while rest.starts_with('[')
            && let Some(end) = rest.find(']')
        {
            let tag = &rest[1..end];
            if let Some(ms) = parse_lrc_timestamp(tag) {
                stamps.push(ms);
            }
            rest = &rest[end + 1..];
        }
        let text = sanitize_text(rest.trim(), 200);
        if stamps.is_empty() || text.is_empty() {
            continue;
        }
        for at_ms in stamps {
            out.push(LyricLine {
                at_ms,
                text: text.clone(),
            });
        }
    }
    out.sort_by_key(|l| l.at_ms);
    out
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
    let (min_s, sec_part) = tag.trim().split_once(':')?;
    let mins: u64 = min_s.parse().ok()?;
    let (secs, ms) = match sec_part.split_once('.') {
        Some((s, frac)) => {
            let secs: u64 = s.parse().ok()?;
            let digits: String = frac.chars().take(3).collect();
            let ms = match digits.len() {
                1 => digits.parse::<u64>().ok()? * 100,
                2 => digits.parse::<u64>().ok()? * 10,
                3 => digits.parse::<u64>().ok()?,
                _ => return None,
            };
            (secs, ms)
        }
        None => (sec_part.parse::<u64>().ok()?, 0),
    };
    Some(mins.saturating_mul(60_000) + secs.saturating_mul(1_000) + ms)
}

/// Compute `(prev_line, current_line, next_line, next_line_2)` for a playback position in ms.
///
/// Unsynced lyrics (`lines.is_empty()` or every line carrying `at_ms == 0`) always return an
/// empty window: static plain lyrics are rendered only in the manual scroll pane and never
/// auto-scrolled with synthetic timestamps.
pub fn active_lyric_window(lines: &[LyricLine], position_ms: u64) -> LyricWindow {
    if lines.is_empty() || lines.iter().all(|l| l.at_ms == 0) {
        return LyricWindow::default();
    }
    let idx = lines.partition_point(|l| l.at_ms <= position_ms);
    if idx == 0 {
        return LyricWindow {
            prev_line: None,
            current_line: None,
            next_line: lines.first().map(|l| l.text.clone()),
            next_line_2: lines.get(1).map(|l| l.text.clone()),
        };
    }
    let cur = idx - 1;
    LyricWindow {
        prev_line: cur.checked_sub(1).and_then(|i| lines.get(i)).map(|l| l.text.clone()),
        current_line: lines.get(cur).map(|l| l.text.clone()),
        next_line: lines.get(cur + 1).map(|l| l.text.clone()),
        next_line_2: lines.get(cur + 2).map(|l| l.text.clone()),
    }
}

fn is_hebrew_nikud(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
    )
}

fn is_combining_mark(ch: char) -> bool {
    is_hebrew_nikud(ch)
        || matches!(
            ch as u32,
            0x0300..=0x036F
                | 0x0610..=0x061A
                | 0x064B..=0x065F
                | 0x1AB0..=0x1AFF
                | 0x1DC0..=0x1DFF
                | 0x20D0..=0x20FF
                | 0xFE20..=0xFE2F
        )
}

fn is_non_splitting_punct(ch: char) -> bool {
    matches!(
        ch,
        '\'' | '"' | '׳' | '״' | '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}'
    )
}

fn strip_hebrew_nikud(raw: &str) -> String {
    raw.chars().filter(|&ch| !is_hebrew_nikud(ch)).collect()
}

fn strip_combining_marks(raw: &str) -> String {
    raw.chars().filter(|&ch| !is_combining_mark(ch)).collect()
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn contains_word(lower: &str, word: &str) -> bool {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == word)
}

fn strip_suffix_ci<'a>(s: &'a str, suffix_lower: &str) -> Option<&'a str> {
    if suffix_lower.is_ascii() {
        let slen = suffix_lower.len();
        if s.len() >= slen {
            let cut = s.len() - slen;
            if s.is_char_boundary(cut) && s[cut..].eq_ignore_ascii_case(suffix_lower) {
                return Some(&s[..cut]);
            }
        }
        return None;
    }
    let suf_chars: Vec<char> = suffix_lower.chars().collect();
    let mut rev_indices = s.char_indices().rev();
    let mut cut_byte = s.len();
    for expected in suf_chars.into_iter().rev() {
        let (idx, ch) = rev_indices.next()?;
        let mut lc = ch.to_lowercase();
        let first = lc.next()?;
        if first != expected || lc.next().is_some() {
            return None;
        }
        cut_byte = idx;
    }
    Some(&s[..cut_byte])
}

fn is_bracket_noise_tag(inner: &str) -> bool {
    let lower = collapse_whitespace(&strip_combining_marks(inner).to_lowercase());
    if lower.is_empty() {
        return true;
    }
    if matches!(
        lower.as_str(),
        "mv" | "m/v"
            | "pv"
            | "hd"
            | "4k"
            | "hq"
            | "uhd"
            | "audio"
            | "video"
            | "music video"
            | "lyric video"
            | "lyrics"
            | "lyric"
            | "visualizer"
            | "visualiser"
            | "live"
            | "official"
            | "full song"
            | "with lyrics"
            | "explicit"
            | "clean"
            | "mono"
            | "stereo"
            | "remaster"
            | "remastered"
            | "клип"
            | "аудио"
            | "лайв"
            | "קליפ"
            | "מילים"
            | "רשמי"
            | "לייב"
    ) {
        return true;
    }
    if [
        "official ",
        " official",
        "official audio",
        "official video",
        "official music video",
        "official lyric",
        "official visualizer",
        "official mv",
        "music video",
        "lyric video",
        "lyrics video",
        "with lyrics",
        "full song",
        "full audio",
        "full video",
        "visualizer",
        "visualiser",
        "remaster",
        "deluxe",
        "edition",
        "radio edit",
        "single version",
        "album version",
        "bonus track",
        "explicit",
        "feat.",
        "feat ",
        "ft.",
        "ft ",
        "featuring ",
        "live version",
        "live performance",
        "live session",
        "קליפ רשמי",
        "אודיו רשמי",
        "וידאו קליפ",
        "עם מילים",
        "בהופעה חיה",
        "официальный клип",
        "официальное видео",
        "официальное аудио",
        "лирик видео",
        "текст песни",
        "с текстом",
        "премьера клипа",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    if lower.starts_with("live ")
        || lower.starts_with("audio ")
        || lower.ends_with(" audio")
        || lower.starts_with("video ")
        || lower.ends_with(" video")
        || lower.starts_with("mv ")
        || lower.ends_with(" mv")
    {
        return true;
    }
    if contains_word(&lower, "hd")
        || contains_word(&lower, "4k")
        || contains_word(&lower, "hq")
        || contains_word(&lower, "1080p")
        || contains_word(&lower, "720p")
        || contains_word(&lower, "lyrics")
        || contains_word(&lower, "clean")
        || contains_word(&lower, "mono")
        || contains_word(&lower, "stereo")
    {
        return true;
    }

    // Strip safe non-variant metadata parentheticals (soundtrack/movie origin,
    // OST, theme song, kids/Hebrew/Russian promo labels, bare release year)
    // while never stripping recording-version words.
    if contains_recording_variant_word(&lower) {
        return false;
    }
    if [
        "שירי ילדים",
        "שיר ילדים",
        "לפעוטות",
        "לילדים",
        "השיר המלא",
        "שיר מלא",
        "מילים לשיר",
        "ילדות ישראלית",
        "songs for kids",
        "kids songs",
        "kid songs",
        "nursery rhymes",
        "nursery rhyme",
        "sing along",
        "sing-along",
        "baby songs",
        "children's songs",
        "childrens songs",
        "for kids",
        "for babies",
        "for toddlers",
        "детские песни",
        "песни для детей",
        "песня для детей",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    lower.starts_with("from \"")
        || lower.starts_with("from '")
        || lower.starts_with("from \u{201c}")
        || lower.starts_with("from the ")
        || lower.starts_with("מתוך ")
        || lower.starts_with("из ")
        || matches!(
            lower.as_str(),
            "original soundtrack"
                | "original motion picture soundtrack"
                | "official soundtrack"
                | "soundtrack"
                | "ost"
                | "theme song"
                | "original score"
                | "פסקול"
                | "שיר נושא"
                | "саундтрек"
        )
        || lower.contains("original soundtrack")
        || lower.contains("official soundtrack")
        || lower.contains("motion picture soundtrack")
        || lower.contains("theme song")
        || (lower.len() == 4
            && lower.bytes().all(|b| b.is_ascii_digit())
            && (lower.starts_with("19") || lower.starts_with("20")))
}

fn contains_recording_variant_word(lower: &str) -> bool {
    if lower.contains("בהופעה חיה")
        || lower.contains("הופעה חיה")
        || lower.contains("живое исполнение")
        || lower.contains("живого исполнения")
        || lower.contains("sped up")
    {
        return true;
    }
    lower.split(|c: char| !c.is_alphanumeric()).any(|tok| {
        matches!(
            tok,
            "live"
                | "cover"
                | "covers"
                | "remix"
                | "karaoke"
                | "acoustic"
                | "unplugged"
                | "instrumental"
                | "sped"
                | "slowed"
                | "reverb"
                | "nightcore"
                | "tribute"
                | "8d"
                | "reaction"
                | "לייב"
                | "קאבר"
                | "קריוקי"
                | "קראוקי"
                | "רמיקס"
                | "אקוסטי"
                | "אקוסטית"
                | "פלייבק"
                | "лайв"
                | "концерт"
                | "концертная"
                | "кавер"
                | "караоке"
                | "ремикс"
                | "акустика"
                | "акустическая"
                | "инструментал"
                | "минусовка"
        )
    })
}

fn is_unambiguous_trailing_dash_noise(tail: &str) -> bool {
    let lower = collapse_whitespace(&strip_combining_marks(tail).to_lowercase());
    if lower.is_empty() {
        return true;
    }
    if matches!(
        lower.as_str(),
        "official"
            | "official audio"
            | "official video"
            | "official music video"
            | "official lyric video"
            | "official visualizer"
            | "official visualiser"
            | "music video"
            | "lyric video"
            | "lyrics video"
            | "lyrics"
            | "with lyrics"
            | "audio"
            | "visualizer"
            | "visualiser"
            | "mv"
            | "m/v"
            | "full song"
            | "live"
            | "remaster"
            | "remastered"
            | "deluxe edition"
            | "radio edit"
            | "קליפ רשמי"
            | "אודיו רשמי"
            | "וידאו קליפ"
            | "עם מילים"
            | "официальный клип"
            | "официальное видео"
            | "официальное аудио"
            | "лирик видео"
            | "текст песни"
    ) || [
        "official audio",
        "official video",
        "official music video",
        "official lyric",
        "official visualizer",
        "remaster",
        "deluxe edition",
        "radio edit",
        "קליפ רשמי",
        "אודיו רשמי",
        "официальный клип",
        "официальное видео",
        "официальное аудио",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    if contains_recording_variant_word(&lower) {
        return false;
    }
    if [
        "שירי ילדים",
        "שיר ילדים",
        "לפעוטות",
        "לילדים",
        "השיר המלא",
        "שיר מלא",
        "מילים לשיר",
        "ילדות ישראלית",
        "songs for kids",
        "kids songs",
        "nursery rhymes",
        "sing along",
        "sing-along",
        "baby songs",
        "детские песни",
        "песни для детей",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    // Mirror non-variant soundtrack, edition, and release-year tags from
    // `is_bracket_noise_tag` for DDEX / YouTube Music `"Title - From \"Movie\""`
    // and `"Title - Single Version"` rows.
    lower.starts_with("from \"")
        || lower.starts_with("from '")
        || lower.starts_with("from \u{201c}")
        || lower.starts_with("from the ")
        || lower.starts_with("מתוך ")
        || lower.starts_with("из ")
        || matches!(
            lower.as_str(),
            "original soundtrack"
                | "original motion picture soundtrack"
                | "official soundtrack"
                | "soundtrack"
                | "ost"
                | "theme song"
                | "original score"
                | "single version"
                | "album version"
                | "bonus track"
                | "explicit"
                | "clean"
                | "mono"
                | "stereo"
                | "פסקול"
                | "שיר נושא"
                | "саундтрек"
        )
        || lower.contains("original soundtrack")
        || lower.contains("official soundtrack")
        || lower.contains("motion picture soundtrack")
        || lower.contains("theme song")
        || lower.contains("single version")
        || lower.contains("album version")
        || lower.contains("bonus track")
        || (lower.len() == 4
            && lower.bytes().all(|b| b.is_ascii_digit())
            && (lower.starts_with("19") || lower.starts_with("20")))
}

fn strip_handle_tokens(raw: &str) -> String {
    let mut no_bracket_handles = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            let mut inner = String::new();
            let mut found_close = false;
            for c in chars.by_ref() {
                if c == close {
                    found_close = true;
                    break;
                }
                inner.push(c);
            }
            if found_close && inner.trim().starts_with('@') {
                no_bracket_handles.push(' ');
            } else {
                no_bracket_handles.push(ch);
                no_bracket_handles.push_str(&inner);
                if found_close {
                    no_bracket_handles.push(close);
                }
            }
        } else {
            no_bracket_handles.push(ch);
        }
    }
    no_bracket_handles
        .split_whitespace()
        .filter(|tok| !tok.starts_with('@'))
        .collect::<Vec<_>>()
        .join(" ")
}

fn clean_youtube_artist(raw_artist: &str) -> String {
    let mut work = strip_handle_tokens(raw_artist.trim());
    for _ in 0..6 {
        let before = work.clone();
        let trimmed = work
            .trim()
            .trim_end_matches(|c: char| matches!(c, '-' | '–' | '—' | ',' | '|' | '•' | ':'))
            .trim();
        let mut next = trimmed.to_string();

        let lower_whole = next.to_lowercase();
        if matches!(
            lower_whole.as_str(),
            "1thek" | "1thek (원더케이)" | "bussongs.com" | "bussongs" | "vevo"
        ) {
            return String::new();
        }

        const SUFFIXES: &[&str] = &[
            " - nursery rhymes & kids songs",
            " nursery rhymes & kids songs",
            " - nursery rhymes",
            " nursery rhymes",
            " & kids songs",
            " - kids songs",
            ", from bussongs.com",
            " from bussongs.com",
            " - bussongs.com",
            " bussongs.com",
            " - topic",
            " - official music channel",
            " - official channel",
            " - official music",
            " - official",
            " official music channel",
            " official channel",
            " official music",
            " official",
            " (official)",
            " [official]",
            " - vevo",
            " vevo",
            " - 1thek",
            " 1thek",
            " (원더케이)",
            " - הערוץ הרשמי",
            " הערוץ הרשמי",
            " - רשמי",
            " - официальный канал",
            " официальный канал",
        ];

        let mut stripped = false;
        for suf in SUFFIXES {
            if let Some(head) = strip_suffix_ci(&next, suf) {
                next = head.trim().to_string();
                stripped = true;
                break;
            }
        }
        if !stripped
            && next.len() >= 6
            && let Some(head) = strip_suffix_ci(&next, "vevo")
            && head.chars().last().is_some_and(char::is_alphanumeric)
        {
            next = head.trim().to_string();
        }

        work = next
            .trim()
            .trim_end_matches(|c: char| matches!(c, '-' | '–' | '—' | ',' | '|' | '•' | ':'))
            .trim()
            .to_string();
        if work == before {
            break;
        }
    }
    collapse_whitespace(&work)
}

fn strip_promo_tail(raw_title: &str) -> &str {
    const SEPS: &[&str] = &[" | ", " • ", " ｜ "];
    let mut earliest: Option<usize> = None;
    for sep in SEPS {
        if let Some(pos) = raw_title.find(sep) {
            let head = raw_title[..pos].trim();
            if !head.is_empty() && earliest.is_none_or(|best| pos < best) {
                earliest = Some(pos);
            }
        }
    }
    match earliest {
        Some(pos) => raw_title[..pos].trim(),
        None => raw_title.trim(),
    }
}

fn strip_bracket_noise_preserving_meaningful(base: &str) -> String {
    let mut out = String::with_capacity(base.len());
    let mut chars = base.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '(' || ch == '[' || ch == '【' {
            let close = match ch {
                '(' => ')',
                '[' => ']',
                _ => '】',
            };
            let mut inner = String::new();
            let mut found_close = false;
            for c in chars.by_ref() {
                if c == close {
                    found_close = true;
                    break;
                }
                inner.push(c);
            }
            if found_close && is_bracket_noise_tag(&inner) {
                out.push(' ');
            } else {
                out.push(ch);
                out.push_str(&inner);
                if found_close {
                    out.push(close);
                }
            }
        } else {
            out.push(ch);
        }
    }
    collapse_whitespace(&out)
}

fn split_first_dash(s: &str) -> Option<(&str, &str)> {
    const SEPS: &[&str] = &[" - ", " – ", " — "];
    let mut earliest: Option<(usize, usize)> = None;
    for sep in SEPS {
        if let Some(pos) = s.find(sep)
            && earliest.is_none_or(|(best_pos, _)| pos < best_pos)
        {
            earliest = Some((pos, sep.len()));
        }
    }
    let (pos, len) = earliest?;
    let left = s[..pos].trim();
    let right = s[pos + len..].trim();
    if left.is_empty() || right.is_empty() {
        None
    } else {
        Some((left, right))
    }
}

fn split_last_dash(s: &str) -> Option<(&str, &str)> {
    const SEPS: &[&str] = &[" - ", " – ", " — "];
    let mut latest: Option<(usize, usize)> = None;
    for sep in SEPS {
        if let Some(pos) = s.rfind(sep)
            && latest.is_none_or(|(best_pos, _)| pos > best_pos)
        {
            latest = Some((pos, sep.len()));
        }
    }
    let (pos, len) = latest?;
    let left = s[..pos].trim();
    let right = s[pos + len..].trim();
    if left.is_empty() || right.is_empty() {
        None
    } else {
        Some((left, right))
    }
}

fn segment_matches_artist(segment: &str, artist: &str) -> bool {
    if segment.to_lowercase() == artist.to_lowercase() {
        return true;
    }
    let seg_norm = normalize_lyrics_text(segment);
    let artist_norm = normalize_lyrics_text(artist);
    !seg_norm.is_empty()
        && (seg_norm == artist_norm
            || split_normalized_artists(artist)
                .first()
                .is_some_and(|primary| *primary == seg_norm))
}

fn is_generic_or_noisy_artist(artist: &str) -> bool {
    let norm = normalize_lyrics_text(artist);
    if norm.is_empty() {
        return true;
    }
    if matches!(
        norm.as_str(),
        "various artists"
            | "various"
            | "unknown"
            | "unknown artist"
            | "kids songs"
            | "kid songs"
            | "children s songs"
            | "childrens songs"
            | "nursery rhymes"
            | "nursery rhymes kids songs"
            | "nursery rhymes and kids songs"
            | "cartoon kids songs"
            | "topic"
            | "youtube"
            | "youtube music"
            | "auto generated by youtube"
            | "1thek"
            | "1thek 원더케이"
            | "bussongs"
            | "bussongs com"
            | "from bussongs com"
            | "vevo"
            | "official"
            | "lyrics"
            | "lyric video"
            | "super simple songs"
            | "super simple"
            | "pinkfong"
            | "pinkfong baby shark"
            | "cocomelon"
            | "little baby bum"
            | "babybus"
            | "bounce patrol"
            | "the kiboomers"
            | "kiboomers"
            | "mother goose club"
            | "dave and ava"
            | "loo loo kids"
            | "looloo kids"
            | "little angel"
            | "chu chu tv"
            | "chuchutv"
            | "singing walrus"
            | "the singing walrus"
            | "songs for kids"
            | "baby songs"
            | "kids tv"
            | "kidstv"
            | "kids music"
            | "lullaby"
            | "lullabies"
            | "הופ ילדות ישראלית"
            | "הופ"
            | "ערוץ הופ"
            | "הופ קטנטנים"
            | "ילדות ישראלית"
            | "בייבי"
            | "בייבי tv"
            | "ערוץ בייבי"
            | "כאן חינוכית"
            | "מיכל הקטנה"
            | "שירי ילדים"
            | "שירי ילדים ישראליים"
            | "שירי ילדים בעברית"
            | "שירי הפעלה"
            | "לילדים"
            | "לפעוטות"
            | "לולי"
            | "ערוץ לולי"
            | "מילים לשירים"
            | "детские песни"
            | "песни для детей"
            | "синий трактор"
            | "теремок тв"
            | "кукутики"
            | "малышарики"
    ) {
        return true;
    }
    [
        "nursery rhymes",
        "kids songs",
        "songs for kids",
        "baby songs",
        "שירי ילדים",
        "ילדות ישראלית",
        "לפעוטות",
        "детские песни",
        "песни для детей",
    ]
    .iter()
    .any(|kw| norm.contains(kw))
}

/// Upload-aggregator / placeholder channels whose video titles commonly embed
/// `"Artist - Title"`. Named kids performers/brands (`Pinkfong`, `Super Simple Songs`,
/// `CoComelon`, `הופ! ילדות ישראלית`, `מיכל הקטנה`, etc.) stay in
/// `is_generic_or_noisy_artist` for LRCLIB artist-drop fallback, but must NOT
/// trigger `"Artist - Title"` splitting that would mangle `"Song Title - Subtitle"`.
fn is_dash_split_aggregator_artist(artist: &str) -> bool {
    let norm = normalize_lyrics_text(artist);
    if norm.is_empty() {
        return true;
    }
    matches!(
        norm.as_str(),
        "various artists"
            | "various"
            | "unknown"
            | "unknown artist"
            | "kids songs"
            | "kid songs"
            | "children s songs"
            | "childrens songs"
            | "nursery rhymes"
            | "nursery rhymes kids songs"
            | "nursery rhymes and kids songs"
            | "cartoon kids songs"
            | "topic"
            | "youtube"
            | "youtube music"
            | "auto generated by youtube"
            | "1thek"
            | "1thek 원더케이"
            | "bussongs"
            | "bussongs com"
            | "from bussongs com"
            | "vevo"
            | "official"
            | "lyrics"
            | "lyric video"
            | "songs for kids"
            | "baby songs"
            | "kids tv"
            | "kidstv"
            | "kids music"
            | "lullaby"
            | "lullabies"
            | "שירי ילדים"
            | "שירי ילדים ישראליים"
            | "שירי ילדים בעברית"
            | "שירי הפעלה"
            | "לילדים"
            | "לפעוטות"
            | "מילים לשירים"
            | "детские песни"
            | "песни для детей"
    )
}

fn strip_title_noise(raw_title: &str) -> String {
    let cleaned_nikud = strip_hebrew_nikud(raw_title);
    let mut title = strip_bracket_noise_preserving_meaningful(strip_promo_tail(&cleaned_nikud));

    for _ in 0..3 {
        let mut cut = None;
        for sep in [" - ", " – ", " — "] {
            if let Some(pos) = title.rfind(sep) {
                let head = title[..pos].trim();
                let tail = title[pos + sep.len()..].trim();
                if !head.is_empty() && is_unambiguous_trailing_dash_noise(tail) {
                    cut = Some(head.to_string());
                    break;
                }
            }
        }
        if let Some(head) = cut {
            title = head;
        } else {
            break;
        }
    }
    collapse_whitespace(&title)
}

/// Normalize noisy YouTube / YouTube Music track titles and channel names into clean
/// `(title, artist)` metadata suitable for LRCLIB `/api/get` and `/api/search` queries.
pub fn clean_youtube_track_metadata(raw_title: &str, raw_artist: &str) -> (String, String) {
    let clean_raw_artist = strip_hebrew_nikud(raw_artist);
    let mut artist = clean_youtube_artist(&clean_raw_artist);
    let mut title = strip_title_noise(raw_title);

    // Strip redundant leading "<artist> - " OR trailing " - <artist>" (common on Hebrew RTL
    // YouTube uploads formatted as "Title - Artist").
    if !artist.is_empty() {
        if let Some((lead, rest)) = split_first_dash(&title)
            && segment_matches_artist(lead, &artist)
        {
            title = rest.to_string();
        } else if let Some((head, tail)) = split_last_dash(&title)
            && segment_matches_artist(tail, &artist)
        {
            title = head.to_string();
        }
    }

    // If cleaned artist is an empty/placeholder/aggregator channel (e.g. "Various Artists",
    // "Topic", "YouTube", "1theK", "BusSongs", "שירי ילדים"), split "Artist - Title".
    // Named kids performers/brands (Pinkfong, CoComelon, Super Simple Songs, מיכל הקטנה, etc.)
    // are NOT split here so `"Song Title - Subtitle"` keeps its performer and title intact.
    if is_dash_split_aggregator_artist(&artist)
        && let Some((lead, rest)) = split_first_dash(&title)
    {
        let extracted = clean_youtube_artist(lead);
        if !extracted.is_empty() && !is_dash_split_aggregator_artist(&extracted) {
            artist = extracted;
            title = rest.to_string();
        } else {
            title = rest.to_string();
            if let Some((a2, t2)) = split_first_dash(&title) {
                let extracted2 = clean_youtube_artist(a2);
                if !extracted2.is_empty() && !is_dash_split_aggregator_artist(&extracted2) {
                    artist = extracted2;
                    title = t2.to_string();
                }
            }
        }
    }

    (collapse_whitespace(&title), collapse_whitespace(&artist))
}

/// Normalize a track title or artist name for fuzzy LRCLIB search matching:
/// strips remaster/deluxe/edition/YouTube tags, strips Unicode combining marks (including Hebrew
/// nikud/cantillation) and non-splitting punctuation (`'`, `"`, `׳`, `״`), and collapses
/// separators (including Hebrew maqqef `־`) into single spaces.
pub fn normalize_lyrics_text(raw: &str) -> String {
    let stripped = strip_edition_suffixes(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = true;
    for ch in stripped.chars() {
        if is_combining_mark(ch) || is_non_splitting_punct(ch) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn strip_edition_suffixes(raw: &str) -> String {
    // Strip trailing " - Remastered ...", " - Deluxe ...", " - Radio Edit", etc.
    let base = if let Some((head, tail)) = raw.rsplit_once(" - ") {
        let lower = tail.to_lowercase();
        if is_unambiguous_trailing_dash_noise(tail)
            || [
                "remaster",
                "deluxe",
                "edition",
                "version",
                "radio edit",
                "single",
                "bonus",
                "explicit",
                "mono",
                "stereo",
            ]
            .iter()
            .any(|kw| lower.contains(kw))
        {
            head
        } else {
            raw
        }
    } else {
        raw
    };

    // Strip parenthetical / bracketed noise tags like "(Remastered 2019)", "(Official Audio)",
    // or "(feat. ...)". Keep meaningful part markers like "(Pt 1)" / "(Part 2)" so part numbers
    // still match.
    let mut out = String::with_capacity(base.len());
    let mut chars = base.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '(' || ch == '[' || ch == '【' {
            let close = match ch {
                '(' => ')',
                '[' => ']',
                _ => '】',
            };
            let mut inner = String::new();
            let mut found_close = false;
            for c in chars.by_ref() {
                if c == close {
                    found_close = true;
                    break;
                }
                inner.push(c);
            }
            if !is_bracket_noise_tag(&inner) {
                out.push(' ');
                out.push_str(&inner);
                if found_close {
                    out.push(' ');
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn build_plain_lyrics(plain_raw: &str, duration_secs: Option<u64>) -> Option<SyncedLyrics> {
    let texts: Vec<String> = plain_raw
        .lines()
        .map(|l| sanitize_text(l.trim(), 200))
        .filter(|l| !l.is_empty())
        .collect();
    if texts.is_empty() {
        return None;
    }
    Some(SyncedLyrics {
        synced: false,
        duration_secs,
        lines: Vec::new(),
        plain_text: Some(texts.join("\n")),
    })
}

fn candidate_duration_secs(v: &Value) -> Option<u64> {
    v.get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d.round() as u64)
}

fn synced_duration_matches(v: &Value, want_duration_secs: Option<u64>) -> bool {
    let Some(want) = want_duration_secs.filter(|&d| d > 0) else {
        return true;
    };
    let Some(cand) = candidate_duration_secs(v) else {
        return true;
    };
    (cand as i64 - want as i64).abs() <= MAX_SYNCED_DURATION_DELTA_SECS
}

fn parse_lrclib_record(
    v: &Value,
    duration_secs: Option<u64>,
    allow_plain: bool,
) -> Option<SyncedLyrics> {
    if v.get("instrumental").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let cand_dur = candidate_duration_secs(v).or(duration_secs);
    if synced_duration_matches(v, duration_secs)
        && let Some(synced_raw) = v.get("syncedLyrics").and_then(Value::as_str)
    {
        let lines = parse_lrc(synced_raw);
        if !lines.is_empty() && !lines.iter().all(|l| l.at_ms == 0) {
            return Some(SyncedLyrics {
                synced: true,
                duration_secs: cand_dur,
                lines,
                plain_text: None,
            });
        }
    }
    if allow_plain {
        if let Some(plain_raw) = v.get("plainLyrics").and_then(Value::as_str) {
            return build_plain_lyrics(plain_raw, cand_dur);
        }
        // When `syncedLyrics` exists but duration differed by > MAX_SYNCED_DURATION_DELTA_SECS
        // and no separate `plainLyrics` field was returned, fall back to static un-timed text
        // (zero fake timestamps).
        if let Some(synced_raw) = v.get("syncedLyrics").and_then(Value::as_str) {
            let lines = parse_lrc(synced_raw);
            if !lines.is_empty() {
                let text = lines
                    .into_iter()
                    .map(|l| l.text)
                    .collect::<Vec<_>>()
                    .join("\n");
                return build_plain_lyrics(&text, cand_dur);
            }
        }
    }
    None
}

fn lyric_fingerprint(lyrics: &SyncedLyrics) -> String {
    let first_three: Vec<String> = if lyrics.synced {
        lyrics
            .lines
            .iter()
            .map(|l| normalize_lyrics_text(&l.text))
            .filter(|s| !s.is_empty())
            .take(3)
            .collect()
    } else {
        lyrics
            .plain_text
            .as_deref()
            .unwrap_or("")
            .lines()
            .map(normalize_lyrics_text)
            .filter(|s| !s.is_empty())
            .take(3)
            .collect()
    };
    first_three.join("|")
}

fn split_hebrew_vav_conjunction(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    let mut pos = 0;
    while let Some(rel) = seg[pos..].find(" ו") {
        let abs = pos + rel;
        let after = &seg[abs + " ו".len()..];
        let next_word = after.split_whitespace().next().unwrap_or("");
        let hebrew_letters = next_word
            .chars()
            .filter(|c| ('\u{05D0}'..='\u{05EA}').contains(c))
            .count();
        let starts_hebrew = after
            .chars()
            .next()
            .is_some_and(|c| ('\u{05D0}'..='\u{05EA}').contains(&c));
        if starts_hebrew && hebrew_letters >= 2 {
            out.push_str(&seg[pos..abs]);
            out.push('\n');
            pos = abs + " ו".len();
        } else {
            out.push_str(&seg[pos..abs + " ו".len()]);
            pos = abs + " ו".len();
        }
    }
    out.push_str(&seg[pos..]);
    out
}

pub(crate) fn split_raw_artists(raw: &str) -> Vec<String> {
    // Split multi-artist metadata across EN/HE/RU collaboration delimiters while preserving
    // individual artist names cleanly.
    let mut work = raw.to_string();
    for sep in [
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
        " with ",
        " x ",
        " & ",
        " / ",
        ";",
        ",",
    ] {
        // Case-insensitive ASCII delimiter replacement without changing non-ASCII chars.
        let lower = work.to_ascii_lowercase();
        if lower.contains(sep) {
            let mut next = String::with_capacity(work.len());
            let mut pos = 0;
            while let Some(rel) = lower[pos..].find(sep) {
                let abs = pos + rel;
                next.push_str(&work[pos..abs]);
                next.push('\n');
                pos = abs + sep.len();
            }
            next.push_str(&work[pos..]);
            work = next;
        }
    }
    for sep in [
        " מארח את ",
        " מארחת את ",
        " מארח ",
        " מארחת ",
        " עם ",
        " ו-",
        " и ",
        " И ",
    ] {
        if work.contains(sep) {
            work = work.replace(sep, "\n");
        }
    }
    if work.contains(" ו") {
        work = work
            .lines()
            .map(split_hebrew_vav_conjunction)
            .collect::<Vec<_>>()
            .join("\n");
    }
    let mut parts = Vec::new();
    for seg in work.lines() {
        let trimmed = seg.trim();
        if !trimmed.is_empty() && !parts.iter().any(|p: &String| p.eq_ignore_ascii_case(trimmed)) {
            parts.push(trimmed.to_string());
        }
    }
    parts
}

fn split_normalized_artists(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_raw_artists(raw) {
        let norm = normalize_lyrics_text(&part);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

fn match_artist_score(want_raw: &str, cand_raw: &str) -> Option<i32> {
    let want_full = normalize_lyrics_text(want_raw);
    let cand_full = normalize_lyrics_text(cand_raw);
    if want_full.is_empty() || cand_full.is_empty() {
        return None;
    }
    if cand_full == want_full {
        return Some(50);
    }
    let want_parts = split_normalized_artists(want_raw);
    let cand_parts = split_normalized_artists(cand_raw);
    if let (Some(wp), Some(cp)) = (want_parts.first(), cand_parts.first()) {
        if wp == cp {
            return Some(40);
        }
        if cand_parts.iter().any(|c| c == wp) || want_parts.iter().any(|w| w == cp) {
            return Some(35);
        }
        if token_overlap_ratio(wp, cp) >= 0.80 {
            return Some(25);
        }
    }
    if token_overlap_ratio(&want_full, &cand_full) >= 0.80 {
        return Some(25);
    }
    None
}

fn token_overlap_ratio(a: &str, b: &str) -> f32 {
    let a_tokens: Vec<&str> = a.split_whitespace().collect();
    let b_tokens: Vec<&str> = b.split_whitespace().collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0.0;
    }
    let shared = a_tokens.iter().filter(|t| b_tokens.contains(t)).count();
    let denom = a_tokens.len().max(b_tokens.len()) as f32;
    shared as f32 / denom
}

fn strip_leading_article(norm: &str) -> &str {
    for prefix in ["the ", "a ", "an "] {
        if let Some(rest) = norm.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    if let Some(rest) = norm.strip_prefix('ה') {
        let first_word_chars = rest
            .split_whitespace()
            .next()
            .map(|w| w.chars().count())
            .unwrap_or(0);
        let multi_word = norm.contains(' ');
        if first_word_chars >= 3 || (multi_word && first_word_chars >= 2) {
            return rest;
        }
    }
    norm
}

fn non_article_tokens(norm: &str) -> Vec<&str> {
    norm.split_whitespace()
        .filter(|tok| !matches!(*tok, "the" | "a" | "an"))
        .collect()
}

fn title_match_score(want_title: &str, cand_title: &str, require_artist: bool) -> Option<i32> {
    if cand_title == want_title {
        return Some(80);
    }
    let want_no_art = strip_leading_article(want_title);
    let cand_no_art = strip_leading_article(cand_title);
    if !want_no_art.is_empty() && want_no_art == cand_no_art {
        return Some(75);
    }
    let want_content = non_article_tokens(want_title);
    let cand_content = non_article_tokens(cand_title);
    if !want_content.is_empty()
        && want_content == cand_content
        && token_overlap_ratio(want_title, cand_title) >= 0.80
    {
        return Some(70);
    }
    let want_title_tokens = want_title.split_whitespace().count();
    if (require_artist || want_title_tokens >= 3)
        && token_overlap_ratio(want_title, cand_title) >= 0.85
    {
        return Some(55);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Hebrew,
    Cyrillic,
    Latin,
    Other,
}

fn dominant_script(text: &str) -> ScriptKind {
    let mut he = 0usize;
    let mut cyr = 0usize;
    let mut lat = 0usize;
    for ch in text.chars() {
        match ch {
            '\u{0590}'..='\u{05FF}' => he += 1,
            '\u{0400}'..='\u{04FF}' => cyr += 1,
            'A'..='Z' | 'a'..='z' => lat += 1,
            _ => {}
        }
    }
    if he > 0 && he >= cyr && he >= lat {
        ScriptKind::Hebrew
    } else if cyr > 0 && cyr >= he && cyr >= lat {
        ScriptKind::Cyrillic
    } else if lat > 0 {
        ScriptKind::Latin
    } else {
        ScriptKind::Other
    }
}

fn lyrics_script(lyrics: &SyncedLyrics) -> ScriptKind {
    let sample: String = if lyrics.synced {
        lyrics
            .lines
            .iter()
            .take(5)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        lyrics
            .plain_text
            .as_deref()
            .unwrap_or("")
            .lines()
            .take(5)
            .collect::<Vec<_>>()
            .join(" ")
    };
    dominant_script(&sample)
}

struct ScoredCandidate {
    meta_score: i32,
    duration_delta: Option<i64>,
    lyrics: SyncedLyrics,
}

struct LyricCluster {
    first_index: usize,
    support: usize,
    best: ScoredCandidate,
}

fn rep_rank_key(cand: &ScoredCandidate) -> (bool, Reverse<i64>, i32) {
    (
        cand.lyrics.synced,
        Reverse(cand.duration_delta.unwrap_or(i64::MAX)),
        cand.meta_score,
    )
}

fn cluster_rank_key(cluster: &LyricCluster) -> (bool, i32, Reverse<i64>, usize, Reverse<usize>) {
    let consensus_bonus = (cluster.support.saturating_sub(1).min(2) * 5) as i32;
    (
        cluster.best.lyrics.synced,
        cluster.best.meta_score + consensus_bonus,
        Reverse(cluster.best.duration_delta.unwrap_or(i64::MAX)),
        cluster.support,
        Reverse(cluster.first_index),
    )
}

#[cfg(test)]
fn select_best_search_match(
    candidates: &[Value],
    query: &LyricsQuery<'_>,
    allow_plain: bool,
) -> Option<SyncedLyrics> {
    select_best_search_match_inner(candidates, query, allow_plain, true)
}

fn select_best_search_match_inner(
    candidates: &[Value],
    query: &LyricsQuery<'_>,
    allow_plain: bool,
    require_artist: bool,
) -> Option<SyncedLyrics> {
    let want_artist = normalize_lyrics_text(query.artist);
    let want_title = normalize_lyrics_text(query.title);
    let want_album = query
        .album
        .map(normalize_lyrics_text)
        .filter(|s| !s.is_empty());
    if want_title.is_empty() || (require_artist && want_artist.is_empty()) {
        return None;
    }
    let want_script = dominant_script(&want_title);

    let mut clusters: HashMap<String, LyricCluster> = HashMap::new();
    let mut fallback_idx = 0usize;

    for (idx, candidate) in candidates.iter().enumerate() {
        if candidate
            .get("instrumental")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let raw_cand_artist = candidate
            .get("artistName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cand_title = candidate
            .get("trackName")
            .or_else(|| candidate.get("name"))
            .and_then(Value::as_str)
            .map(normalize_lyrics_text)
            .unwrap_or_default();
        if cand_title.is_empty() || (require_artist && raw_cand_artist.trim().is_empty()) {
            continue;
        }

        // Artist must match via full normalized equality, split primary/multi-artist equality,
        // or strong token overlap (>= 0.80). Never match loose substrings like "Air" in "Chairlift".
        // In title-only fallback (generic/noisy YouTube channel artist or fallback after zero
        // artist-matched candidates), artist is optional and grants a bonus when present.
        let artist_score = if require_artist {
            let Some(score) = match_artist_score(query.artist, raw_cand_artist) else {
                continue;
            };
            score
        } else if !want_artist.is_empty() && !raw_cand_artist.trim().is_empty() {
            match_artist_score(query.artist, raw_cand_artist).unwrap_or(0)
        } else {
            0
        };

        // Title must match exactly, ignoring leading articles ("the"/"a"/"an"/Hebrew "ה"),
        // 100% content-token equality with >= 0.80 overlap, or >= 0.85 token overlap.
        // Never match loose substrings like "One" in "Someone Like You".
        let Some(title_score) = title_match_score(&want_title, &cand_title, require_artist) else {
            continue;
        };

        let Some(lyrics) = parse_lrclib_record(candidate, query.duration_secs, allow_plain) else {
            continue;
        };

        let mut meta_score = artist_score + title_score;
        if matches!(want_script, ScriptKind::Hebrew | ScriptKind::Cyrillic) {
            let cand_script = lyrics_script(&lyrics);
            if cand_script == want_script {
                meta_score += 25;
            } else if cand_script != ScriptKind::Other {
                meta_score -= 30;
            }
        }
        if let Some(ref album) = want_album {
            let cand_album = candidate
                .get("albumName")
                .and_then(Value::as_str)
                .map(normalize_lyrics_text)
                .unwrap_or_default();
            if !cand_album.is_empty()
                && (cand_album == *album || token_overlap_ratio(&cand_album, album) >= 0.80)
            {
                meta_score += 15;
            }
        }
        let duration_delta = match (
            query.duration_secs.filter(|&d| d > 0),
            candidate_duration_secs(candidate),
        ) {
            (Some(want_dur), Some(cand_dur)) => {
                let diff = (cand_dur as i64 - want_dur as i64).abs();
                if diff <= 5 {
                    meta_score += 45;
                } else if diff <= 10 {
                    meta_score += 30;
                } else if diff <= MAX_SYNCED_DURATION_DELTA_SECS {
                    meta_score += 15;
                } else {
                    meta_score -= 25;
                }
                Some(diff)
            }
            _ => None,
        };

        let fp = lyric_fingerprint(&lyrics);
        let key = if fp.is_empty() {
            fallback_idx += 1;
            format!("__anon_{fallback_idx}")
        } else {
            fp
        };
        let scored = ScoredCandidate {
            meta_score,
            duration_delta,
            lyrics,
        };

        match clusters.get_mut(&key) {
            Some(cluster) => {
                cluster.support += 1;
                if rep_rank_key(&scored) > rep_rank_key(&cluster.best) {
                    cluster.best = scored;
                }
            }
            None => {
                clusters.insert(
                    key,
                    LyricCluster {
                        first_index: idx,
                        support: 1,
                        best: scored,
                    },
                );
            }
        }
    }

    clusters
        .into_values()
        .max_by(|a, b| cluster_rank_key(a).cmp(&cluster_rank_key(b)))
        .map(|c| c.best.lyrics)
}

const MAX_LYRICS_JSON_BYTES: usize = 512 * 1024;

async fn read_bounded_json(mut resp: reqwest::Response, max_bytes: usize) -> Option<Value> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).ok()
}

async fn query_lrclib_search(
    client: &reqwest::Client,
    base: &str,
    params: &[(&str, &str)],
    query: &LyricsQuery<'_>,
    allow_plain: bool,
    require_artist: bool,
) -> Option<SyncedLyrics> {
    let url = format!("{base}/api/search");
    let resp = client.get(&url).query(params).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let list = read_bounded_json(resp, MAX_LYRICS_JSON_BYTES).await?;
    let candidates = list.as_array()?;
    select_best_search_match_inner(candidates, query, allow_plain, require_artist)
}

async fn query_lrclib_get(
    client: &reqwest::Client,
    base: &str,
    artist: &str,
    title: &str,
    album: Option<&str>,
    duration_secs: Option<u64>,
    allow_plain: bool,
) -> Option<(bool, Option<SyncedLyrics>)> {
    let mut get_params: Vec<(&str, String)> = vec![
        ("artist_name", artist.to_string()),
        ("track_name", title.to_string()),
    ];
    if let Some(alb) = album {
        get_params.push(("album_name", alb.to_string()));
    }
    if let Some(dur) = duration_secs {
        get_params.push(("duration", dur.to_string()));
    }
    let get_url = format!("{base}/api/get");
    let resp = client.get(&get_url).query(&get_params).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v = read_bounded_json(resp, MAX_LYRICS_JSON_BYTES).await?;
    if v.get("instrumental").and_then(Value::as_bool).unwrap_or(false) {
        return Some((true, None));
    }
    let parsed = parse_lrclib_record(&v, duration_secs, allow_plain)?;
    Some((false, Some(parsed)))
}

fn emit_lyrics_fetch_log(
    result: &'static str,
    want_duration_secs: Option<u64>,
    found: Option<&SyncedLyrics>,
    started: Instant,
    cleaned_changed: bool,
) {
    let duration_delta_s = match (
        want_duration_secs.filter(|&d| d > 0),
        found.and_then(|l| l.duration_secs).filter(|&d| d > 0),
    ) {
        (Some(want), Some(cand)) => (cand as i64 - want as i64).abs(),
        _ => -1,
    };
    tracing::info!(
        event = "lyrics_fetch",
        result = result,
        duration_delta_s = duration_delta_s,
        latency_ms = started.elapsed().as_millis() as u64,
        cleaned_changed = cleaned_changed,
        "lyrics lookup finished"
    );
}

/// Fetch synced (or static plain fallback) lyrics from LRCLIB (`base_url` defaults to `https://lrclib.net`).
/// Never surfaces offline/404/instrumental failures as UI errors — returns `Ok(None)` cleanly.
pub async fn fetch_synced_lyrics(
    base_url: Option<&str>,
    artist: &str,
    title: &str,
) -> Result<Option<SyncedLyrics>, String> {
    fetch_synced_lyrics_for(
        base_url,
        &LyricsQuery {
            artist,
            title,
            album: None,
            duration_secs: None,
        },
    )
    .await
}

/// Fetch strictly timestamped LRC lyrics (`synced == true` only, never plain-text fallback).
pub async fn fetch_strict_synced_lyrics_for(
    base_url: Option<&str>,
    query: &LyricsQuery<'_>,
) -> Result<Option<SyncedLyrics>, String> {
    fetch_lyrics_inner(base_url, query, false).await
}

/// Fetch best available lyrics for the live Now Playing UI: prefers verified synced LRC
/// (exact -> cleaned -> clustered search) and falls back cleanly to static `plain_text`
/// (`synced == false`, zero fake timestamps) when no synced LRC exists.
pub async fn fetch_best_lyrics_for(
    base_url: Option<&str>,
    query: &LyricsQuery<'_>,
) -> Result<Option<SyncedLyrics>, String> {
    fetch_lyrics_inner(base_url, query, true).await
}

/// Fetch synced (or static plain fallback) lyrics using full metadata (`artist`, `title`, optional
/// `album` and `duration_secs`), falling back from `/api/get` to `/api/search` when needed.
pub async fn fetch_synced_lyrics_for(
    base_url: Option<&str>,
    query: &LyricsQuery<'_>,
) -> Result<Option<SyncedLyrics>, String> {
    fetch_lyrics_inner(base_url, query, true).await
}

async fn fetch_lyrics_inner(
    base_url: Option<&str>,
    query: &LyricsQuery<'_>,
    allow_plain: bool,
) -> Result<Option<SyncedLyrics>, String> {
    let started = Instant::now();
    let raw_artist = query.artist.trim();
    let raw_title = query.title.trim();
    let (clean_title, clean_artist) = clean_youtube_track_metadata(raw_title, raw_artist);
    let cleaned_changed = clean_title != raw_title || clean_artist != raw_artist;
    let duration_secs = query.duration_secs.filter(|&d| d > 0);

    // Never reject an empty-artist query when `clean_title` is non-empty: proceed to title-only lookup.
    if clean_title.is_empty() {
        emit_lyrics_fetch_log("invalid_query", duration_secs, None, started, cleaned_changed);
        return Ok(None);
    }

    let artist = clean_artist.as_str();
    let title = clean_title.as_str();
    let album = query.album.map(str::trim).filter(|s| !s.is_empty());
    let generic_artist = is_generic_or_noisy_artist(artist);
    let normalized_query = LyricsQuery {
        artist,
        title,
        album,
        duration_secs,
    };
    let artist_parts = split_raw_artists(artist);
    let primary_artist = artist_parts
        .first()
        .map(String::as_str)
        .filter(|p| !p.eq_ignore_ascii_case(artist));

    ensure_rustls_crypto_provider();
    let client = match reqwest::Client::builder()
        .timeout(DEFAULT_LYRICS_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ProjectQuack/0.3 (LRCLIB client)")
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            emit_lyrics_fetch_log("client_error", duration_secs, None, started, cleaned_changed);
            return Ok(None);
        }
    };

    let base = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LRCLIB_BASE_URL)
        .trim_end_matches('/');

    // 1. Exact lookup via /api/get using cleaned (artist, title) (plus album & duration).
    let mut plain_fallback: Option<SyncedLyrics> = None;
    if !artist.is_empty() {
        if let Some((instrumental, parsed)) =
            query_lrclib_get(&client, base, artist, title, album, duration_secs, allow_plain).await
        {
            if instrumental {
                emit_lyrics_fetch_log("instrumental", duration_secs, None, started, cleaned_changed);
                return Ok(None);
            }
            if let Some(found) = parsed {
                if found.synced {
                    emit_lyrics_fetch_log(
                        "synced",
                        duration_secs,
                        Some(&found),
                        started,
                        cleaned_changed,
                    );
                    return Ok(Some(found));
                }
                if allow_plain {
                    plain_fallback = Some(found);
                }
            }
        }
        if let Some(primary) = primary_artist
            && let Some((instrumental, parsed)) =
                query_lrclib_get(&client, base, primary, title, album, duration_secs, allow_plain)
                    .await
        {
            if instrumental {
                emit_lyrics_fetch_log("instrumental", duration_secs, None, started, cleaned_changed);
                return Ok(None);
            }
            if let Some(found) = parsed {
                if found.synced {
                    emit_lyrics_fetch_log(
                        "synced",
                        duration_secs,
                        Some(&found),
                        started,
                        cleaned_changed,
                    );
                    return Ok(Some(found));
                }
                if allow_plain && plain_fallback.is_none() {
                    plain_fallback = Some(found);
                }
            }
        }

        // 2. Fallback to /api/search with structured cleaned artist + track params.
        if let Some(found) = query_lrclib_search(
            &client,
            base,
            &[("artist_name", artist), ("track_name", title)],
            &normalized_query,
            allow_plain,
            true,
        )
        .await
        {
            if found.synced {
                emit_lyrics_fetch_log(
                    "synced",
                    duration_secs,
                    Some(&found),
                    started,
                    cleaned_changed,
                );
                return Ok(Some(found));
            }
            if allow_plain && plain_fallback.is_none() {
                plain_fallback = Some(found);
            }
        }
        if let Some(primary) = primary_artist
            && let Some(found) = query_lrclib_search(
                &client,
                base,
                &[("artist_name", primary), ("track_name", title)],
                &normalized_query,
                allow_plain,
                true,
            )
            .await
        {
            if found.synced {
                emit_lyrics_fetch_log(
                    "synced",
                    duration_secs,
                    Some(&found),
                    started,
                    cleaned_changed,
                );
                return Ok(Some(found));
            }
            if allow_plain && plain_fallback.is_none() {
                plain_fallback = Some(found);
            }
        }

        // 3. Fallback to /api/search?q=... with normalized punctuation/edition title
        //    (e.g. "Wings for Marie, Pt. 1" -> "tool wings for marie pt 1").
        let norm_artist = normalize_lyrics_text(primary_artist.unwrap_or(artist));
        let norm_title = normalize_lyrics_text(title);
        if !norm_artist.is_empty() && !norm_title.is_empty() {
            let free_q = format!("{norm_artist} {norm_title}");
            if let Some(found) = query_lrclib_search(
                &client,
                base,
                &[("q", free_q.as_str())],
                &normalized_query,
                allow_plain,
                true,
            )
            .await
            {
                if found.synced {
                    emit_lyrics_fetch_log(
                        "synced",
                        duration_secs,
                        Some(&found),
                        started,
                        cleaned_changed,
                    );
                    return Ok(Some(found));
                }
                if allow_plain && plain_fallback.is_none() {
                    plain_fallback = Some(found);
                }
            }
        }
    }

    // 3b. Hebrew RTL / YouTube "Title - Artist" fallback: when the raw title contained a dash
    //     split and the original artist was empty/generic (so `clean_youtube_track_metadata`
    //     assumed "Artist - Title"), also try the swapped "(artist = title, title = artist)" order.
    let raw_artist_clean = clean_youtube_artist(&strip_hebrew_nikud(raw_artist));
    let stripped_raw_title = strip_title_noise(raw_title);
    if is_generic_or_noisy_artist(&raw_artist_clean)
        && split_first_dash(&stripped_raw_title).is_some()
        && !artist.is_empty()
        && !title.is_empty()
        && !artist.eq_ignore_ascii_case(title)
    {
        let swapped_artist = clean_youtube_artist(title);
        let swapped_title = artist;
        if !swapped_artist.is_empty() && !is_generic_or_noisy_artist(&swapped_artist) {
            let swapped_query = LyricsQuery {
                artist: &swapped_artist,
                title: swapped_title,
                album,
                duration_secs,
            };
            if let Some((instrumental, parsed)) = query_lrclib_get(
                &client,
                base,
                &swapped_artist,
                swapped_title,
                album,
                duration_secs,
                allow_plain,
            )
            .await
            {
                if instrumental {
                    emit_lyrics_fetch_log(
                        "instrumental",
                        duration_secs,
                        None,
                        started,
                        cleaned_changed,
                    );
                    return Ok(None);
                }
                if let Some(found) = parsed {
                    if found.synced {
                        emit_lyrics_fetch_log(
                            "synced",
                            duration_secs,
                            Some(&found),
                            started,
                            cleaned_changed,
                        );
                        return Ok(Some(found));
                    }
                    if allow_plain && plain_fallback.is_none() {
                        plain_fallback = Some(found);
                    }
                }
            }
            if let Some(found) = query_lrclib_search(
                &client,
                base,
                &[("artist_name", swapped_artist.as_str()), ("track_name", swapped_title)],
                &swapped_query,
                allow_plain,
                true,
            )
            .await
            {
                if found.synced {
                    emit_lyrics_fetch_log(
                        "synced",
                        duration_secs,
                        Some(&found),
                        started,
                        cleaned_changed,
                    );
                    return Ok(Some(found));
                }
                if allow_plain && plain_fallback.is_none() {
                    plain_fallback = Some(found);
                }
            }
        }
    }

    // 4. Title-only /api/search fallback:
    //    - Always run when artist is empty or generic/kids/compilation channel.
    //    - For known non-generic artists whose strict search yielded nothing, require a known
    //      duration and synced lyrics matching within 5 s (never plain lyrics) so generic 2-word
    //      titles like "Without You" never pull a different artist's song.
    let norm_title = normalize_lyrics_text(title);
    let title_tokens = norm_title.split_whitespace().count();
    let title_script = dominant_script(&norm_title);
    let strict_unmatched_fallback = !generic_artist
        && plain_fallback.is_none()
        && duration_secs.is_some()
        && (title_tokens >= 2
            || matches!(title_script, ScriptKind::Hebrew | ScriptKind::Cyrillic));
    let allow_title_only_fallback = generic_artist || strict_unmatched_fallback;
    if allow_title_only_fallback {
        let title_only_allow_plain = if strict_unmatched_fallback { false } else { allow_plain };
        let matches_title_only_guard = |found: &SyncedLyrics| -> bool {
            if !strict_unmatched_fallback {
                return true;
            }
            found.synced
                && match (duration_secs, found.duration_secs) {
                    (Some(want), Some(got)) => (want as i64 - got as i64).abs() <= 5,
                    _ => false,
                }
        };
        if let Some(found) = query_lrclib_search(
            &client,
            base,
            &[("track_name", title)],
            &normalized_query,
            title_only_allow_plain,
            false,
        )
        .await
        .filter(matches_title_only_guard)
        {
            if found.synced {
                emit_lyrics_fetch_log(
                    "synced",
                    duration_secs,
                    Some(&found),
                    started,
                    cleaned_changed,
                );
                return Ok(Some(found));
            }
            if title_only_allow_plain && plain_fallback.is_none() {
                plain_fallback = Some(found);
            }
        }
        if !norm_title.is_empty()
            && norm_title != title
            && let Some(found) = query_lrclib_search(
                &client,
                base,
                &[("q", norm_title.as_str())],
                &normalized_query,
                title_only_allow_plain,
                false,
            )
            .await
            .filter(matches_title_only_guard)
        {
            if found.synced {
                emit_lyrics_fetch_log(
                    "synced",
                    duration_secs,
                    Some(&found),
                    started,
                    cleaned_changed,
                );
                return Ok(Some(found));
            }
            if title_only_allow_plain && plain_fallback.is_none() {
                plain_fallback = Some(found);
            }
        }
    }

    let final_lyrics = if allow_plain { plain_fallback } else { None };
    let outcome = match final_lyrics.as_ref() {
        Some(l) if l.synced => "synced",
        Some(_) => "plain",
        None => "miss",
    };
    emit_lyrics_fetch_log(
        outcome,
        duration_secs,
        final_lyrics.as_ref(),
        started,
        cleaned_changed,
    );
    Ok(final_lyrics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_lrc_timestamps_and_tracks_active_window_progression() {
        let lrc = "\
[ar:Little Pond]\n\
[ti:Five Little Ducks]\n\
[00:05.50]Five little ducks went out one day\n\
[00:10.250]Over the hill and far away\n\
[00:15.00]Mother duck said quack quack quack\n\
[00:20.10]And only four little ducks came back\n";

        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].at_ms, 5_500);
        assert_eq!(lines[1].at_ms, 10_250);
        assert_eq!(lines[2].at_ms, 15_000);
        assert_eq!(lines[3].at_ms, 20_100);

        // Before first line
        let w0 = active_lyric_window(&lines, 2_000);
        assert_eq!(w0.prev_line, None);
        assert_eq!(w0.current_line, None);
        assert_eq!(w0.next_line.as_deref(), Some("Five little ducks went out one day"));
        assert_eq!(w0.next_line_2.as_deref(), Some("Over the hill and far away"));

        // Second line active
        let w1 = active_lyric_window(&lines, 12_000);
        assert_eq!(w1.prev_line.as_deref(), Some("Five little ducks went out one day"));
        assert_eq!(w1.current_line.as_deref(), Some("Over the hill and far away"));
        assert_eq!(w1.next_line.as_deref(), Some("Mother duck said quack quack quack"));
        assert_eq!(w1.next_line_2.as_deref(), Some("And only four little ducks came back"));

        // Final line active
        let w_end = active_lyric_window(&lines, 25_000);
        assert_eq!(w_end.prev_line.as_deref(), Some("Mother duck said quack quack quack"));
        assert_eq!(w_end.current_line.as_deref(), Some("And only four little ducks came back"));
        assert_eq!(w_end.next_line, None);
        assert_eq!(w_end.next_line_2, None);
    }

    #[tokio::test]
    async fn fetches_synced_plain_and_instrumental_cleanly_from_mock_lrclib() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("GET /api/get?") {
                        if first.contains("track_name=Synced") {
                            (
                                "200 OK",
                                json!({
                                    "instrumental": false,
                                    "syncedLyrics": "[00:01.00]Hello\n[00:04.50]World\n"
                                })
                                .to_string(),
                            )
                        } else if first.contains("track_name=Plain") {
                            (
                                "200 OK",
                                json!({
                                    "instrumental": false,
                                    "syncedLyrics": null,
                                    "plainLyrics": "Line one\nLine two\nLine three\n"
                                })
                                .to_string(),
                            )
                        } else if first.contains("track_name=Instrumental") {
                            ("200 OK", json!({ "instrumental": true }).to_string())
                        } else {
                            ("404 Not Found", "{}".to_string())
                        }
                    } else if first.starts_with("GET /api/search?") {
                        if first.contains("wings") || first.contains("Wings") {
                            (
                                "200 OK",
                                json!([
                                    {
                                        "artistName": "Other Band",
                                        "trackName": "Wings for Marie (Pt 1)",
                                        "duration": 371.0,
                                        "instrumental": false,
                                        "syncedLyrics": "[00:01.00]Wrong artist\n"
                                    },
                                    {
                                        "artistName": "TOOL",
                                        "trackName": "Wings for Marie (Pt 1)",
                                        "albumName": "10,000 Days",
                                        "duration": 120.0,
                                        "instrumental": false,
                                        "syncedLyrics": "[00:01.00]Wrong short edit\n"
                                    },
                                    {
                                        "artistName": "TOOL",
                                        "trackName": "Wings for Marie (Pt 1)",
                                        "albumName": "10,000 Days",
                                        "duration": 371.0,
                                        "instrumental": false,
                                        "syncedLyrics": "[00:12.00]You believed in movements none could see\n[00:24.50]What have I done to be a son to an angel\n"
                                    }
                                ])
                                .to_string(),
                            )
                        } else {
                            ("200 OK", "[]".to_string())
                        }
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");

        let synced = fetch_synced_lyrics(Some(&base), "Quack", "Synced")
            .await
            .unwrap()
            .unwrap();
        assert!(synced.synced);
        assert_eq!(synced.lines.len(), 2);
        assert_eq!(synced.lines[1].at_ms, 4_500);

        let plain = fetch_synced_lyrics(Some(&base), "Quack", "Plain")
            .await
            .unwrap()
            .unwrap();
        assert!(!plain.synced);
        assert!(plain.lines.is_empty());
        assert_eq!(
            plain.plain_text.as_deref(),
            Some("Line one\nLine two\nLine three")
        );
        // Unsynced plain lyrics NEVER synthesize fake scrolling windows.
        assert_eq!(active_lyric_window(&plain.lines, 0), LyricWindow::default());
        assert_eq!(
            active_lyric_window(&plain.lines, 4_500),
            LyricWindow::default()
        );
        let legacy_zero_lines = vec![
            LyricLine {
                at_ms: 0,
                text: "Line one".into(),
            },
            LyricLine {
                at_ms: 0,
                text: "Line two".into(),
            },
        ];
        assert_eq!(
            active_lyric_window(&legacy_zero_lines, 0),
            LyricWindow::default()
        );
        assert_eq!(
            active_lyric_window(&legacy_zero_lines, 8_000),
            LyricWindow::default()
        );

        // /api/get returns 404 for punctuation variant "Wings for Marie, Pt. 1" -> falls back to
        // /api/search, matches "Wings for Marie (Pt 1)" by TOOL with duration tolerance.
        let tool = fetch_synced_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "TOOL",
                title: "Wings for Marie, Pt. 1",
                album: Some("10,000 Days"),
                duration_secs: Some(372),
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert!(tool.synced);
        assert_eq!(tool.lines.len(), 2);
        assert_eq!(
            tool.lines[0].text,
            "You believed in movements none could see"
        );
        assert_eq!(tool.lines[1].at_ms, 24_500);

        // Plain lyrics with duration keep static plain_text with ZERO fake timestamps.
        let plain_dur = fetch_synced_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Quack",
                title: "Plain",
                album: None,
                duration_secs: Some(90),
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!plain_dur.synced);
        assert_eq!(plain_dur.duration_secs, Some(90));
        assert!(plain_dur.lines.is_empty());
        assert_eq!(
            plain_dur.plain_text.as_deref(),
            Some("Line one\nLine two\nLine three")
        );

        assert!(
            fetch_synced_lyrics(Some(&base), "Quack", "Instrumental")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fetch_synced_lyrics(Some(&base), "Quack", "Missing")
                .await
                .unwrap()
                .is_none()
        );
        // Offline / unreachable returns Ok(None) cleanly.
        assert!(
            fetch_synced_lyrics(Some("http://127.0.0.1:1"), "Quack", "Offline")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn strict_matching_rejects_substrings_and_duration_mismatches_and_matches_multi_artist() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Substring false positives must NEVER match.
        let one_false = vec![json!({
            "artistName": "Adele",
            "trackName": "Someone Like You",
            "duration": 285.0,
            "syncedLyrics": "[00:10.00]Never mind I'll find someone like you\n"
        })];
        assert!(
            select_best_search_match(
                &one_false,
                &LyricsQuery {
                    artist: "Adele",
                    title: "One",
                    album: None,
                    duration_secs: None,
                },
                false,
            )
            .is_none()
        );

        let air_false = vec![json!({
            "artistName": "Chairlift",
            "trackName": "Bruises",
            "duration": 240.0,
            "syncedLyrics": "[00:10.00]I tried to do handstands for you\n"
        })];
        assert!(
            select_best_search_match(
                &air_false,
                &LyricsQuery {
                    artist: "Air",
                    title: "Bruises",
                    album: None,
                    duration_secs: None,
                },
                false,
            )
            .is_none()
        );

        // 2. Duration mismatch > MAX_SYNCED_DURATION_DELTA_SECS (25s) rejected in /api/search.
        let wrong_dur = vec![json!({
            "artistName": "Artist A",
            "trackName": "Song X",
            "duration": 220.0,
            "syncedLyrics": "[00:05.00]Wrong cut\n"
        })];
        assert!(
            select_best_search_match(
                &wrong_dur,
                &LyricsQuery {
                    artist: "Artist A",
                    title: "Song X",
                    album: None,
                    duration_secs: Some(180),
                },
                false,
            )
            .is_none()
        );

        // 3. Multi-artist splitting matches primary artist cleanly across comma / & / feat.
        let multi_cand = vec![json!({
            "artistName": "Artist A",
            "trackName": "Collab Track",
            "duration": 210.0,
            "syncedLyrics": "[00:04.00]Matched primary\n"
        })];
        for multi_artist in [
            "Artist A, Artist B",
            "Artist A & Artist B",
            "Artist A feat. Artist B",
        ] {
            let matched = select_best_search_match(
                &multi_cand,
                &LyricsQuery {
                    artist: multi_artist,
                    title: "Collab Track",
                    album: None,
                    duration_secs: Some(212),
                },
                false,
            )
            .expect("multi-artist should match primary artist");
            assert!(matched.synced);
            assert_eq!(matched.duration_secs, Some(210));
            assert_eq!(matched.lines[0].text, "Matched primary");
        }

        // 4. Mock server verifying /api/get duration rejection (> 25s), strict lookup skipping
        //    plainLyrics while fetch_best_lyrics_for preserves static plain_text, and multi-artist
        //    primary fallback.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("GET /api/get?") {
                        if first.contains("track_name=BadDuration") {
                            // /api/get returns wrong duration (120s vs wanted 240s) -> must be rejected!
                            (
                                "200 OK",
                                json!({
                                    "duration": 120.0,
                                    "syncedLyrics": "[00:01.00]Wrong cut from get\n"
                                })
                                .to_string(),
                            )
                        } else if first.contains("track_name=PlainOnly") {
                            (
                                "200 OK",
                                json!({
                                    "duration": 180.0,
                                    "syncedLyrics": null,
                                    "plainLyrics": "Should not appear in strict mode\n"
                                })
                                .to_string(),
                            )
                        } else if first.contains("artist_name=Artist+A&")
                            && first.contains("track_name=Collab")
                        {
                            (
                                "200 OK",
                                json!({
                                    "duration": 215.0,
                                    "syncedLyrics": "[00:08.00]Primary artist match\n"
                                })
                                .to_string(),
                            )
                        } else {
                            ("404 Not Found", "{}".to_string())
                        }
                    } else if first.starts_with("GET /api/search?")
                        && first.contains("BadDuration")
                    {
                        (
                            "200 OK",
                            json!([
                                {
                                    "artistName": "Band",
                                    "trackName": "BadDuration",
                                    "duration": 120.0,
                                    "syncedLyrics": "[00:01.00]Still wrong\n"
                                },
                                {
                                    "artistName": "Band",
                                    "trackName": "BadDuration",
                                    "duration": 238.0,
                                    "syncedLyrics": "[00:09.00]Exact cut\n"
                                }
                            ])
                            .to_string(),
                        )
                    } else {
                        ("200 OK", "[]".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");

        // /api/get returned duration 120s for want 240s -> rejected -> fell back to /api/search 238s!
        let dur_res = fetch_strict_synced_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Band",
                title: "BadDuration",
                album: None,
                duration_secs: Some(240),
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(dur_res.duration_secs, Some(238));
        assert_eq!(dur_res.lines[0].text, "Exact cut");

        // Strict lookup never emits plainLyrics.
        assert!(
            fetch_strict_synced_lyrics_for(
                Some(&base),
                &LyricsQuery {
                    artist: "Band",
                    title: "PlainOnly",
                    album: None,
                    duration_secs: Some(180),
                },
            )
            .await
            .unwrap()
            .is_none()
        );

        // Best lookup falls back cleanly to static plain_text with zero fake timestamps.
        let best_plain = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Band",
                title: "PlainOnly",
                album: None,
                duration_secs: Some(180),
            },
        )
        .await
        .unwrap()
        .expect("best lookup should return static plain lyrics");
        assert!(!best_plain.synced);
        assert!(best_plain.lines.is_empty());
        assert_eq!(
            best_plain.plain_text.as_deref(),
            Some("Should not appear in strict mode")
        );

        // Multi-artist query matches primary artist in LRCLIB.
        let multi = fetch_strict_synced_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Artist A, Artist B",
                title: "Collab",
                album: None,
                duration_secs: Some(215),
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert!(multi.synced);
        assert_eq!(multi.duration_secs, Some(215));
        assert_eq!(multi.lines[0].text, "Primary artist match");
    }

    #[test]
    fn clean_youtube_track_metadata_normalizes_kitchen_tracks_and_multilingual_titles() {
        // 1. Kitchen track #1: Raffi
        assert_eq!(
            clean_youtube_track_metadata("Raffi - Down By The Bay (Official Audio)", "Raffi"),
            ("Down By The Bay".into(), "Raffi".into())
        );

        // 2. Kitchen track #2: CoComelon
        assert_eq!(
            clean_youtube_track_metadata(
                "Wheels on the Bus | @CoComelon Nursery Rhymes & Kids Songs",
                "Cocomelon - Nursery Rhymes"
            ),
            ("Wheels on the Bus".into(), "Cocomelon".into())
        );

        // 3. Kitchen track #3: BusSongs generic channel + bullet promo tails
        let (title3, artist3) = clean_youtube_track_metadata(
            "Five Little Monkeys Jumping on the Bed • Nursery Rhymes Song with Lyrics • Cartoon Kids Songs",
            "Kids' Songs, from BusSongs.com",
        );
        assert_eq!(title3, "Five Little Monkeys Jumping on the Bed");
        assert_eq!(artist3, "Kids' Songs");
        assert!(is_generic_or_noisy_artist(&artist3));

        // 4. Kitchen track #4: Imogen Heap
        assert_eq!(
            clean_youtube_track_metadata(
                "Imogen Heap - The Happy Song (Official Music Video)",
                "Imogen Heap"
            ),
            ("The Happy Song".into(), "Imogen Heap".into())
        );

        // 5. Hebrew YouTube title (matching artist, official channel suffix, and generic/empty artist)
        assert_eq!(
            clean_youtube_track_metadata("עומר אדם - תל אביב (קליפ רשמי)", "עומר אדם"),
            ("תל אביב".into(), "עומר אדם".into())
        );
        assert_eq!(
            clean_youtube_track_metadata(
                "עומר אדם - תל אביב (קליפ רשמי)",
                "עומר אדם - הערוץ הרשמי"
            ),
            ("תל אביב".into(), "עומר אדם".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("עומר אדם - תל אביב (קליפ רשמי)", ""),
            ("תל אביב".into(), "עומר אדם".into())
        );

        // 6. Russian YouTube title (exact, Topic uppercase channel, and Various Artists split)
        assert_eq!(
            clean_youtube_track_metadata("Кино - Группа крови (Official Audio)", "Кино"),
            ("Группа крови".into(), "Кино".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("Кино - Группа крови (Official Audio)", "КИНО - Topic"),
            ("Группа крови".into(), "КИНО".into())
        );
        assert_eq!(
            clean_youtube_track_metadata(
                "Кино - Группа крови (Official Audio)",
                "Various Artists"
            ),
            ("Группа крови".into(), "Кино".into())
        );

        // 7. Extra YouTube channel/bracket tags & meaningful parenthetical preservation
        assert_eq!(
            clean_youtube_track_metadata("[MV] IU - Blueming [Official Video] (4K)", "1theK"),
            ("Blueming".into(), "IU".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("Hello (Live) [HD] (HQ)", "AdeleVEVO"),
            ("Hello".into(), "Adele".into())
        );
        assert_eq!(
            clean_youtube_track_metadata(
                "Track Name (Visualizer) (Full Song) (With Lyrics)",
                "Artist @handle Official"
            ),
            ("Track Name".into(), "Artist".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("Wings for Marie (Pt 1) (Official Audio)", "TOOL"),
            ("Wings for Marie (Pt 1)".into(), "TOOL".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("Raffi - Live Your Life (Official Audio)", "Raffi"),
            ("Live Your Life".into(), "Raffi".into())
        );
    }

    #[test]
    fn lrclib_duration_tolerance_clustering_and_zero_fake_timing_plain_fallback() {
        // 1. 22s duration delta (CoComelon 229s YouTube vs 207s LRCLIB synced LRC) matches!
        let cocomelon_207 = vec![json!({
            "artistName": "Cocomelon",
            "trackName": "Wheels on the Bus",
            "duration": 207.0,
            "syncedLyrics": "[00:05.00]The wheels on the bus go round and round\n[00:10.00]Round and round, round and round\n[00:15.00]All through the town\n"
        })];
        let matched = select_best_search_match(
            &cocomelon_207,
            &LyricsQuery {
                artist: "Cocomelon",
                title: "Wheels on the Bus",
                album: None,
                duration_secs: Some(229),
            },
            true,
        )
        .expect("22s delta within 25s tolerance must match synced LRC");
        assert!(matched.synced);
        assert_eq!(matched.duration_secs, Some(207));
        assert_eq!(
            matched.lines[0].text,
            "The wheels on the bus go round and round"
        );

        // 2. Duration tier ranking: <= 5s beats <= 10s beats <= 25s, and fingerprint clustering
        //    prefers synced LRC with tightest duration delta over plain duplicates.
        let clustered = vec![
            json!({
                "artistName": "Cocomelon",
                "trackName": "Wheels on the Bus",
                "duration": 229.0,
                "syncedLyrics": null,
                "plainLyrics": "The wheels on the bus go round and round\nRound and round, round and round\nAll through the town\n"
            }),
            json!({
                "artistName": "Cocomelon",
                "trackName": "Wheels on the Bus",
                "duration": 207.0,
                "syncedLyrics": "[00:05.00]The wheels on the bus go round and round\n[00:10.00]Round and round, round and round\n[00:15.00]All through the town\n"
            }),
            json!({
                "artistName": "Cocomelon",
                "trackName": "Wheels on the Bus",
                "duration": 220.0,
                "syncedLyrics": "[00:04.50]The wheels on the bus go round and round\n[00:09.50]Round and round, round and round\n[00:14.50]All through the town\n"
            }),
            json!({
                "artistName": "Cocomelon",
                "trackName": "Wheels on the Bus",
                "duration": 227.0,
                "syncedLyrics": "[00:04.00]The wheels on the bus go round and round\n[00:09.00]Round and round, round and round\n[00:14.00]All through the town\n"
            }),
        ];
        let tightest = select_best_search_match(
            &clustered,
            &LyricsQuery {
                artist: "Cocomelon",
                title: "Wheels on the Bus",
                album: None,
                duration_secs: Some(229),
            },
            true,
        )
        .expect("clustered search should pick tightest synced candidate");
        assert!(tightest.synced);
        assert_eq!(tightest.duration_secs, Some(227));
        assert_eq!(tightest.lines[0].at_ms, 4_000);

        // Without the 227s candidate, 220s (<= 10s) still beats 207s (<= 25s).
        let mid_tier = select_best_search_match(
            &clustered[..3],
            &LyricsQuery {
                artist: "Cocomelon",
                title: "Wheels on the Bus",
                album: None,
                duration_secs: Some(229),
            },
            true,
        )
        .expect("<= 10s candidate should beat <= 25s candidate");
        assert!(mid_tier.synced);
        assert_eq!(mid_tier.duration_secs, Some(220));

        // 3. build_plain_lyrics produces static plain_text with ZERO fake timestamps and
        //    active_lyric_window NEVER steps across playback time.
        let plain = build_plain_lyrics("Verse one\n\nVerse two\nVerse three\n", Some(180))
            .expect("plain lyrics should build");
        assert!(!plain.synced);
        assert!(plain.lines.is_empty());
        assert_eq!(
            plain.plain_text.as_deref(),
            Some("Verse one\nVerse two\nVerse three")
        );
        for pos in [0_u64, 4_000, 12_000, 60_000] {
            assert_eq!(active_lyric_window(&plain.lines, pos), LyricWindow::default());
        }
    }

    #[tokio::test]
    async fn fetch_best_lyrics_cleans_youtube_queries_and_falls_back_to_title_only() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("GET /api/get?") {
                        if first.contains("artist_name=Raffi")
                            && first.contains("track_name=Down+By+The+Bay")
                        {
                            (
                                "200 OK",
                                json!({
                                    "duration": 145.0,
                                    "syncedLyrics": "[00:06.00]Down by the bay\n[00:09.00]Where the watermelons grow\n"
                                })
                                .to_string(),
                            )
                        } else {
                            ("404 Not Found", "{}".to_string())
                        }
                    } else if first.starts_with("GET /api/search?") {
                        if first.contains("artist_name=Cocomelon")
                            && first.contains("track_name=Wheels+on+the+Bus")
                        {
                            (
                                "200 OK",
                                json!([
                                    {
                                        "artistName": "Cocomelon",
                                        "trackName": "Wheels on the Bus",
                                        "duration": 207.0,
                                        "syncedLyrics": "[00:05.00]The wheels on the bus go round and round\n[00:10.00]Round and round\n"
                                    }
                                ])
                                .to_string(),
                            )
                        } else if !first.contains("artist_name=")
                            && first.contains("track_name=Five+Little+Monkeys+Jumping+on+the+Bed")
                        {
                            (
                                "200 OK",
                                json!([
                                    {
                                        "artistName": "Super Simple Songs",
                                        "trackName": "Five Little Monkeys Jumping on the Bed",
                                        "duration": 132.0,
                                        "syncedLyrics": null,
                                        "plainLyrics": "Five little monkeys jumping on the bed\nOne fell off and bumped his head\n"
                                    }
                                ])
                                .to_string(),
                            )
                        } else {
                            ("200 OK", "[]".to_string())
                        }
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");

        // 1. Noisy Raffi YouTube title hits cleaned /api/get directly.
        let raffi = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Raffi",
                title: "Raffi - Down By The Bay (Official Audio)",
                album: None,
                duration_secs: Some(146),
            },
        )
        .await
        .unwrap()
        .expect("cleaned Raffi query should hit /api/get");
        assert!(raffi.synced);
        assert_eq!(raffi.lines[0].text, "Down by the bay");

        // 2. CoComelon 229s YouTube video matches 207s LRCLIB synced LRC via cleaned /api/search.
        let coco = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Cocomelon - Nursery Rhymes",
                title: "Wheels on the Bus | @CoComelon Nursery Rhymes & Kids Songs",
                album: None,
                duration_secs: Some(229),
            },
        )
        .await
        .unwrap()
        .expect("cleaned CoComelon query should match 207s LRC");
        assert!(coco.synced);
        assert_eq!(coco.duration_secs, Some(207));

        // 3. Generic channel artist falls back to title-only /api/search -> static plain lyrics.
        let monkeys = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Kids' Songs, from BusSongs.com",
                title: "Five Little Monkeys Jumping on the Bed • Nursery Rhymes Song with Lyrics • Cartoon Kids Songs",
                album: None,
                duration_secs: Some(135),
            },
        )
        .await
        .unwrap()
        .expect("generic artist should fall back to title-only plain lyrics");
        assert!(!monkeys.synced);
        assert!(monkeys.lines.is_empty());
        assert_eq!(
            monkeys.plain_text.as_deref(),
            Some("Five little monkeys jumping on the bed\nOne fell off and bumped his head")
        );
    }

    #[test]
    fn clean_youtube_track_metadata_strips_non_variant_parentheticals_and_keeps_version_tags() {
        for (raw_title, expected) in [
            ("How Far I'll Go (From \"Moana\")", "How Far I'll Go"),
            (
                "We Don't Talk About Bruno (From the Motion Picture \"Encanto\")",
                "We Don't Talk About Bruno",
            ),
            ("לעזוב (מתוך \"לשבור את הקרח\")", "לעזוב"),
            ("Ничего на свете лучше нету (Из м/ф \"Бременские музыканты\")", "Ничего на свете лучше нету"),
            ("Skyfall (Original Soundtrack)", "Skyfall"),
            ("Main Theme (OST)", "Main Theme"),
            ("Dawn (Official Soundtrack)", "Dawn"),
            ("Adventure (Theme Song)", "Adventure"),
            ("Lantern (2021)", "Lantern"),
            ("Lantern (1998)", "Lantern"),
        ] {
            let (clean, _) = clean_youtube_track_metadata(raw_title, "Artist");
            assert_eq!(clean, expected, "{raw_title}");
        }

        // Version/variant parentheticals must NEVER be stripped.
        for preserved in [
            "Lantern (Cover)",
            "Lantern (Remix)",
            "Lantern (Karaoke)",
            "Lantern (Acoustic)",
            "Lantern (Instrumental)",
            "Lantern (Sped Up)",
            "Lantern (Slowed)",
            "How Far I'll Go (From \"Moana\" Remix)",
            "Main Theme (OST Karaoke)",
            "Lantern (2021 Acoustic)",
        ] {
            let (clean, _) = clean_youtube_track_metadata(preserved, "Artist");
            assert_eq!(clean, preserved, "{preserved}");
        }
    }

    #[test]
    fn hebrew_nikud_geresh_gershayim_and_maqqef_normalize_without_splitting_words() {
        assert_eq!(normalize_lyrics_text("שָׁלוֹם"), "שלום");
        assert_eq!(normalize_lyrics_text("שָׁלוֹם עֲלֵיכֶם"), "שלום עליכם");
        assert_eq!(normalize_lyrics_text("בּוֹקֶר־טוֹב"), "בוקר טוב");
        assert_eq!(normalize_lyrics_text("ד״ר דוליטל"), "דר דוליטל");
        assert_eq!(normalize_lyrics_text("צ׳יטה"), "ציטה");
        assert_eq!(normalize_lyrics_text("ג'ירפה"), "גירפה");
        assert_eq!(normalize_lyrics_text("Cafe\u{0301}"), "cafe");
        assert_eq!(
            clean_youtube_track_metadata("שָׁלוֹם עֲלֵיכֶם (שִׁירֵי יְלָדִים)", "הופ! ילדות ישראלית")
                .0,
            "שלום עליכם"
        );
    }

    #[test]
    fn duration_mismatch_falls_back_to_plain_lyrics_while_preferring_synced_within_tolerance() {
        let mismatched = vec![json!({
            "artistName": "Super Simple Songs",
            "trackName": "Twinkle Twinkle Little Star",
            "duration": 150.0,
            "syncedLyrics": "[00:05.00]Twinkle twinkle little star\n[00:10.00]How I wonder what you are\n",
            "plainLyrics": "Twinkle twinkle little star\nHow I wonder what you are\n"
        })];
        // Strict synced mode still rejects > 25s delta.
        assert!(
            select_best_search_match(
                &mismatched,
                &LyricsQuery {
                    artist: "Super Simple Songs",
                    title: "Twinkle Twinkle Little Star",
                    album: None,
                    duration_secs: Some(215),
                },
                false,
            )
            .is_none()
        );
        // Best/plain-allowed mode falls back cleanly to static plainLyrics (zero fake timestamps).
        let plain_fb = select_best_search_match(
            &mismatched,
            &LyricsQuery {
                artist: "Super Simple Songs",
                title: "Twinkle Twinkle Little Star",
                album: None,
                duration_secs: Some(215),
            },
            true,
        )
        .expect("duration-mismatched candidate should fall back to plainLyrics");
        assert!(!plain_fb.synced);
        assert!(plain_fb.lines.is_empty());
        assert_eq!(
            plain_fb.plain_text.as_deref(),
            Some("Twinkle twinkle little star\nHow I wonder what you are")
        );

        // When a synced candidate within 25s also exists, synced still beats plain fallback.
        let mixed = vec![
            mismatched[0].clone(),
            json!({
                "artistName": "Super Simple Songs",
                "trackName": "Twinkle Twinkle Little Star",
                "duration": 205.0,
                "syncedLyrics": "[00:08.00]Twinkle twinkle little star\n[00:14.00]How I wonder what you are\n"
            }),
        ];
        let synced_win = select_best_search_match(
            &mixed,
            &LyricsQuery {
                artist: "Super Simple Songs",
                title: "Twinkle Twinkle Little Star",
                album: None,
                duration_secs: Some(215),
            },
            true,
        )
        .expect("within-tolerance synced candidate should win");
        assert!(synced_win.synced);
        assert_eq!(synced_win.duration_secs, Some(205));
    }

    #[test]
    fn hebrew_rtl_title_artist_order_collab_delimiters_and_kids_noise_stripping() {
        // Hebrew RTL "Title - Artist" matching channel name on the right.
        assert_eq!(
            clean_youtube_track_metadata(
                "תל אביב - עומר אדם (קליפ רשמי)",
                "עומר אדם - הערוץ הרשמי"
            ),
            ("תל אביב".into(), "עומר אדם".into())
        );

        // Kids & Hebrew/Russian noise suffixes & bracket tags stripped cleanly.
        let (he_title, he_artist) = clean_youtube_track_metadata(
            "האוטו שלנו (שירי ילדים) - לפעוטות",
            "הופ! ילדות ישראלית",
        );
        assert_eq!(he_title, "האוטו שלנו");
        assert!(is_generic_or_noisy_artist(&he_artist));

        let (en_title, en_artist) = clean_youtube_track_metadata(
            "Baby Shark (Sing Along) - Songs for Kids",
            "Pinkfong",
        );
        assert_eq!(en_title, "Baby Shark");
        assert!(is_generic_or_noisy_artist(&en_artist));

        let (ru_title, ru_artist) = clean_youtube_track_metadata(
            "Синий трактор (Детские песни)",
            "Детские песни",
        );
        assert_eq!(ru_title, "Синий трактор");
        assert!(is_generic_or_noisy_artist(&ru_artist));

        for generic in [
            "Super Simple Songs",
            "Pinkfong",
            "CoComelon",
            "Little Baby Bum",
            "BabyBus",
            "Bounce Patrol",
            "The Kiboomers",
            "הופ! ילדות ישראלית",
            "הופ",
            "בייבי",
            "כאן חינוכית",
            "מיכל הקטנה",
            "שירי ילדים",
            "ילדות ישראלית",
            "לילדים",
            "לפעוטות",
        ] {
            assert!(
                is_generic_or_noisy_artist(generic),
                "expected '{generic}' to be recognized as generic/kids compilation artist"
            );
        }

        // Hebrew / Russian / x collaboration delimiters in split_raw_artists.
        assert_eq!(
            split_raw_artists("עומר אדם מארח את נועה קירל"),
            vec!["עומר אדם", "נועה קירל"]
        );
        assert_eq!(
            split_raw_artists("עדן בן זקן מארחת את סטטיק"),
            vec!["עדן בן זקן", "סטטיק"]
        );
        assert_eq!(
            split_raw_artists("אריק איינשטיין עם יוני רכטר"),
            vec!["אריק איינשטיין", "יוני רכטר"]
        );
        assert_eq!(
            split_raw_artists("סטטיק ובן אל"),
            vec!["סטטיק", "בן אל"]
        );
        assert_eq!(
            split_raw_artists("Artist A x Artist B"),
            vec!["Artist A", "Artist B"]
        );
        assert_eq!(
            split_raw_artists("Кино и ДДТ"),
            vec!["Кино", "ДДТ"]
        );
    }

    #[test]
    fn leading_article_tolerance_and_script_preference_with_negative_controls() {
        // "The Wheels on the Bus" matches "Wheels on the Bus".
        let bus = vec![json!({
            "artistName": "Cocomelon",
            "trackName": "Wheels on the Bus",
            "duration": 200.0,
            "syncedLyrics": "[00:05.00]The wheels on the bus go round and round\n"
        })];
        let matched = select_best_search_match(
            &bus,
            &LyricsQuery {
                artist: "Cocomelon",
                title: "The Wheels on the Bus",
                album: None,
                duration_secs: Some(200),
            },
            true,
        )
        .expect("leading 'The' should match title without 'The'");
        assert!(matched.synced);

        // Hebrew prefix "ה" tolerance: "הגלגלים באוטובוס" matches "גלגלים באוטובוס".
        let he_bus = vec![json!({
            "artistName": "שירי ילדים",
            "trackName": "גלגלים באוטובוס",
            "duration": 140.0,
            "plainLyrics": "הגלגלים באוטובוס מסתובבים\n"
        })];
        let he_matched = select_best_search_match_inner(
            &he_bus,
            &LyricsQuery {
                artist: "",
                title: "הגלגלים באוטובוס",
                album: None,
                duration_secs: Some(140),
            },
            true,
            false,
        )
        .expect("Hebrew leading ה should match cleanly");
        assert!(
            he_matched
                .plain_text
                .as_deref()
                .unwrap()
                .contains("הגלגלים")
        );

        // Script preference: Hebrew title prefers Hebrew lyrics over English translation.
        let multi_script = vec![
            json!({
                "artistName": "Unknown",
                "trackName": "האוטו שלנו",
                "duration": 90.0,
                "plainLyrics": "Our car is big and green\nOur car drives far away\n"
            }),
            json!({
                "artistName": "Unknown",
                "trackName": "האוטו שלנו",
                "duration": 90.0,
                "plainLyrics": "האוטו שלנו גדול וירוק\nהאוטו שלנו נוסע רחוק\n"
            }),
        ];
        let picked = select_best_search_match_inner(
            &multi_script,
            &LyricsQuery {
                artist: "",
                title: "האוטו שלנו",
                album: None,
                duration_secs: Some(90),
            },
            true,
            false,
        )
        .expect("script preference should select Hebrew lyrics");
        assert!(
            picked
                .plain_text
                .as_deref()
                .unwrap()
                .contains("גדול וירוק")
        );

        // Negative controls: unrelated/short songs must still be rejected.
        let wrong_song = vec![json!({
            "artistName": "Adele",
            "trackName": "Someone Like You",
            "duration": 285.0,
            "syncedLyrics": "[00:10.00]Never mind\n"
        })];
        assert!(
            select_best_search_match_inner(
                &wrong_song,
                &LyricsQuery {
                    artist: "Adele",
                    title: "The One",
                    album: None,
                    duration_secs: Some(285),
                },
                true,
                false,
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn fetch_best_lyrics_handles_empty_artist_rtl_swap_and_non_generic_title_only_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("GET /api/get?") {
                        // Percent-encoded Hebrew "עומר אדם" + "תל אביב" in RTL swapped order:
                        if first.contains("artist_name=%D7%A2%D7%95%D7%9E%D7%A8+%D7%90%D7%93%D7%9D")
                            && first.contains("track_name=%D7%AA%D7%9C+%D7%90%D7%91%D7%99%D7%91")
                        {
                            (
                                "200 OK",
                                json!({
                                    "duration": 210.0,
                                    "syncedLyrics": "[00:05.00]תל אביב יא חביבי תל אביב\n"
                                })
                                .to_string(),
                            )
                        } else if first.contains("track_name=LongOutroSong") {
                            (
                                "200 OK",
                                json!({
                                    "duration": 120.0,
                                    "syncedLyrics": "[00:03.00]Short album cut\n",
                                    "plainLyrics": "Short album cut\nSecond line\n"
                                })
                                .to_string(),
                            )
                        } else {
                            ("404 Not Found", "{}".to_string())
                        }
                    } else if first.starts_with("GET /api/search?") {
                        if !first.contains("artist_name=")
                            && first.contains("track_name=The+Wheels+on+the+Bus")
                        {
                            (
                                "200 OK",
                                json!([
                                    {
                                        "artistName": "Cocomelon",
                                        "trackName": "Wheels on the Bus",
                                        "duration": 200.0,
                                        "syncedLyrics": "[00:04.00]The wheels on the bus go round and round\n"
                                    }
                                ])
                                .to_string(),
                            )
                        } else if !first.contains("artist_name=")
                            && first.contains("track_name=Down+By+The+Bay")
                        {
                            (
                                "200 OK",
                                json!([
                                    {
                                        "artistName": "Raffi",
                                        "trackName": "Down By The Bay",
                                        "duration": 145.0,
                                        "syncedLyrics": "[00:06.00]Down by the bay\n"
                                    }
                                ])
                                .to_string(),
                            )
                        } else {
                            ("200 OK", "[]".to_string())
                        }
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");

        // 1. Empty artist is NOT rejected as invalid_query: title-only search matches with
        //    leading-article tolerance ("The Wheels on the Bus" -> "Wheels on the Bus").
        let empty_artist = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "",
                title: "The Wheels on the Bus",
                album: None,
                duration_secs: Some(200),
            },
        )
        .await
        .unwrap()
        .expect("empty artist with non-empty title must find lyrics via title-only search");
        assert!(empty_artist.synced);
        assert_eq!(
            empty_artist.lines[0].text,
            "The wheels on the bus go round and round"
        );

        // 2. Hebrew RTL "Title - Artist" with empty artist swaps and matches /api/get!
        let rtl_hit = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "",
                title: "תל אביב - עומר אדם (קליפ רשמי)",
                album: None,
                duration_secs: Some(210),
            },
        )
        .await
        .unwrap()
        .expect("Hebrew RTL Title - Artist should hit via swapped lookup");
        assert!(rtl_hit.synced);
        assert_eq!(rtl_hit.lines[0].text, "תל אביב יא חביבי תל אביב");

        // 3. Non-generic cover channel falls back safely to title-only search when strict
        //    artist search yields zero candidates.
        let cover_hit = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Kitchen Reupload Channel",
                title: "Down By The Bay",
                album: None,
                duration_secs: Some(145),
            },
        )
        .await
        .unwrap()
        .expect("non-generic artist with zero strict matches should hit safe title-only fallback");
        assert!(cover_hit.synced);
        assert_eq!(cover_hit.lines[0].text, "Down by the bay");

        // 4. Duration mismatch (> 25s) on /api/get falls back to plainLyrics instead of None.
        let plain_outro = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Band",
                title: "LongOutroSong",
                album: None,
                duration_secs: Some(200),
            },
        )
        .await
        .unwrap()
        .expect("duration mismatch > 25s must fall back to static plainLyrics");
        assert!(!plain_outro.synced);
        assert!(plain_outro.lines.is_empty());
        assert_eq!(
            plain_outro.plain_text.as_deref(),
            Some("Short album cut\nSecond line")
        );

        // 5. Negative control: completely unrelated title still returns None cleanly.
        assert!(
            fetch_best_lyrics_for(
                Some(&base),
                &LyricsQuery {
                    artist: "Kitchen Reupload Channel",
                    title: "Nonexistent Mystery Tune",
                    album: None,
                    duration_secs: Some(180),
                },
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn known_artist_q_fallback_enforces_duration_and_synced_guard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    // Answer ONLY the `q=` title-only search path, leaving `/api/get` and
                    // `track_name=` empty to verify the second query enforces the same guard.
                    let (status, body) = if path.starts_with("/api/search?")
                        && path.contains("q=without+you")
                    {
                        (
                            "200 OK",
                            r#"[
                                {
                                    "trackName": "Without You",
                                    "artistName": "Other Artist Plain",
                                    "duration": 200,
                                    "plainLyrics": "Wrong song plain lyrics\nSecond line"
                                },
                                {
                                    "trackName": "Without You",
                                    "artistName": "Other Artist Far Duration",
                                    "duration": 218,
                                    "syncedLyrics": "[00:05.00] Wrong duration synced"
                                }
                            ]"#,
                        )
                    } else if path.starts_with("/api/search?")
                        && path.contains("q=exact+match+song")
                    {
                        (
                            "200 OK",
                            r#"[
                                {
                                    "trackName": "Exact Match Song",
                                    "artistName": "Cover Alias",
                                    "duration": 202,
                                    "syncedLyrics": "[00:04.00] Right synced verse"
                                }
                            ]"#,
                        )
                    } else if path.starts_with("/api/search") {
                        ("200 OK", "[]")
                    } else {
                        ("404 Not Found", "{}")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");

        // Negative control: known non-generic artist with capitalized title hits `q=without you`,
        // but both plain lyrics and >5 s duration-mismatched synced lyrics MUST be rejected.
        let rejected = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Unlisted Indie Duo",
                title: "Without You",
                album: None,
                duration_secs: Some(200),
            },
        )
        .await
        .unwrap();
        assert!(
            rejected.is_none(),
            "q= fallback for known artist must reject plain and >5s mismatched lyrics, got {rejected:?}"
        );

        // Positive control: synced match within <=5 s via `q=` still succeeds.
        let accepted = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist: "Unlisted Indie Duo",
                title: "Exact Match Song",
                album: None,
                duration_secs: Some(200),
            },
        )
        .await
        .unwrap()
        .expect("synced q= fallback within 5s must succeed");
        assert!(accepted.synced);
        assert_eq!(accepted.lines[0].text, "Right synced verse");
    }

    #[test]
    fn clean_youtube_metadata_preserves_named_kids_brands_and_strips_ddex_dash_tails() {
        // 1. Named kids performers/brands must NOT split `"Song Title - Subtitle"` into
        // `(artist = "Song Title", title = "Subtitle")`, while remaining recognized by
        // `is_generic_or_noisy_artist` for LRCLIB fallback.
        for (raw_title, raw_artist, expected_title, expected_artist) in [
            (
                "Baby Shark - Dance Party",
                "Pinkfong",
                "Baby Shark - Dance Party",
                "Pinkfong",
            ),
            (
                "Wheels on the Bus - Part 2",
                "Super Simple Songs",
                "Wheels on the Bus - Part 2",
                "Super Simple Songs",
            ),
            (
                "Five Little Ducks - Single Version",
                "CoComelon",
                "Five Little Ducks",
                "CoComelon",
            ),
            (
                "האוטו שלנו - מתוך התוכנית",
                "הופ! ילדות ישראלית",
                "האוטו שלנו",
                "הופ! ילדות ישראלית",
            ),
            (
                "מיכל הקטנה - השיר שלנו - מתוך ההצגה",
                "מיכל הקטנה",
                "השיר שלנו",
                "מיכל הקטנה",
            ),
            (
                "По полям - Из м/ф \"Синий трактор\"",
                "Синий трактор",
                "По полям",
                "Синий трактор",
            ),
        ] {
            let (title, artist) = clean_youtube_track_metadata(raw_title, raw_artist);
            assert_eq!(title, expected_title, "title: {raw_title} / {raw_artist}");
            assert_eq!(artist, expected_artist, "artist: {raw_title} / {raw_artist}");
            assert!(is_generic_or_noisy_artist(&artist));
        }

        // 2. Upload-aggregator channels still split `"Artist - Title"` cleanly.
        assert_eq!(
            clean_youtube_track_metadata("Кино - Группа крови - 2024", "Various Artists"),
            ("Группа крови".into(), "Кино".into())
        );
        assert_eq!(
            clean_youtube_track_metadata("Mira Vale - Lantern - From \"Starlight\"", "YouTube Music"),
            ("Lantern".into(), "Mira Vale".into())
        );

        // 3. DDEX `" - "` soundtrack/edition/year tails mirror `is_bracket_noise_tag`, while
        // recording variants (karaoke, remix, cover, acoustic, instrumental) are never stripped.
        for (raw_title, expected) in [
            ("How Far I'll Go - From \"Moana\"", "How Far I'll Go"),
            (
                "We Don't Talk About Bruno - From the Motion Picture \"Encanto\"",
                "We Don't Talk About Bruno",
            ),
            ("לעזוב - מתוך \"לשבור את הקרח\"", "לעזוב"),
            ("Skyfall - Original Soundtrack", "Skyfall"),
            ("Main Theme - OST", "Main Theme"),
            ("Adventure - Theme Song", "Adventure"),
            ("Lantern - Single Version", "Lantern"),
            ("Lantern - Album Version", "Lantern"),
            ("Lantern - Bonus Track", "Lantern"),
            ("Lantern - 2024", "Lantern"),
        ] {
            let (clean, _) = clean_youtube_track_metadata(raw_title, "Artist");
            assert_eq!(clean, expected, "{raw_title}");
        }

        for preserved in [
            "How Far I'll Go - From \"Moana\" Remix",
            "Lantern - Karaoke Version",
            "Lantern - Acoustic Version",
            "Lantern - 2024 Cover",
            "Main Theme - OST Instrumental",
        ] {
            let (clean, _) = clean_youtube_track_metadata(preserved, "Artist");
            assert_eq!(clean, preserved, "must preserve variant: {preserved}");
        }
    }
}
