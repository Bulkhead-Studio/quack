// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Rank explicit playback candidates after provider and policy filtering.
//! A title and artist must agree independently. Album metadata may flag a
//! different recording, but cannot supply words missing from either field.

use std::cmp::Reverse;

use super::{MusicProviderKind, MusicTrack, is_valid_youtube_video_id, is_youtube_provider};
use crate::lyrics::{clean_youtube_track_metadata, normalize_lyrics_text};

#[derive(Clone, Copy)]
pub(super) enum Source {
    Catalog,
    Songs,
    Prefetch,
    Memory,
    Pinned,
}

pub(super) fn search_limit(kind: MusicProviderKind) -> usize {
    // WEB_REMIX general and song-index responses can place direct hits and
    // fallback album tracks across up to 20 rows before selection filtering.
    match kind {
        MusicProviderKind::YouTubeMusic => 20,
        _ => 5,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Broad,
    Alternate,
    ArtistPhrase,
    TitlePhrase,
    Artist,
    Title,
    RepeatedTitle,
    EmbeddedCredits,
    TitleAndArtist,
    StudioPair,
    ExactPair,
    SeparatedPair,
    Identifier,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TitleAgreement {
    Plural,
    Normalized,
    Exact,
}

pub(super) fn words(raw: &str) -> Vec<String> {
    use icu_normalizer::properties::{CanonicalDecomposition, Decomposed};
    let fold = CanonicalDecomposition::new();
    // Fold accents only on Latin bases. A blanket NFD strip also changes й to и.
    let mut text: String = raw
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| {
            if !c.is_ascii()
                && let Decomposed::Expansion(base, _) = fold.decompose(c)
                && base.is_ascii_alphabetic()
            {
                base
            } else {
                c
            }
        })
        .collect();
    for phrase in [
        "בהופעה חיה",
        "הופעה חיה",
        "живое исполнение",
        "живого исполнения",
        "живой звук",
    ] {
        text = text.replace(phrase, "live");
    }
    // Keep short words and repetitions. A Hebrew vowel point or a geresh inside
    // a name is not a word boundary, and Russian catalogues often omit the ё dots.
    text.retain(|c| {
        !matches!(
            c,
            '\'' | '’' | '׳' | '״' | '"' | '\u{0300}'..='\u{036f}' | '\u{0591}'..='\u{05bd}'
                | '\u{05bf}' | '\u{05c1}' | '\u{05c2}' | '\u{05c4}' | '\u{05c5}' | '\u{05c7}'
        )
    });
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.replace('ё', "е"))
        .collect()
}

fn contains_phrase(field: &[String], phrase: &[String]) -> bool {
    !phrase.is_empty() && field.windows(phrase.len()).any(|part| part == phrase)
}

fn artist_matches(artist: &[String], wanted: &[String]) -> bool {
    // VEVO channels often join the artist's names. Match the entire compact
    // credit, never an arbitrary substring of a channel.
    (!wanted.is_empty() && artist == wanted)
        || matches!(artist, [name] if wanted.len() > 1
            && name.chars().eq(wanted.iter().flat_map(|w| w.chars())))
}

/// Retain written collaboration boundaries during ranking. Flattening “A & B”
/// to “A B” turns a duet into a different solo artist with a two-word name.
fn recording_words(raw: &str) -> Vec<String> {
    let mut parts = raw.split(['&', '×', ',']).map(words).filter(|p| !p.is_empty());
    let mut result = parts.next().unwrap_or_default();
    for part in parts {
        result.push("&".into());
        result.extend(part);
    }
    result
}

/// Fold song-title punctuation without injecting collaboration `"&"` markers for
/// commas; normalize literal `"&"` in titles to `"and"` so spoken titles match.
pub(crate) fn title_words(raw: &str) -> Vec<String> {
    words(&raw.replace('&', " and "))
}

pub(crate) fn song_query_words(raw: &str) -> Vec<String> {
    title_words(&super::request::strip_song_wrappers_with_trailing(raw))
}

fn is_english_article(word: &str) -> bool {
    matches!(word, "the" | "a" | "an")
}

fn canonical_cardinal(word: &str) -> Option<&'static str> {
    Some(match word {
        "0" | "zero" => "0",
        "1" | "one" => "1",
        "2" | "two" => "2",
        "3" | "three" => "3",
        "4" | "four" => "4",
        "5" | "five" => "5",
        "6" | "six" => "6",
        "7" | "seven" => "7",
        "8" | "eight" => "8",
        "9" | "nine" => "9",
        "10" | "ten" => "10",
        "11" | "eleven" => "11",
        "12" | "twelve" => "12",
        "13" | "thirteen" => "13",
        "14" | "fourteen" => "14",
        "15" | "fifteen" => "15",
        "16" | "sixteen" => "16",
        "17" | "seventeen" => "17",
        "18" | "eighteen" => "18",
        "19" | "nineteen" => "19",
        "20" | "twenty" => "20",
        _ => return None,
    })
}

fn is_non_noun_inflection_word(word: &str) -> bool {
    matches!(
        word,
        "your"
            | "our"
            | "their"
            | "her"
            | "him"
            | "his"
            | "its"
            | "this"
            | "that"
            | "who"
            | "what"
            | "when"
            | "where"
            | "how"
            | "why"
            | "here"
            | "there"
            | "then"
            | "than"
            | "with"
            | "from"
            | "for"
            | "not"
            | "but"
            | "all"
            | "any"
            | "out"
            | "off"
            | "now"
            | "too"
            | "yes"
            | "yet"
    )
}

fn english_singular_plural_match(a: &str, b: &str) -> bool {
    if a == b
        || !a.bytes().all(|c| c.is_ascii_alphabetic())
        || !b.bytes().all(|c| c.is_ascii_alphabetic())
    {
        return false;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() < 3 || short.len() == long.len() || is_non_noun_inflection_word(short) {
        return false;
    }
    if long.len() == short.len() + 1
        && long.starts_with(short)
        && long.ends_with('s')
        && !short.ends_with('s')
    {
        return true;
    }
    if let Some(stem) = short.strip_suffix('y')
        && !stem.is_empty()
        && !matches!(stem.as_bytes().last(), Some(b'a' | b'e' | b'i' | b'o' | b'u'))
        && long.len() == stem.len() + 3
        && long.starts_with(stem)
        && long.ends_with("ies")
    {
        return true;
    }
    long.len() == short.len() + 2
        && long.starts_with(short)
        && long.ends_with("es")
        && (short.ends_with('s')
            || short.ends_with('x')
            || short.ends_with('z')
            || short.ends_with("ch")
            || short.ends_with("sh"))
}

/// Compare two title token sequences. Multi-word titles (`>= 2` core words)
/// tolerate English articles ("The Wheels on the Bus" vs "Wheels on the Bus"),
/// strictly medial `"n"` <-> `"and"` ("Hot N Cold" vs "Hot and Cold"), small
/// English cardinals ("Five" vs "5"), and at most one regular English
/// singular/plural noun inflection ("Hop Little Bunny" vs "Hop Little Bunnies").
/// Single-core-word titles stay exact, and a trailing article is never dropped
/// so an adjacent artist name like "The Band" or "The Beatles" cannot lose its
/// leading article to the title.
fn title_agreement(asked: &[String], listed: &[String]) -> Option<TitleAgreement> {
    if asked == listed {
        return Some(TitleAgreement::Exact);
    }
    if (asked.last().is_some_and(|w| is_english_article(w))
        || listed.last().is_some_and(|w| is_english_article(w)))
        && asked.last() != listed.last()
    {
        return None;
    }
    let asked_core = without_articles(asked);
    let listed_core = without_articles(listed);
    if asked_core.len() < 2 || asked_core.len() != listed_core.len() {
        return None;
    }
    let core_len = asked_core.len();
    let mut exact_or_equiv = 0usize;
    let mut plural_diffs = 0usize;
    for (i, (&a, &b)) in asked_core.iter().zip(listed_core.iter()).enumerate() {
        let medial_n_and =
            i > 0 && i + 1 < core_len && matches!((a, b), ("n", "and") | ("and", "n"));
        if a == b
            || medial_n_and
            || (canonical_cardinal(a).is_some() && canonical_cardinal(a) == canonical_cardinal(b))
        {
            exact_or_equiv += 1;
        } else if english_singular_plural_match(a, b) {
            plural_diffs += 1;
            if plural_diffs > 1 {
                return None;
            }
        } else {
            return None;
        }
    }
    (exact_or_equiv >= 1).then_some(if plural_diffs > 0 {
        TitleAgreement::Plural
    } else {
        TitleAgreement::Normalized
    })
}

fn titles_agree(asked: &[String], listed: &[String]) -> bool {
    title_agreement(asked, listed).is_some()
}

fn is_allowlisted_benign_edition(inner_words: &[String], artist_words: &[String]) -> bool {
    let refs: Vec<&str> = inner_words.iter().map(String::as_str).collect();
    if matches!(
        refs.as_slice(),
        ["album", "version"]
            | ["single", "version"]
            | ["radio", "version"]
            | ["radio", "edit"]
            | ["original", "version"]
            | ["studio", "version"]
            | ["original", "studio", "version"]
            | ["full", "version"]
            | ["clean", "version"]
            | ["explicit", "version"]
            | ["dance", "party", "version"]
            | ["party", "version"]
            | ["movie", "version"]
            | ["film", "version"]
            | ["tv", "version"]
            | ["kids", "version"]
            | ["children", "version"]
            | ["childrens", "version"]
            | ["album", "edit"]
            | ["single", "edit"]
            | ["original", "edit"]
            | ["deluxe", "edition"]
            | ["special", "edition"]
            | ["anniversary", "edition"]
            | ["expanded", "edition"]
            | ["standard", "edition"]
            | ["international", "edition"]
            | ["international", "version"]
            | ["הגרסה", "המלאה"]
            | ["גרסה", "מלאה"]
            | ["גרסת", "אלבום"]
            | ["גרסת", "רדיו"]
            | ["גרסה", "מקורית"]
            | ["הגרסה", "המקורית"]
            | ["полная", "версия"]
            | ["альбомная", "версия"]
            | ["радиоверсия"]
            | ["оригинальная", "версия"]
    ) {
        return true;
    }
    // Performer-owned re-recording tag such as `(Taylor's Version)` when the
    // possessive stem matches a token of the track's own artist credit.
    if let [possessive, "version"] = refs.as_slice()
        && let Some(stem) = possessive.strip_suffix('s')
        && stem.chars().count() >= 3
        && artist_words.iter().any(|w| w == stem)
    {
        return true;
    }
    false
}

/// Strip a single trailing allowlisted benign edition parenthetical such as
/// `(Dance Party Version)` or `(Taylor's Version)` for artist-verified fallback
/// matching after strict catalog/song-index lookups find no plain original.
fn strip_benign_edition_parenthetical<'a>(raw: &'a str, artist_words: &[String]) -> Option<&'a str> {
    let trimmed = raw.trim();
    let (open_ch, close_ch) = if trimmed.ends_with(')') {
        ('(', ')')
    } else if trimmed.ends_with(']') {
        ('[', ']')
    } else {
        return None;
    };
    let open = trimmed.rfind(open_ch)?;
    let head = trimmed[..open].trim();
    let inner = trimmed[open + open_ch.len_utf8()..trimmed.len() - close_ch.len_utf8()].trim();
    if head.is_empty() || inner.is_empty() || inner.contains([open_ch, close_ch]) {
        return None;
    }
    let inner_words = words(inner);
    if inner_words.iter().any(|w| version(w).is_some())
        || !is_allowlisted_benign_edition(&inner_words, artist_words)
    {
        return None;
    }
    Some(head)
}

/// True when `candidate` introduces zero extra `version()` tags beyond `baseline`
/// (multiset check), preventing variant albums like `"Lantern - Karaoke Version"` or
/// `"Lantern (Live at Red Rocks)"` from being cleared as title-matching singles.
fn adds_no_version_tags(candidate: &[String], baseline: &[String]) -> bool {
    let mut base_tags: Vec<&'static str> = baseline.iter().filter_map(|w| version(w)).collect();
    for tag in candidate.iter().filter_map(|w| version(w)) {
        if let Some(pos) = base_tags.iter().position(|b| *b == tag) {
            base_tags.swap_remove(pos);
        } else {
            return false;
        }
    }
    true
}

/// Strip explicit `(Bonus ...)` / `[Bonus ...]` parentheticals from a compilation album
/// name only when the bonus parenthetical contains no hard variant (`karaoke`/`instrumental`/`other`).
fn strip_safe_bonus_parentheticals(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        let close = match ch {
            '(' => ')',
            '[' => ']',
            _ => {
                out.push(ch);
                continue;
            }
        };
        let mut end = None;
        for (idx, c) in chars.by_ref() {
            if c == close {
                end = Some(idx);
                break;
            }
        }
        let Some(end_idx) = end else {
            out.push_str(&raw[start..]);
            break;
        };
        let inner = &raw[start + ch.len_utf8()..end_idx];
        let inner_words = words(inner);
        let is_bonus = inner_words.iter().any(|w| w == "bonus");
        let has_hard_variant = inner_words
            .iter()
            .filter_map(|w| version(w))
            .any(|v| matches!(v, "karaoke" | "instrumental" | "other"));
        if is_bonus && !has_hard_variant {
            out.push(' ');
        } else {
            out.push_str(&raw[start..=end_idx]);
        }
    }
    out
}

fn is_compilation_album(album: &[String]) -> bool {
    album.iter().any(|w| {
        matches!(
            w.as_str(),
            "anthology" | "essentials" | "compilation" | "המיטב" | "אוסף"
        )
    }) || album.windows(2).any(|p| {
        matches!(
            (p[0].as_str(), p[1].as_str()),
            ("greatest", "hits")
                | ("best", "of")
                | ("top", "hits")
                | ("super", "hits")
                | ("hits", "collection")
                | ("complete", "collection")
                | ("definitive", "collection")
                | ("лучшие", "песни")
                | ("лучшие", "хиты")
                | ("золотая", "коллекция")
        )
    })
}

fn joiner(word: &str) -> bool {
    matches!(
        word,
        "&" | "and" | "with" | "feat" | "ft" | "featuring" | "ו" | "עם" | "и" | "с" | "со"
    )
}

/// Resolve equivalent credit spellings at a query edge. Return the actual
/// request span so the ordinary title, version and conflicting-pair rules apply.
fn aligned_credit<'a>(query: &'a [String], credit: &'a [String]) -> &'a [String] {
    if credit.len() < 2
        || query.ends_with(credit)
        || !credit.iter().any(|word| joiner(word) || word.starts_with('ו'))
    {
        return credit;
    }
    let mut names = vec![Vec::new()];
    for token in credit {
        if joiner(token) {
            names.push(Vec::new());
        } else if let Some(root) = token.strip_prefix('ו')
            && !names.last().unwrap().is_empty()
            && !root.is_empty()
        {
            names.push(vec![root.to_string()]);
        } else {
            names.last_mut().unwrap().push(token.clone());
        }
    }
    let [first, rest @ ..] = names.as_slice() else {
        return credit;
    };
    if rest.is_empty() || names.iter().any(Vec::is_empty) {
        return credit;
    }
    let find = |first: &[String], others: &[Vec<String>]| {
        (0..query.len()).rev().find_map(|start| {
            let mut tail = query[start..].strip_prefix(first)?;
            let mut joined = false;
            for name in others {
                if let Some(after) = tail.strip_prefix(name.as_slice()) {
                    tail = after;
                    continue;
                }
                let (link, after) = tail.split_first()?;
                tail = if joiner(link) {
                    after.strip_prefix(name.as_slice())?
                } else if link.strip_prefix('ו') == Some(name[0].as_str()) {
                    after.strip_prefix(&name[1..])?
                } else {
                    return None;
                };
                joined = true;
            }
            (joined && (tail.is_empty() || (start == 0 && !has_artist_link(query))))
                .then(|| &query[start..query.len() - tail.len()])
        })
    };
    find(first, rest)
        .or_else(|| match rest {
            [second] => find(second, std::slice::from_ref(first)),
            _ => None,
        })
        .unwrap_or(credit)
}

fn artist_link(word: &str) -> bool {
    matches!(
        word,
        "by" | "של" | "מאת" | "בביצוע" | "от" | "исполняет" | "группы"
    )
}

fn has_artist_link(words: &[String]) -> bool {
    words.iter().any(|w| artist_link(w) || w == "исполнении")
}

fn after_link(words: &[String]) -> &[String] {
    match words {
        [link, rest @ ..] if artist_link(link) => rest,
        [a, b, rest @ ..] if a == "в" && b == "исполнении" => rest,
        _ => words,
    }
}

/// Infer a title only after accounting for an entire artist credit at one edge.
fn titles_for<'a>(query: &'a [String], artist: &[String]) -> impl Iterator<Item = &'a [String]> {
    let first = query.strip_suffix(artist).map(|prefix| match prefix {
        [title @ .., link] if artist_link(link) => title,
        [title @ .., a, b] if a == "в" && b == "исполнении" => title,
        _ => prefix,
    });
    [first, query.strip_prefix(artist)]
        .into_iter()
        .flatten()
        .filter(|title| !title.is_empty() && title.len() < query.len())
}

fn complete_pair_with_agreement(
    query: &[String],
    title: &[String],
    artist: &[String],
    require_link: bool,
) -> Option<(Match, TitleAgreement)> {
    // INVARIANT: never use the same occurrence for both title and artist. Only
    // collapse a doubled single-word title after a complete artist match.
    if title.is_empty() || artist.is_empty() {
        return None;
    }
    let mut best: Option<(Match, TitleAgreement)> = None;
    for requested in titles_for(query, artist) {
        let separated = requested.len() + artist.len() < query.len();
        if require_link && !separated {
            continue;
        }
        let candidate = if let Some(agreement) = title_agreement(requested, title) {
            Some((
                if separated {
                    Match::SeparatedPair
                } else {
                    Match::ExactPair
                },
                agreement,
            ))
        } else if matches!((requested, title), ([a, b], [c]) | ([c], [a, b]) if a == b && b == c) {
            Some((Match::RepeatedTitle, TitleAgreement::Exact))
        } else {
            None
        };
        if let Some((q, agr)) = candidate
            && best.is_none_or(|(bq, bagr)| (q, agr) > (bq, bagr))
        {
            best = Some((q, agr));
        }
    }
    best
}

fn fields_with_agreement(
    query: &[String],
    title: &[String],
    artist: &[String],
    require_link: bool,
    allow_spoken_title: bool,
) -> (Match, TitleAgreement) {
    if query.is_empty() || title.is_empty() {
        return (Match::Broad, TitleAgreement::Exact);
    }
    if let Some((quality, agreement)) =
        complete_pair_with_agreement(query, title, artist, require_link)
    {
        return (quality, agreement);
    }
    // The artist field may contain multiple credits or a bilingual channel name.
    let mut best_pair_agr: Option<TitleAgreement> = None;
    for end in 1..query.len() {
        let head = &query[..end];
        let Some(agreement) = title_agreement(head, title) else {
            continue;
        };
        let rest = &query[end..];
        let credit = after_link(rest);
        if (!require_link || credit.len() < rest.len()) && artist_matches(artist, credit) {
            best_pair_agr = Some(best_pair_agr.map_or(agreement, |prev| prev.max(agreement)));
        }
    }
    if !require_link {
        for start in 1..query.len() {
            let tail = &query[start..];
            if let Some(agreement) = title_agreement(tail, title)
                && artist_matches(artist, &query[..start])
            {
                best_pair_agr = Some(best_pair_agr.map_or(agreement, |prev| prev.max(agreement)));
            }
        }
    }
    if let Some(agreement) = best_pair_agr {
        (Match::TitleAndArtist, agreement)
    } else if query == title || (allow_spoken_title && titles_agree(query, title)) {
        (Match::Title, TitleAgreement::Exact)
    } else if query == artist {
        (Match::Artist, TitleAgreement::Exact)
    } else if artist_matches(artist, query) {
        (Match::ArtistPhrase, TitleAgreement::Exact)
    } else {
        (Match::Broad, TitleAgreement::Exact)
    }
}

pub(super) fn version(word: &str) -> Option<&'static str> {
    Some(match word {
        "karaoke" | "קריוקי" | "קראוקי" | "караоке" => "karaoke",
        "cover" | "covers" | "קאבר" | "кавер" => "cover",
        "instrumental" | "פלייבק" | "инструментал" | "минусовка" => {
            "instrumental"
        }
        "remix" | "רמיקס" | "ремикс" => "remix",
        "acoustic" | "unplugged" | "אקוסטי" | "אקוסטית" | "акустика" | "акустическая" => {
            "acoustic"
        }
        "live" | "לייב" | "лайв" | "концерт" | "концертная" => "live",
        "sped" | "nightcore" => "sped",
        "slowed" | "reverb" => "slowed",
        "8d" | "reaction" | "tribute" => "other",
        _ => return None,
    })
}

// A recording qualifier can follow the credits or introduce them explicitly.
// Never discard a label from the middle of either name.
fn split_version(words: &[String]) -> Option<(&[String], &'static str)> {
    let (base, label) = match words {
        [article, v, noun, of, rest @ ..]
            if article == "the" && noun == "version" && of == "of" && version(v).is_some() =>
        {
            (rest, v)
        }
        [v, noun, of, rest @ ..] if noun == "version" && of == "of" && version(v).is_some() => {
            (rest, v)
        }
        [v, link, rest @ ..]
            if matches!(link.as_str(), "of" | "версия") && version(v).is_some() =>
        {
            (rest, v)
        }
        [noun, v, rest @ ..] if noun == "גרסת" && version(v).is_some() => (rest, v),
        [rest @ .., v, noun] if matches!(noun.as_str(), "version" | "версия") => (rest, v),
        [rest @ .., noun, v] if noun == "גרסת" => (rest, v),
        [rest @ .., v] => (rest, v),
        _ => return None,
    };
    let last = base.last()?;
    if artist_link(last) || last == "исполнении" {
        return None;
    }
    Some((base, version(label)?))
}

fn strip_version<'a>(words: &'a [String], requested: &str) -> Option<&'a [String]> {
    let (base, label) = split_version(words)?;
    (label == requested).then_some(base)
}

// A parenthesized label and a last word of a title fold to the same tokens.
fn version_tag(raw: &str) -> Option<&'static str> {
    raw.split(['(', '[']).skip(1).find_map(|part| {
        let (tag, _) = part.split_once([')', ']'])?;
        match words(tag).as_slice() {
            [v] => version(v),
            _ => None,
        }
    })
}

fn artist_request(query: &[String]) -> Option<&[String]> {
    // A generic subject followed by a credit asks for the performer's music.
    // A specific subject (even one beginning with "Music") is a recording.
    if let Some(at) = query.iter().position(|w| artist_link(w)) {
        let prefix = query[..at].join(" ");
        if super::request::generic_music(&prefix)
            || matches!(prefix.as_str(), "something" | "anything" | "משהו" | "что нибудь")
        {
            let credit = after_link(&query[at..]);
            return (!credit.is_empty()).then_some(credit);
        }
        return None;
    }
    match query {
        [noun, rest @ ..]
            if matches!(
                noun.as_str(),
                "songs" | "music" | "מוזיקה" | "מוסיקה" | "שירים" | "שירי" | "песни" | "музыка"
            ) =>
        {
            Some(after_link(rest))
        }
        [rest @ .., noun] if matches!(noun.as_str(), "songs" | "music" | "hits" | "playlist") => {
            Some(rest)
        }
        _ => None,
    }
}

pub(super) const SEPARATORS: [&str; 4] = [" - ", "—", "–", "|"];

/// A provider can append a studio-edition description to a complete pair.
/// Keep it in the literal match. The fallback requires both entire credits
/// and never strips a single word like “Original” or a recording type.
fn studio_base(terms: &[String]) -> Option<&[String]> {
    let studio = |s: &str| matches!(s, "original" | "studio" | "album" | "official");
    let noun = |s: &str| matches!(s, "recording" | "version" | "audio" | "track");
    let base = match terms {
        [rest @ .., a, b, c] if studio(a) && studio(b) && noun(c) => rest,
        [rest @ .., a, b] if studio(a) && noun(b) => rest,
        [a, b, of, rest @ ..] if studio(a) && noun(b) && of == "of" => rest,
        [rest @ .., a, b]
            if matches!(
                (a.as_str(), b.as_str()),
                ("גרסה", "מקורית")
                    | ("הגרסה", "המקורית")
                    | ("גרסת", "אולפן")
                    | ("студийная" | "оригинальная", "версия" | "запись")
            ) =>
        {
            rest
        }
        _ => return None,
    };
    (!base.is_empty()).then_some(base)
}

fn common_genre(word: &str) -> bool {
    matches!(
        word,
        "jazz" | "rock" | "pop" | "lofi" | "classical" | "folk" | "blues" | "ambient"
            | "גאז" | "רוק" | "פופ" | "джаз" | "рок" | "поп"
    )
}

fn genre_pair(a: &str, b: &str) -> bool {
    matches!((a, b), ("hip", "hop") | ("lo", "fi") | ("хип", "хоп") | ("היפ", "הופ"))
}

pub(super) fn style_request(query: &[String]) -> bool {
    let genre = |word: &str| common_genre(word) || matches!(
        word,
        "reggae" | "techno" | "country" | "dance" | "metal" | "soul" | "funk"
            | "electronic" | "rap" | "disco" | "edm" | "house" | "lullabies"
            | "ראפ" | "רגאיי" | "טכנו" | "מזרחית" | "קלאסית" | "אלקטרונית" | "рэп" | "регги" | "техно"
            | "классика" | "электроника" | "колыбельные"
    );
    let mood = |word: &str| matches!(
        word,
        "relaxing" | "upbeat" | "calm" | "chill" | "happy" | "quiet" | "soothing"
            | "רגוע" | "רגועה" | "שמח" | "שמחה" | "שקט" | "שקטה" | "קצבי" | "קצבית"
            | "спокойное" | "веселое" | "танцевальное" | "расслабляющее"
            | "спокойную" | "спокойная" | "веселую" | "веселая"
    );
    let purpose = |word: &str| matches!(
        word, "sleep" | "study" | "work" | "kids" | "workout" | "meditation"
            | "сна" | "работы" | "учебы" | "детей" | "тренировки"
            | "לעבודה" | "לשינה" | "לילדים" | "ללימודים"
    );
    match query {
        [word] => genre(word),
        [a, b] if genre_pair(a, b) => true,
        [a, b] if matches!(a.as_str(), "some" | "something" | "משהו") => genre(b) || mood(b),
        [a, b] if a == "שירי" => matches!(b.as_str(), "ילדים" | "ערש"),
        [a, b] if matches!(a.as_str(), "מוזיקה" | "מוסיקה") => mood(b) || genre(b) || purpose(b),
        [a, b] if b == "music" => mood(a) || genre(a) || purpose(a),
        [a, b] => (mood(a) || genre(a)) && (genre(b) || matches!(b.as_str(), "музыка" | "музыку")),
        [a, b, c] if a == "что" && b == "нибудь" => mood(c) || genre(c),
        [a, b, c] if matches!(a.as_str(), "music" | "музыка" | "музыку") => {
            matches!(b.as_str(), "for" | "для") && purpose(c)
        }
        [a, b, c] if matches!(a.as_str(), "מוזיקה" | "מוסיקה") => {
            mood(b) && purpose(c)
        }
        _ => false,
    }
}

fn broad(query: &[String], raw: &str) -> bool {
    if is_valid_youtube_video_id(raw)
        || SEPARATORS.iter().any(|sep| raw.contains(sep))
        || has_artist_link(query)
    {
        return false;
    }
    const OPEN_ENDED: &[&str] = &[
        "music",
        "playlist",
        "songs",
        "hits",
        "radio",
        "mix",
        "beats",
        "chill",
        "relaxing",
        "workout",
        "piano",
        "listening",
        "מוזיקה",
        "מוסיקה",
        "מוזיקת",
        "שירים",
        "פלייליסט",
        "музыка",
        "музыку",
        "песни",
        "плейлист",
    ];
    let broad_word = |w: &String| common_genre(w) || OPEN_ENDED.contains(&w.as_str());
    // A genre followed by two unknown words could be the title of a
    // specific song. Require a genre ending or an explicit purpose.
    style_request(query)
        || query.last().is_some_and(broad_word)
        || matches!(query, [a, b] if broad_word(a) || matches!(b.as_str(), "song" | "track" | "video"))
        || matches!(query, [.., a, b] if genre_pair(a, b))
        || query.windows(2).any(|p| {
            broad_word(&p[0])
                && matches!(
                    p[1].as_str(),
                    "for" | "to" | "для" | "לעבודה" | "לשינה" | "לילדים" | "ללימודים"
                )
        })
}

pub(super) fn linked_artist_request(terms: &[String]) -> bool {
    has_artist_link(terms) && artist_request(terms).is_some()
}

/// Search syntax can change between indexes. Playback is always judged
/// against the untouched request, including artist and recording version.
pub(super) fn can_search_songs(query: &str) -> bool {
    let raw = query.trim();
    if raw.is_empty()
        || raw.len() > 512
        || raw.contains("://")
        || raw.starts_with("spotify:")
        || is_valid_youtube_video_id(raw)
    {
        return false;
    }
    let terms = words(raw);
    !terms.is_empty() && !broad(&terms, raw) && artist_request(&terms).is_none()
}

/// Compare just the artist portion of a request with a linked catalog credit.
/// A suffix describing the desired edition belongs to the recording. A tag
/// inside a provider's artist label must remain available to the selector.
pub(crate) fn requested_artist_name(credit: &str) -> Vec<String> {
    let tokens = words(credit);
    match split_version(&tokens) {
        Some((base, _)) => base.to_vec(),
        None => tokens,
    }
}

pub(crate) fn unqualified_artist_name(credit: &str) -> Option<Vec<String>> {
    let tokens = words(credit);
    (!tokens.is_empty() && tokens.iter().all(|word| version(word).is_none())).then_some(tokens)
}

/// A label can upload "Artist — Title" under its own channel. Match the two
/// explicit credits instead of treating the channel as the performer.
fn embedded(
    query: &[String],
    raw: &str,
    requested: Option<&str>,
    require_link: bool,
) -> Option<TitleAgreement> {
    let mut best: Option<TitleAgreement> = None;
    let mut record = |agr: TitleAgreement| {
        best = Some(best.map_or(agr, |prev| prev.max(agr)));
    };
    // Karaoke uploads can name the performer in parentheses instead.
    if let Some(label) = requested
        && let Some((main, credit)) = raw.split_once(['(', '['])
    {
        let credit = recording_words(&credit.to_lowercase().replace("originally performed by", ""));
        if let Some(artist) = strip_version(&credit, label)
            && let Some((_, agr)) = complete_pair_with_agreement(
                query,
                &words(main),
                aligned_credit(query, artist),
                require_link,
            )
        {
            record(agr);
        }
    }
    let pair = |title: &[String], artist: &[String]| -> Option<TitleAgreement> {
        let artist = aligned_credit(query, artist);
        let direct = complete_pair_with_agreement(query, title, artist, require_link).map(|(_, a)| a);
        let stripped = requested
            .and_then(|v| strip_version(title, v))
            .and_then(|song| complete_pair_with_agreement(query, song, artist, require_link))
            .map(|(_, a)| a);
        match (direct, stripped) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    };
    for sep in SEPARATORS {
        if let Some((a, b)) = raw.split_once(sep) {
            let a_title = title_words(&normalize_lyrics_text(a));
            let b_title = title_words(&normalize_lyrics_text(b));
            let a_artist = recording_words(a);
            let b_artist = recording_words(b);
            if let Some(agr) = pair(&a_title, &b_artist) {
                record(agr);
            }
            if let Some(agr) = pair(&b_title, &a_artist) {
                record(agr);
            }
        }
    }
    best
}

/// Apply the same credit boundaries to literal and version-qualified requests.
/// Returns `(match_quality, title_agreement)` so exact/normalized titles by the
/// same artist always outrank plural-inflected variants.
fn credit_match(
    query: &[String],
    title: &[String],
    artist: &[String],
    credits: &[Vec<String>],
    require_link: bool,
    allow_spoken_title: bool,
) -> (Match, TitleAgreement) {
    let better = |cur: (Match, TitleAgreement), next: (Match, TitleAgreement)| {
        if next > cur { next } else { cur }
    };
    let aligned = aligned_credit(query, artist);
    let mut evidence = fields_with_agreement(query, title, aligned, require_link, allow_spoken_title);
    // An explicit co-credit counts as a performer. A substring of an
    // unrelated longer band name is never an alternate performer.
    for component in credits
        .iter()
        .filter(|name| *name != artist && !name.iter().any(|w| joiner(w)))
    {
        let (q, agr) =
            fields_with_agreement(query, title, component, require_link, allow_spoken_title);
        evidence = better(evidence, (q.min(Match::TitleAndArtist), agr));
    }
    // Video titles sometimes repeat the channel credit without a dash.
    if let Some(agr) = titles_for(title, artist)
        .filter_map(|song| complete_pair_with_agreement(query, song, aligned, require_link))
        .map(|(_, agr)| agr)
        .max()
    {
        evidence = better(evidence, (Match::EmbeddedCredits, agr));
    }
    evidence
}

/// Return suitable candidates in confidence order, preserving provider order on ties.
/// Pins and durable history are not search results for an open-ended request.
pub(super) fn ranked(query: &str, source: Source, tracks: Vec<MusicTrack>) -> Vec<MusicTrack> {
    ranked_inner(query, source, tracks, false, true)
}

/// Preliminary catalog checks must not report a final playback decision.
pub(crate) fn select_catalog_recording_quiet(
    query: &str,
    tracks: Vec<MusicTrack>,
) -> Option<MusicTrack> {
    ranked_inner(query, Source::Catalog, tracks, false, false)
        .into_iter()
        .next()
}

/// Strict variant used when earlier parallel stages (such as `Source::Songs`
/// racing `Source::Catalog`) must not settle on a plural-inflected pair before
/// the other index is checked for an exact title.
pub(super) fn ranked_without_plural_pairs(
    query: &str,
    source: Source,
    tracks: Vec<MusicTrack>,
) -> Vec<MusicTrack> {
    ranked_inner(query, source, tracks, true, true)
}

fn ranked_inner(
    query: &str,
    source: Source,
    tracks: Vec<MusicTrack>,
    reject_plural_pairs: bool,
    emit_log: bool,
) -> Vec<MusicTrack> {
    if tracks.is_empty() && !matches!(source, Source::Catalog) {
        return tracks;
    }
    let raw = query.trim();
    let stripped = super::request::strip_song_wrappers_with_trailing(raw);
    if stripped.as_ref() != raw && !tracks.is_empty() {
        let direct = ranked_pass(raw, source, tracks.clone(), false, reject_plural_pairs);
        if !direct.is_empty() {
            if !emit_log {
                return direct;
            }
            return ranked_pass(raw, source, tracks, true, reject_plural_pairs);
        }
        return ranked_pass(
            stripped.as_ref(),
            source,
            tracks,
            emit_log,
            reject_plural_pairs,
        );
    }
    ranked_pass(raw, source, tracks, emit_log, reject_plural_pairs)
}

fn ranked_pass(
    raw: &str,
    source: Source,
    tracks: Vec<MusicTrack>,
    emit_log: bool,
    reject_plural_pairs: bool,
) -> Vec<MusicTrack> {
    // The cache keys fold case, but provider IDs do not. Some pins also use
    // their ID as a placeholder title, so never fall back to text for an ID.
    let identifier = !raw.is_empty()
        && (raw.contains("://")
            || raw.starts_with("spotify:track:")
            || tracks.iter().any(|t| t.track_id.eq_ignore_ascii_case(raw)));
    // Capture an explicit artist–title boundary before punctuation folding.
    let separated = SEPARATORS
        .iter()
        .find_map(|sep| raw.split_once(sep))
        .map(|(artist, title)| (recording_words(artist), title_words(title)))
        .filter(|(a, t)| !a.is_empty() && !t.is_empty());
    let credit_parts = separated
        .is_none()
        .then(|| super::request::split_credit_parts(raw))
        .flatten();
    let (query, requested) = if let Some((artist, title)) = &separated {
        // A qualifier on the title side must never shorten the artist.
        let pair = |song: &[String]| [song, &["by".to_string()], artist.as_slice()].concat();
        (
            pair(title),
            split_version(title).map(|(song, v)| (pair(song), v)),
        )
    } else {
        // Preserve collaboration boundaries (`&`, `×`, `,`) on the artist side
        // while keeping commas/punctuation out of song titles.
        let query = if let Some((title_part, raw_conn, canonical, artist_part)) = credit_parts
            && !(canonical == " by "
                && super::request::is_literal_by_phrase(title_part, artist_part))
        {
            [
                title_words(title_part),
                words(raw_conn),
                recording_words(artist_part),
            ]
            .concat()
        } else {
            title_words(raw)
        };
        let requested = split_version(&query)
            .or_else(|| match query.as_slice() {
                [v, rest @ ..] if version(v) == Some("karaoke") && !has_artist_link(rest) => {
                    Some((rest, "karaoke"))
                }
                _ => None,
            })
            .map(|(base, v)| (base.to_vec(), v));
        (query, requested)
    };
    let labels: Vec<_> = query.iter().filter_map(|w| version(w)).collect();
    let studio = match &separated {
        Some((artist, title)) => {
            studio_base(title).map(|song| [song, &["by".to_owned()], artist.as_slice()].concat())
        }
        None => studio_base(&query).map(<[_]>::to_vec),
    };
    let single_literal = labels.len() == 1 && requested.is_none();
    let wanted_artist = artist_request(&query);
    let linked_artist = has_artist_link(&query);
    // "by the" can introduce either a band or a phrase within a title.
    // Only intact catalog fields can establish the latter reading.
    let by_article =
        separated.is_none() && labels.is_empty() && query.windows(2).any(|w| w == ["by", "the"]);
    // Ambiguous Hebrew/Russian prepositions ("של"/"от") can appear inside real
    // song titles when followed by the artist credit; explicit performer prefixes
    // ("מאת", "בביצוע", "группы", "исполняет", "в исполнении") never relax.
    let ambiguous_prep = separated.is_none()
        && labels.is_empty()
        && credit_parts.is_some_and(|(_, _, canonical, _)| matches!(canonical, " של " | " от "));
    let has_credit_comma = credit_parts.is_some_and(|(t, raw_conn, canonical, a)| {
        (t.contains(',') || a.contains(','))
            && !super::request::is_generic_or_non_music_title(t)
            && !(canonical == " by "
                && (super::request::is_non_artist_by_target(a)
                    || (raw_conn == " by " && super::request::is_literal_by_phrase(t, a))))
    });
    let require_pair = separated.is_some()
        || (wanted_artist.is_none()
            && linked_artist
            && (has_credit_comma
                || super::requested_pair(raw).is_some()
                || (!labels.is_empty() && !super::request::is_literal_by_query(raw))));
    let is_broad = broad(&query, raw);
    let mut open_ended = matches!(source, Source::Catalog | Source::Prefetch | Source::Memory)
        && is_broad
        && !labels.iter().any(|v| matches!(*v, "karaoke" | "cover"));
    let count = tracks.len();
    let kind = tracks
        .first()
        .map_or("unknown", |t| t.provider_kind.as_str());
    let mut variants = 0;
    let mut matches = Vec::new();
    let mut first_studio = None;
    let mut first_pair = None;
    let mut first_separated = None;
    let mut conflict = None;
    let mut first_title_hits = 0;
    let mut first_artist_hits = 0;
    let mut first_title_words = 0;
    let mut first_clean_title_words = 0;
    let mut first_artist_words = 0;
    let mut first_clean_artist_words = 0;
    let mut first_title_has_sep = false;
    for (index, track) in tracks.into_iter().enumerate() {
        if identifier {
            if raw == track.track_id || raw == track.play_uri {
                matches.push((Match::Identifier, (false, TitleAgreement::Exact, index), track));
            }
            continue;
        }
        let title = title_words(&track.title);
        let artist = recording_words(&track.artist);
        let (clean_title, clean_artist) = if is_youtube_provider(track.provider_kind) {
            clean_youtube_track_metadata(&track.title, &track.artist)
        } else {
            (normalize_lyrics_text(&track.title), track.artist.clone())
        };
        let clean = title_words(&clean_title);
        let credit = recording_words(&clean_artist);
        if index == 0 {
            first_title_hits = query.iter().filter(|w| title.contains(w)).count();
            first_artist_hits = query.iter().filter(|w| artist.contains(w)).count();
            first_title_words = title.len();
            first_clean_title_words = clean.len();
            first_artist_words = artist.len();
            first_clean_artist_words = credit.len();
            first_title_has_sep = track.title.contains(['(', '[', ':'])
                || SEPARATORS.iter().any(|sep| track.title.contains(sep));
        }
        // A cross-billed upload can be found by its lead credit. Do not
        // promote the collaborator after × to an independent primary artist.
        let lead = clean_artist
            .split_once(" × ")
            .map_or(clean_artist.as_str(), |(a, _)| a);
        let credits = crate::lyrics::split_raw_artists(lead)
            .iter()
            .map(|name| words(name))
            .collect::<Vec<_>>();
        // A genre can itself be a song name. A known artist at the other end
        // rules out falling back to an arbitrary result for the entire batch.
        let aligned = aligned_credit(&query, &credit);
        let anchored = titles_for(&query, aligned).next().is_some();
        let title_hits_clean = if is_broad {
            query == clean
        } else {
            titles_agree(&query, &clean)
        };
        open_ended &= !anchored && query != aligned && !title_hits_clean;
        // A single can repeat its title or artist as the album (even with edition tags),
        // provided the album adds zero recording-version tags beyond the title/credit.
        // A video can also repeat the channel name before the song.
        let raw_album = track.album.as_deref().unwrap_or("");
        let mut album = words(raw_album);
        let album_clean = title_words(&normalize_lyrics_text(raw_album));
        if album == clean
            || (album_clean == clean && adds_no_version_tags(&album, &clean))
            || (!credit.is_empty()
                && album_clean == credit
                && adds_no_version_tags(&album, &credit))
        {
            album.clear();
        }
        let raw_song = title
            .strip_prefix(credit.as_slice())
            .filter(|song| {
                !title.starts_with(&clean)
                    && artist.starts_with(&credit)
                    && song.starts_with(&clean)
            })
            .unwrap_or(&title);
        let track_has_variant = raw_song.iter().chain(&artist).any(|w| version(w).is_some());
        let album_is_hard_variant = album
            .iter()
            .filter_map(|w| version(w))
            .any(|v| matches!(v, "karaoke" | "instrumental" | "other"));
        if !track_has_variant && !album_is_hard_variant && is_compilation_album(&album) {
            album = words(&strip_safe_bonus_parentheticals(raw_album));
        }
        let mut offered: Vec<_> = raw_song
            .iter()
            .chain(&artist)
            .chain(&album)
            .filter_map(|w| version(w))
            .collect();
        // INVARIANT: one occurrence cannot satisfy both a literal credit and
        // a recording qualifier. Count raw tags even if metadata cleaning hid them.
        let missing = labels.iter().any(|label| {
            let Some(i) = offered.iter().position(|v| v == label) else {
                return true;
            };
            offered.swap_remove(i);
            false
        });

        let literal_prep_title_and_artist = ambiguous_prep
            && offered.is_empty()
            && !aligned.is_empty()
            && [&title, &clean].iter().any(|song| {
                song.len() >= 3
                    && song[1..song.len() - 1]
                        .iter()
                        .any(|w| matches!(w.as_str(), "של" | "от"))
                    && query.strip_prefix(song.as_slice()) == Some(aligned)
            });

        let allow_spoken_title = !is_broad;
        let score = |q: &[String], song: &[String]| {
            credit_match(q, song, &credit, &credits, require_pair, allow_spoken_title)
        };
        let better_hit = |cur: (Match, TitleAgreement), next: (Match, TitleAgreement)| {
            if next > cur { next } else { cur }
        };
        let (mut evidence, mut title_agr) = better_hit(
            fields_with_agreement(&query, &title, &artist, require_pair, allow_spoken_title),
            score(&query, &clean),
        );
        if let Some(wanted) = wanted_artist {
            if artist_matches(aligned_credit(wanted, &credit), wanted)
                || credits.iter().any(|c| artist_matches(c, wanted))
            {
                if Match::Artist > evidence {
                    evidence = Match::Artist;
                    title_agr = TitleAgreement::Exact;
                }
            } else if literal_prep_title_and_artist {
                if Match::Title > evidence {
                    evidence = Match::Title;
                    title_agr = TitleAgreement::Exact;
                }
            } else if linked_artist {
                continue;
            }
        }
        // A partial phrase may describe a genre playlist. It cannot stand
        // in for a missing song title, even in a previously verified pin.
        if is_broad
            && !anchored
            && separated.is_none()
            && !query.iter().any(|word| artist_link(word))
            && !SEPARATORS.iter().any(|s| clean_title.contains(s))
            && contains_phrase(&clean, &query)
            && Match::TitlePhrase > evidence
        {
            evidence = Match::TitlePhrase;
            title_agr = TitleAgreement::Exact;
        }
        if let Some(agr) = embedded(&query, &track.title, None, require_pair)
            && (Match::EmbeddedCredits, agr) > (evidence, title_agr)
        {
            evidence = Match::EmbeddedCredits;
            title_agr = agr;
        }
        let mut matched_query = &query;
        if evidence == Match::Broad
            && !missing
            && offered.is_empty()
            && let Some(base) = &studio
            && let Some((hit, agr)) = complete_pair_with_agreement(
                base,
                &clean,
                aligned_credit(base, &credit),
                require_pair,
            )
            && hit >= Match::ExactPair
        {
            matched_query = base;
            evidence = Match::StudioPair;
            title_agr = agr;
        }
        if let Some((ref base, label)) = requested
            && !missing
        {
            let mut quality = score(base, &clean);
            if let Some(song) = strip_version(&clean, label) {
                quality = better_hit(quality, score(base, song));
            }
            if let Some(agr) = embedded(base, &track.title, Some(label), require_pair) {
                quality = better_hit(quality, (Match::EmbeddedCredits, agr));
            }
            if quality.0 >= evidence {
                matched_query = base;
            }
            if quality > (evidence, title_agr) {
                // A requested recording may repeat its label in several fields.
                if quality.0 > evidence {
                    offered.retain(|v| *v != label);
                }
                evidence = quality.0;
                title_agr = quality.1;
            }
        }
        if (single_literal && version_tag(raw) != version_tag(&track.title))
            || offered.iter().any(|v| !matches!(*v, "live" | "remix"))
        {
            variants += 1;
            continue;
        }
        let alternate = !offered.is_empty();
        // An unseparated pair can absorb the connector into the wrong title.
        if require_pair && (evidence < Match::RepeatedTitle || evidence == Match::ExactPair) {
            let allow_by_article = by_article
                && title.windows(3).any(|w| w[0] == "by" && w[1] == "the")
                && (title == query || query.strip_prefix(title.as_slice()) == Some(aligned));
            if !allow_by_article && !literal_prep_title_and_artist {
                continue;
            }
            evidence = Match::Title;
            title_agr = TitleAgreement::Exact;
        }
        if (reject_plural_pairs || matches!(source, Source::Pinned))
            && evidence > Match::Title
            && title_agr == TitleAgreement::Plural
        {
            continue;
        }

        let quality = match evidence {
            _ if missing => Match::Broad,
            Match::Artist | Match::ArtistPhrase if alternate => Match::Alternate,
            _ if alternate => {
                variants += 1;
                continue;
            }
            quality => quality,
        };
        if quality == Match::Broad && matches!(source, Source::Memory) {
            let mut had_content = false;
            let mut all_content_in_title = true;
            for w in &query {
                if matches!(
                    w.as_str(),
                    "the"
                        | "a"
                        | "an"
                        | "for"
                        | "to"
                        | "of"
                        | "in"
                        | "on"
                        | "and"
                        | "song"
                        | "songs"
                        | "music"
                        | "track"
                        | "שיר"
                        | "שירים"
                        | "מוזיקה"
                        | "מוסיקה"
                        | "песня"
                        | "песни"
                        | "музыка"
                        | "музыку"
                        | "для"
                ) {
                    continue;
                }
                had_content = true;
                if !title.contains(w) && !clean.contains(w) {
                    all_content_in_title = false;
                    break;
                }
            }
            let exact_coverage =
                !query.is_empty() && query.iter().all(|w| title.contains(w) || clean.contains(w));
            if !exact_coverage && !(had_content && all_content_in_title) {
                continue;
            }
        }
        let matched_credit = aligned_credit(matched_query, &credit);
        if quality >= Match::StudioPair {
            let first = match quality {
                Match::StudioPair => &mut first_studio,
                Match::ExactPair => &mut first_pair,
                _ => &mut first_separated,
            };
            // The same performer can match two different titles depending
            // on whether a word was heard as a recording qualifier.
            let pair = (matched_query, matched_credit.to_vec());
            if first.as_ref().is_some_and(|other| other != &pair) {
                conflict = conflict.max(Some(quality));
            }
            *first = Some(pair);
        }
        let rewritten = matched_credit != credit && quality != Match::StudioPair;
        matches.push((quality, (rewritten, title_agr, index), track));
    }
    // Only a stronger, explicitly separated match may resolve conflicting
    // assignments of the same words to different songs and performers.
    let linked = require_pair
        && matches
            .iter()
            .any(|(quality, _, _)| *quality > Match::Title);
    matches.retain(|(quality, _, _)| {
        (*quality != Match::Broad || open_ended)
            && conflict.is_none_or(|level| *quality > level)
            && !(linked && *quality == Match::Title)
    });
    matches.sort_by_key(|(quality, (rewritten, title_agr, _), _)| {
        // Artist-matched pairs order Exact < Normalized < Plural (including
        // collaborations); unpaired `Match::Title` stays in group 4 so provider
        // organic Rank #0 wins on title-only requests.
        let group = if *quality == Match::Identifier {
            0u8
        } else if *quality > Match::Title {
            match *title_agr {
                TitleAgreement::Exact => 1,
                TitleAgreement::Normalized => 2,
                TitleAgreement::Plural => 3,
            }
        } else {
            4
        };
        (group, Reverse(*quality), *rewritten)
    });
    if emit_log {
        let source = match source {
            Source::Catalog => "catalog",
            Source::Songs => "songs",
            Source::Prefetch => "prefetch",
            Source::Memory => "memory",
            Source::Pinned => "pinned",
        };
        log::info!(
            event = "music_selection",
            source = source,
            provider_kind = kind,
            query_words = query.len(),
            candidates = count,
            first_title_hits = first_title_hits,
            first_artist_hits = first_artist_hits,
            first_title_words = first_title_words,
            first_clean_title_words = first_clean_title_words,
            first_artist_words = first_artist_words,
            first_clean_artist_words = first_clean_artist_words,
            first_title_has_sep = first_title_has_sep,
            require_pair = require_pair,
            rejected_variants = variants,
            conflicting_credits = conflict.is_some(),
            matched_spoken_credit = matches.first().is_some_and(|(_, (rewritten, _, _), _)| *rewritten),
            accepted = matches.len(),
            selected_rank = matches.first().map_or(0, |(_, (_, _, index), _)| index + 1);
            "Evaluated music candidates"
        );
    }
    matches.into_iter().map(|(_, _, track)| track).collect()
}

fn without_articles(words: &[String]) -> Vec<&str> {
    words
        .iter()
        .map(String::as_str)
        .filter(|w| !is_english_article(w))
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let replaced = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// The same performer, give or take a few misheard letters.
fn near_name(heard: &[String], credit: &[String]) -> bool {
    let (a, b) = (without_articles(heard).concat(), without_articles(credit).concat());
    let (a_len, b_len) = (a.chars().count(), b.chars().count());
    // English spelling drifts with the vowels. Hebrew and Russian names carry more per letter.
    let percent = if a.is_ascii() && b.is_ascii() { 30 } else { 20 };
    !a.is_empty()
        && (a == b
            || (a_len.min(b_len) >= 5
                && edit_distance(&a, &b) <= a_len.max(b_len) * percent / 100))
}

/// Fallback for artist-verified allowlisted benign editions such as
/// `(Dance Party Version)` or `(Taylor's Version)` ONLY after every strict
/// plain-title stage (`Prefetch`, `Memory`, `Pinned`, `Songs`, `Catalog`,
/// `misheard_article_plain`) returned no match. Never runs on title-only queries,
/// version requests, original/studio wrapper requests, or conflicting credits.
pub(super) fn edition_fallback(raw: &str, tracks: Vec<MusicTrack>) -> Option<MusicTrack> {
    let raw_trimmed = raw.trim();
    if super::request::requests_original_recording(raw_trimmed)
        || studio_base(&title_words(raw_trimmed)).is_some()
    {
        return None;
    }
    let stripped_raw = super::request::strip_song_wrappers_with_trailing(raw_trimmed);
    let raw = stripped_raw.as_ref();
    if raw.is_empty() || tracks.is_empty() {
        return None;
    }
    let separated = SEPARATORS
        .iter()
        .find_map(|sep| raw.split_once(sep))
        .map(|(artist, title)| (recording_words(artist), title_words(title)))
        .filter(|(a, t)| !a.is_empty() && !t.is_empty());
    let credit_parts = separated
        .is_none()
        .then(|| super::request::split_credit_parts(raw))
        .flatten();
    let query = if let Some((artist, title)) = &separated {
        [title.as_slice(), &["by".to_string()], artist.as_slice()].concat()
    } else if let Some((title_part, raw_conn, canonical, artist_part)) = credit_parts
        && !(canonical == " by " && super::request::is_literal_by_phrase(title_part, artist_part))
    {
        [
            title_words(title_part),
            words(raw_conn),
            recording_words(artist_part),
        ]
        .concat()
    } else {
        title_words(raw)
    };
    if query.iter().any(|w| version(w).is_some()) || artist_request(&query).is_some() {
        return None;
    }
    let has_credit_comma = credit_parts.is_some_and(|(t, raw_conn, canonical, a)| {
        (t.contains(',') || a.contains(','))
            && !super::request::is_generic_or_non_music_title(t)
            && !(canonical == " by "
                && (super::request::is_non_artist_by_target(a)
                    || (raw_conn == " by " && super::request::is_literal_by_phrase(t, a))))
    });
    let require_pair = separated.is_some()
        || (has_artist_link(&query) && (has_credit_comma || super::requested_pair(raw).is_some()));

    let mut first_pair: Option<Vec<String>> = None;
    let mut first_separated: Option<Vec<String>> = None;
    let mut conflict: Option<Match> = None;
    let mut candidates: Vec<(Match, bool, TitleAgreement, usize, MusicTrack)> = Vec::new();
    for (index, track) in tracks.into_iter().enumerate() {
        let (clean_title, clean_artist) = if is_youtube_provider(track.provider_kind) {
            clean_youtube_track_metadata(&track.title, &track.artist)
        } else {
            (normalize_lyrics_text(&track.title), track.artist.clone())
        };
        let artist_raw = recording_words(&track.artist);
        let credit = recording_words(&clean_artist);
        let other_version = [
            track.title.as_str(),
            track.artist.as_str(),
            track.album.as_deref().unwrap_or(""),
        ]
        .iter()
        .any(|field| words(field).iter().any(|w| version(w).is_some()));
        if other_version {
            continue;
        }
        let lead = clean_artist
            .split_once(" × ")
            .map_or(clean_artist.as_str(), |(a, _)| a);
        let credits = crate::lyrics::split_raw_artists(lead)
            .iter()
            .map(|name| words(name))
            .collect::<Vec<_>>();
        let aligned = aligned_credit(&query, &credit);

        // Observe plain-title credit splits too so an edition row cannot bypass
        // a credit-boundary conflict that caused strict `ranked` to refuse.
        let plain_clean = title_words(&clean_title);
        let plain_hit = fields_with_agreement(&query, &plain_clean, &artist_raw, require_pair, false)
            .max(credit_match(&query, &plain_clean, &credit, &credits, require_pair, false));
        if plain_hit.0 >= Match::ExactPair {
            let slot = if plain_hit.0 == Match::ExactPair {
                &mut first_pair
            } else {
                &mut first_separated
            };
            let matched = aligned.to_vec();
            if slot.as_ref().is_some_and(|other| other != &matched) {
                conflict = conflict.max(Some(plain_hit.0));
            }
            *slot = Some(matched);
        }

        let edition_source = if is_youtube_provider(track.provider_kind) {
            clean_title.as_str()
        } else {
            track.title.as_str()
        };
        let Some(base_raw) = strip_benign_edition_parenthetical(edition_source, &credit) else {
            continue;
        };
        let base = if is_youtube_provider(track.provider_kind) {
            title_words(base_raw)
        } else {
            title_words(&normalize_lyrics_text(base_raw))
        };
        let raw_hit = fields_with_agreement(&query, &base, &artist_raw, require_pair, false);
        let clean_hit = credit_match(&query, &base, &credit, &credits, require_pair, false);
        let (quality, agr) = if clean_hit > raw_hit { clean_hit } else { raw_hit };
        if quality < Match::TitleAndArtist || (require_pair && quality == Match::ExactPair) {
            continue;
        }
        if quality >= Match::ExactPair {
            let slot = if quality == Match::ExactPair {
                &mut first_pair
            } else {
                &mut first_separated
            };
            let matched = aligned.to_vec();
            if slot.as_ref().is_some_and(|other| other != &matched) {
                conflict = conflict.max(Some(quality));
            }
            *slot = Some(matched);
        }
        let rewritten = aligned != credit;
        candidates.push((quality, rewritten, agr, index, track));
    }
    candidates.retain(|(quality, _, _, _, _)| conflict.is_none_or(|level| *quality > level));
    candidates.sort_by_key(|(quality, rewritten, agr, index, _)| {
        (Reverse(*agr), Reverse(*quality), *rewritten, *index)
    });
    let track = candidates.into_iter().next().map(|(_, _, _, _, track)| track)?;
    log::info!(event = "music_selection_recovered", reason = "benign_edition_parenthetical";
        "Accepted an allowlisted edition recording after no plain studio title matched");
    Some(track)
}

/// Narrow zero-edit article-normalized performer match (e.g. `"Coastline"` vs
/// `"The Coastline"`) for plain titles only. Runs before `edition_fallback` so
/// an article-prefixed performer's plain original still beats an edition without
/// ever letting a fuzzy sound-alike artist preempt the exact requested artist's
/// allowlisted studio edition.
pub(super) fn misheard_article_plain(raw: &str, tracks: Vec<MusicTrack>) -> Option<MusicTrack> {
    misheard_inner(raw, tracks, false, true)
}

/// Last resort for a named song, after every strict match has failed.
///
/// WHY: on 2026-12-23 Kitchen refused a nursery rhyme twice. Every result had the right title and
/// one performer, whose name speech recognition had bent by three letters.
///
/// INVARIANT: the whole title must agree, no unrequested version may play, and every result that
/// qualifies must credit the same performer. This never chooses between two artists.
pub(super) fn misheard(raw: &str, tracks: Vec<MusicTrack>) -> Option<MusicTrack> {
    misheard_inner(raw, tracks, true, false)
}

fn misheard_inner(
    raw: &str,
    tracks: Vec<MusicTrack>,
    allow_edition: bool,
    exact_credit_only: bool,
) -> Option<MusicTrack> {
    let raw_trimmed = raw.trim();
    let allow_edition = allow_edition
        && !super::request::requests_original_recording(raw_trimmed)
        && studio_base(&title_words(raw_trimmed)).is_none();
    let stripped_raw = super::request::strip_song_wrappers_with_trailing(raw_trimmed);
    let raw = stripped_raw.as_ref();
    let whole = title_words(raw);
    if whole.iter().any(|w| version(w).is_some()) {
        return None;
    }
    let (title, _link, performer) = super::requested_pair(raw)?;
    let (title, performer) = (title_words(title), recording_words(performer));
    let shared = |credit: &[String]| credit.iter().any(|w| joiner(w) || w.starts_with('ו'));
    let performer_core = without_articles(&performer).concat();
    // Lower tier wins for the same performer:
    // 0 = exact plain title, 1 = normalized plain, 2 = plural plain,
    // 3 = exact edition, 4 = normalized edition, 5 = plural edition.
    let mut found: Option<(MusicTrack, Vec<String>, u8)> = None;
    for track in tracks {
        let (listed_raw, credit) = if is_youtube_provider(track.provider_kind) {
            clean_youtube_track_metadata(&track.title, &track.artist)
        } else {
            (normalize_lyrics_text(&track.title), track.artist.clone())
        };
        let listed = title_words(&listed_raw);
        let credit = recording_words(&credit);
        let other_version = [
            track.title.as_str(),
            track.artist.as_str(),
            track.album.as_deref().unwrap_or(""),
        ]
        .iter()
        .any(|field| words(field).iter().any(|w| version(w).is_some()));
        if other_version {
            continue;
        }
        let tier = if let Some(agr) = title_agreement(&title, &listed) {
            Some(match agr {
                TitleAgreement::Exact => 0u8,
                TitleAgreement::Normalized => 1,
                TitleAgreement::Plural => 2,
            })
        } else if allow_edition {
            let edition_source = if is_youtube_provider(track.provider_kind) {
                listed_raw.as_str()
            } else {
                track.title.as_str()
            };
            strip_benign_edition_parenthetical(edition_source, &credit).and_then(|base_raw| {
                let base = if is_youtube_provider(track.provider_kind) {
                    title_words(base_raw)
                } else {
                    title_words(&normalize_lyrics_text(base_raw))
                };
                title_agreement(&title, &base).map(|agr| match agr {
                    TitleAgreement::Exact => 3u8,
                    TitleAgreement::Normalized => 4,
                    TitleAgreement::Plural => 5,
                })
            })
        } else {
            None
        };
        let Some(tier) = tier else {
            continue;
        };
        let performer_ok = if exact_credit_only {
            !performer_core.is_empty() && performer_core == without_articles(&credit).concat()
        } else {
            near_name(&performer, &credit)
        };
        if !shared(&performer) && !shared(&credit) && performer_ok {
            match &found {
                Some((_, first, _)) if *first != credit => return None,
                Some((_, _, prev_tier)) if tier < *prev_tier => {
                    found = Some((track, credit, tier));
                }
                Some(_) => {}
                None => found = Some((track, credit, tier)),
            }
        }
    }
    let track = found.map(|(track, _, _)| track)?;
    log::info!(event = "music_selection_recovered", reason = "performer_misheard";
        "Accepted a recording the literal rules refused");
    Some(track)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str) -> MusicTrack {
        MusicTrack {
            track_id: "qkMatch0001".into(),
            provider_id: "youtube_music".into(),
            provider_kind: MusicProviderKind::YouTubeMusic,
            title: title.into(),
            artist: artist.into(),
            channel_id: Some("UCQuackFixture0000000001".into()),
            album: Some("Glass Atlas".into()),
            duration_ms: Some(182_000),
            cover_url: None,
            play_uri: "https://music.youtube.com/watch?v=qkMatch0001".into(),
        }
    }

    fn pick(query: &str, tracks: Vec<MusicTrack>) -> Option<MusicTrack> {
        ranked(query, Source::Catalog, tracks).into_iter().next()
    }

    #[test]
    fn quiet_catalog_probe_preserves_literal_priority_wrappers_and_refusals() {
        let tracks = vec![
            song("Harbor", "North Wind"),
            song("The Song Harbor", "North Wind"),
            song("Lantern (Live)", "North Wind"),
        ];
        for query in [
            "The Song Harbor",
            "The Track Harbor by North Wind",
            "Lantern by North Wind",
        ] {
            assert_eq!(
                select_catalog_recording_quiet(query, tracks.clone()),
                crate::music::select_catalog_recording(query, tracks.clone())
            );
        }
    }

    fn assert_only_recording(query: &str, right: &MusicTrack, wrong: &MusicTrack) {
        for source in [
            Source::Songs,
            Source::Catalog,
            Source::Prefetch,
            Source::Memory,
            Source::Pinned,
        ] {
            for choices in [
                vec![wrong.clone(), right.clone()],
                vec![right.clone(), wrong.clone()],
            ] {
                assert_eq!(ranked(query, source, choices), [right.clone()], "{query}");
            }
            assert!(
                ranked(query, source, vec![wrong.clone()]).is_empty(),
                "{query}"
            );
        }
    }

    #[test]
    fn only_catalog_credit_boundaries_can_join_performers() {
        let duet = song("Bloom", "Lee & Amber");
        let live = song("Bloom (Live)", "Lee & Amber");
        assert_only_recording("Bloom by Amber and Lee live", &live, &duet);
        assert_only_recording("Bloom by Amber and Lee", &duet, &live);
        assert!(
            pick(
                "Bloom by Lee and Amber live",
                vec![live, song("Bloom", "Lee & Amber Live")]
            )
            .is_none()
        );
        let repeated = song("Lee and Amber", "Lee & Amber");
        assert_eq!(
            pick("Lee and Amber by Amber and Lee", vec![repeated.clone()]),
            Some(repeated)
        );
        let calm = song("Soft Guitar", "Calm Trio");
        assert_eq!(
            pick(
                "relaxing rock and roll music",
                vec![calm.clone(), song("Other", "Rock & Roll")]
            ),
            Some(calm)
        );
        for (query, candidate) in [
            ("Bloom by Amber Lee", duet),
            ("Bloom by Amber & Lee", song("Bloom", "Amber Lee")),
            ("Bloom by Lee, Amber", song("Bloom by Lee, Amber", "Someone Else")),
            ("Bloom by Amber and Lee", song("Bloom", "Amber Lee")),
            ("Bloom by Amber and Lee", song("Bloom", "Amber, Lee, Jo")),
            ("Bloom by Amber or Lee", song("Bloom", "Amber & Lee")),
            ("Fire and Rain by Jo", song("Fire Rain", "Jo")),
            ("פרח של גל וטל", song("פרח", "גל טל")),
            ("Свет от Лера и Ян", song("Свет", "Лера Ян")),
        ] {
            assert!(pick(query, vec![candidate]).is_none(), "{query}");
        }
    }

    #[test]
    fn evening_catalog_depth_and_rejection_shapes_keep_title_and_artist_separate() {
        // Only result counts and overlap patterns come from field diagnostics.
        // Every refusal has a positive control with a real match deep in the list.
        for (title, artist, link, count, rank) in [
            ("Paper River", "Coastline", "by", 15, 15),
            ("The Beacon on the Bay", "Coastline", "by", 12, 11),
            (
                "Ночь над тихой рекой в конце весны",
                "Лесной берег",
                "группы",
                20,
                19,
            ),
            ("שיר קטן מעל הים", "אור אביב", "של", 11, 10),
        ] {
            let query = format!("{title} {link} {artist}");
            let mut rows = vec![song("Other", artist); count];
            rows[0] = song(&format!("{title} (From {artist}) Remix"), "Unrelated");
            rows[1] = song(title, "Unrelated");
            rows[2] = song(&format!("{title} (Karaoke)"), artist);
            for source in [Source::Catalog, Source::Songs, Source::Prefetch] {
                assert!(ranked(&query, source, rows.clone()).is_empty());
                let mut available = rows.clone();
                let original = song(title, artist);
                available[rank - 1] = original.clone();
                assert_eq!(ranked(&query, source, available), [original]);
            }
        }
    }

    #[test]
    fn a_misheard_performer_or_article_no_longer_refuses_the_only_matching_song() {
        let right = song("Beacon on the Bay", "Coastline");
        // Multi-word article variation with exact artist now resolves directly in `ranked`.
        for query in [
            "The Beacon on the Bay by Coastline",
            "Beacon on a Bay by Coastline",
        ] {
            assert_eq!(pick(query, vec![right.clone()]), Some(right.clone()), "ranked: {query}");
        }
        // Misheard or article-prefixed performer still requires the narrow `misheard` fallback.
        for query in [
            "The Beacon on the Bay by Costalinen",
            "the song The Beacon on the Bay by The Coastline",
        ] {
            assert!(pick(query, vec![right.clone()]).is_none(), "strict: {query}");
            let rows = vec![
                song("The Beacon on the Bay", "Harborlight"),
                song("Beacon on the Bay (Karaoke)", "Coastline"),
                right.clone(),
                song("Beacon on the Bay", "Coastline"),
            ];
            assert_eq!(misheard(query, rows), Some(right.clone()), "{query}");
        }
        assert_eq!(
            misheard("אור ירוק של אור אביבי", vec![song("אור ירוק", "אור אביב")]),
            Some(song("אור ירוק", "אור אביב"))
        );
    }

    #[test]
    fn the_last_resort_never_picks_another_song_artist_or_version() {
        for (query, rows) in [
            // Another performer, or two performers who are both close.
            ("The Beacon on the Bay by Coastline", vec![song("The Beacon on the Bay", "Harborlight")]),
            (
                "Harbor Light by Silver Valley",
                vec![song("Harbor Light", "Silver Alley"), song("Harbor Light", "Silver Galley")],
            ),
            // Part of a title, a one-word title with an article, a short name.
            ("Beacon on the Bay by Coastline", vec![song("Beacon", "Coastline")]),
            ("The Night by North Seas", vec![song("Night", "North Sea")]),
            ("Harbor Light by Lee", vec![song("Harbor Light", "Leo")]),
            // Versions nobody asked for, and versions somebody did ask for.
            ("Harbor Light by Silver Valey", vec![song("Harbor Light (Live)", "Silver Valley")]),
            ("Harbor Light by Silver Valey", vec![song("Harbor Light", "Silver Valley Karaoke")]),
            ("Harbor Light by Silver Valey live", vec![song("Harbor Light", "Silver Valley")]),
            // Duets keep their credit boundaries.
            ("Harbor Light by Amber and Lee", vec![song("Harbor Light", "Amber Lee")]),
            ("Harbor Light by Amber Lees", vec![song("Harbor Light", "Amber & Lee")]),
            ("פרח בר של גל וטל", vec![song("פרח בר", "גל טל")]),
            // "by" names a performer. It never turns the request into a title.
            ("Harbor by Silver Valley", vec![song("Harbor by Silver Valley", "Another Band")]),
            ("Harbor Light Silver Valley", vec![song("Harbor Light", "Silver Valey")]),
        ] {
            assert_eq!(misheard(query, rows), None, "{query}");
        }
    }

    #[test]
    fn full_credits_in_a_title_cannot_replace_a_different_performer() {
        for (q, title, artist) in [
            ("Harbor by Coastline", "Harbor", "Coastline"),
            ("אור ירוק של קו החוף", "אור ירוק", "קו החוף"),
            ("Маяк группы Север", "Маяк", "Север"),
        ] {
            let wrong = song(q, "Another Band");
            assert_only_recording(q, &song(title, artist), &wrong);
            assert_eq!(misheard(q, vec![wrong]), None, "misheard: {q}");
        }
    }

    #[test]
    fn literal_prepositions_in_titles_do_not_invent_an_artist() {
        for (title, artist) in [
            ("Stand by Your Man", "The Band"),
            ("Paradise by the Dashboard Light", "The Band"),
            ("Fly by Night", "The Band"),
            ("Saved by the Bell", "The Band"),
        ] {
            let track = song(title, artist);
            for query in [title.to_owned(), format!("{title} {artist}")] {
                assert_eq!(
                    pick(&query, vec![track.clone()]),
                    Some(track.clone()),
                    "{query}"
                );
            }
        }
        let credited = song("Harbor", "The Band");
        assert!(pick("Harbor by The Band", vec![song("Harbor by The", "Band")]).is_none());
        assert_eq!(
            ranked(
                "Harbor by The Band",
                Source::Catalog,
                vec![song("Harbor by The Band", "Unrelated"), credited.clone()]
            ),
            [credited],
        );
    }

    #[test]
    fn literal_connector_titles_match_while_ambiguous_connector_queries_do_not_guess() {
        for (query, title, artist) in [
            ("Stand by Me", "Stand by Me", "Ben E. King"),
            ("Stand by Me Ben E. King", "Stand by Me", "Ben E. King"),
            ("Down by the River", "Down by the River", "Neil Young"),
            (
                "Down by the River Neil Young",
                "Down by the River",
                "Neil Young",
            ),
            ("Step by Step", "Step by Step", "New Kids"),
            ("Step by Step New Kids", "Step by Step", "New Kids"),
        ] {
            let right = song(title, artist);
            for source in [
                Source::Songs,
                Source::Catalog,
                Source::Prefetch,
                Source::Memory,
                Source::Pinned,
            ] {
                assert_eq!(
                    ranked(query, source, vec![song("Other", artist), right.clone()]),
                    vec![right.clone()],
                    "{query}"
                );
            }
        }
        assert_only_recording(
            "Stand by Me Ben E. King",
            &song("Stand by Me", "Ben E. King"),
            &song("Stand by Me", "Another Band"),
        );
        assert_only_recording(
            "Stand by Me Ben E. King live",
            &song("Stand by Me (Live)", "Ben E. King"),
            &song("Stand by Me", "Ben E. King"),
        );
        for (query, title, artist) in [
            ("Stand by Me by Ben E. King", "Stand by Me", "Ben E. King"),
            ("Step by Step by New Kids", "Step by Step", "New Kids"),
            ("לילה של כוכבים של נטע רקיע", "לילה של כוכבים", "נטע רקיע"),
            ("נטע רקיע — לילה של כוכבים", "לילה של כוכבים", "נטע רקיע"),
            ("Письмо от мамы от Тася Заря", "Письмо от мамы", "Тася Заря"),
            ("Письмо от мамы группы Север", "Письмо от мамы", "Север"),
            ("Тася Заря — Письмо от мамы", "Письмо от мамы", "Тася Заря"),
        ] {
            assert_only_recording(query, &song(title, artist), &song(title, "Another Band"));
        }
        for (ambiguous, pair_title, pair_artist, other_artist) in [
            ("לילה של כוכבים", "לילה", "כוכבים", "נטע רקיע"),
            ("Письмо от мамы", "Письмо", "мамы", "Тася Заря"),
        ] {
            assert_only_recording(
                ambiguous,
                &song(pair_title, pair_artist),
                &song(ambiguous, other_artist),
            );
        }
    }

    #[test]
    fn connector_absorption_via_co_credit_compact_or_embedded_artist_is_rejected() {
        let right = song("Harbor", "Silver Valley");
        for wrong in [
            song("Harbor by Silver", "Valley & Guest"),
            song("Harbor by Silver", "Valley, Guest"),
            song("by Silver Valley", "Harbor & Guest"),
            song("Harbor by", "SilverValley"),
            song("Harbor by", "SilverValleyVEVO"),
            song("Harbor by", "SilverValley & Guest"),
            song("Harbor by Silver", "Valley"),
            song("Valley - Harbor by Silver", "Silver Label"),
            song("Valley Harbor by Silver", "Valley"),
        ] {
            assert_only_recording("Harbor by Silver Valley", &right, &wrong);
        }
        assert_only_recording(
            "Harbor by Silver Valley original version",
            &right,
            &song("Harbor by Silver", "Valley"),
        );
        for valid_alt in [
            song("Harbor", "Silver Valley & Guest"),
            song("Harbor", "SilverValleyVEVO"),
        ] {
            assert_eq!(
                pick("Harbor by Silver Valley", vec![valid_alt.clone()]),
                Some(valid_alt.clone())
            );
            assert_eq!(
                pick("Harbor by Silver Valley", vec![valid_alt, right.clone()]),
                Some(right.clone())
            );
        }
        assert_only_recording(
            "אור ירוק של קו החוף",
            &song("אור ירוק", "קו החוף"),
            &song("אור ירוק של קו", "החוף & Guest"),
        );
        assert_only_recording(
            "Маяк группы Тихая Вода",
            &song("Маяк", "Тихая Вода"),
            &song("Маяк группы Тихая", "Вода & Guest"),
        );
    }

    #[test]
    fn requested_versions_accept_a_leading_article_without_stripping_it_from_the_song() {
        for version in ["Live", "Acoustic"] {
            let variant = song(&format!("The Night ({version})"), "North Sea");
            let studio = song("The Night", "North Sea");
            for prefix in ["the ", ""] {
                let query = format!("{prefix}{version} version of The Night by North Sea");
                assert_only_recording(&query, &variant, &studio);
                assert!(
                    pick(
                        &query,
                        vec![song(&format!("Night ({version})"), "North Sea")]
                    )
                    .is_none()
                );
            }
        }
    }

    #[test]
    fn studio_descriptions_require_full_recording_credits_and_never_override_literal_titles() {
        let studio = song("Live Again", "North Sea");
        let stage = song("Live Again (Live)", "North Sea");
        for query in [
            "Live Again by North Sea original studio version",
            "North Sea — Live Again (Original Recording)",
            "Live Again North Sea official audio",
            "Live Again של North Sea הגרסה המקורית",
            "Live Again от North Sea студийная версия",
        ] {
            assert_only_recording(query, &studio, &stage);
            assert!(
                pick(
                    query,
                    vec![
                        song("Again", "North Sea"),
                        song("Live Again", "North Sea Orchestra")
                    ]
                )
                .is_none()
            );
        }
        let literal = song("Live Again Original Recording", "North Sea");
        assert_eq!(
            pick(
                "North Sea — Live Again Original Recording",
                vec![studio.clone(), literal.clone()]
            ),
            Some(literal)
        );
        for query in [
            "North Sea original version",
            "Live Again North original version",
            "Live Again by North Sea karaoke version",
            "Live Again by North Sea original live version",
        ] {
            assert!(pick(query, vec![studio.clone()]).is_none());
        }
    }

    #[test]
    fn a_single_word_inside_a_different_title_cannot_win_an_explicit_lookup() {
        for (wanted, other) in [
            ("Lantern", "Paper Lantern"),
            ("Маяк", "Зелёный маяк"),
            ("ים", "ים כחול"),
            ("Paper Lantern", "Paper Lantern Festival"),
        ] {
            for source in [
                Source::Catalog,
                Source::Memory,
                Source::Pinned,
                Source::Prefetch,
            ] {
                let decoy = song(other, "Mira Vale");
                assert!(ranked(wanted, source, vec![decoy]).is_empty(), "{wanted}");
                assert_eq!(
                    ranked(wanted, source, vec![song(wanted, "Mira Vale")]).len(),
                    1
                );
            }
        }
    }

    #[test]
    fn explicit_single_word_never_falls_through_to_an_unrelated_artist() {
        for query in ["Meadow", "גחלילית", "Маяк"] {
            for cache in [
                Source::Catalog,
                Source::Prefetch,
                Source::Memory,
                Source::Pinned,
            ] {
                assert!(
                    ranked(query, cache, vec![song("Paper River", "Silver Valley")]).is_empty()
                );
                assert_eq!(
                    ranked(query, cache, vec![song(query, "Silver Valley")]).len(),
                    1
                );
            }
        }
    }

    #[test]
    fn a_partial_band_name_cannot_claim_an_explicit_credit() {
        for query in [
            "Meadow by Silver Valley",
            "Silver Valley — Meadow",
            "Meadow Silver Valley",
        ] {
            for cache in [
                Source::Catalog,
                Source::Prefetch,
                Source::Memory,
                Source::Pinned,
            ] {
                assert!(
                    ranked(
                        query,
                        cache,
                        vec![song("Meadow", "Silver Valley Orchestra")]
                    )
                    .is_empty()
                );
                let exact = song("Meadow", "Silver Valley");
                let decoy = song("Meadow", "Silver Valley Orchestra");
                assert_eq!(
                    ranked(query, cache, vec![decoy, exact.clone()]),
                    vec![exact]
                );
            }
        }
    }

    #[test]
    fn explicit_separators_bind_credits_before_word_order_ranking() {
        let intended = song("Meadow", "Silver Valley");
        let other = song("Valley Meadow", "Silver");
        for query in [
            "Silver Valley — Meadow",
            "Silver Valley - Meadow",
            "Silver Valley | Meadow",
        ] {
            for cache in [
                Source::Catalog,
                Source::Prefetch,
                Source::Memory,
                Source::Pinned,
            ] {
                assert!(ranked(query, cache, vec![other.clone()]).is_empty());
                for choices in [
                    vec![other.clone(), intended.clone()],
                    vec![intended.clone(), other.clone()],
                ] {
                    assert_eq!(ranked(query, cache, choices), vec![intended.clone()]);
                }
            }
        }
    }

    #[test]
    fn original_and_explicit_versions_are_order_independent_across_languages() {
        for (title, artist, connector, alternate, marker) in [
            (
                "גחלילית",
                "נטע רקיע",
                "של",
                "גחלילית (בהופעה חיה)",
                "בהופעה חיה",
            ),
            (
                "Meadow",
                "Silver Valley",
                "by",
                "Meadow (Official Acoustic Video)",
                "acoustic",
            ),
            (
                "Маяк",
                "Серебряная Долина",
                "от",
                "Маяк (живое исполнение)",
                "живое исполнение",
            ),
        ] {
            let query = format!("{title} {connector} {artist}");
            let original = song(title, artist);
            let other = song(alternate, artist);
            for choices in [
                vec![other.clone(), original.clone()],
                vec![original.clone(), other.clone()],
            ] {
                assert_eq!(
                    pick(&query, choices.clone()),
                    Some(original.clone()),
                    "{marker}"
                );
                assert_eq!(
                    pick(&format!("{query} {marker}"), choices),
                    Some(other.clone()),
                    "{marker}"
                );
            }
            assert!(pick(&query, vec![other]).is_none());
        }
    }

    #[test]
    fn a_version_word_in_the_title_cannot_also_request_a_recording() {
        for (title, shortened, by, artist, marker, prefix) in [
            (
                "Live Forever",
                "Forever",
                "by",
                "Oasis",
                "Live",
                "live version of",
            ),
            ("Cover Me", "Me", "by", "Mira Vale", "Cover", "cover of"),
            (
                "לייב לנצח",
                "לנצח",
                "של",
                "נטע רקיע",
                "בהופעה חיה",
                "גרסת לייב",
            ),
            (
                "Концерт весны",
                "Весны",
                "от",
                "Тася Заря",
                "живое исполнение",
                "концертная версия",
            ),
        ] {
            let query = format!("{title} {by} {artist}");
            let requested = format!("{query} {marker}");
            let original = song(title, artist);
            let mut incomplete = song(&format!("{shortened} ({marker})"), artist);
            let mut album = original.clone();
            album.album = Some(format!("{marker} Sessions"));
            assert_only_recording(&query, &original, &incomplete);
            assert_only_recording(&format!("{artist} — {title}"), &original, &incomplete);
            // Enough labels for the requested version still cannot repair a missing title word.
            incomplete.album = album.album.clone();
            for alternate in [song(&format!("{title} ({marker})"), artist), album] {
                assert_only_recording(&query, &original, &alternate);
                assert_only_recording(&requested, &alternate, &original);
                assert_only_recording(&format!("{prefix} {query}"), &alternate, &original);
                assert_only_recording(
                    &format!("{artist} — {title} {marker}"),
                    &alternate,
                    &original,
                );
                assert_only_recording(&requested, &alternate, &incomplete);
            }
        }
    }

    #[test]
    fn version_requests_keep_the_full_artist_credit() {
        for (artist, by, marker) in [
            ("Live", "by", "live"),
            ("Acoustic Hills", "by", "unplugged"),
            ("הרכב רמיקס", "של", "רמיקס"),
            ("Кавер Дуэт", "от", "кавер"),
        ] {
            let query = format!("Meadow {by} {artist}");
            let original = song("Meadow", artist);
            let alternate = song(&format!("Meadow ({marker})"), artist);
            assert_only_recording(&query, &original, &alternate);
            let requested = format!("{query} {marker}");
            assert_only_recording(&requested, &alternate, &original);
            let wrong = song(&alternate.title, &format!("{artist} Orchestra"));
            assert_only_recording(&requested, &alternate, &wrong);
        }
    }

    #[test]
    fn repeated_metadata_is_not_an_independent_version_label() {
        for marker in ["Live", "קאבר", "ремикс"] {
            let literal = song(&format!("To {marker}"), "North");
            let tagged = song(&format!("To ({marker})"), "North");
            assert_only_recording(&format!("To {marker} by North"), &literal, &tagged);
            assert_only_recording(&format!("To ({marker}) by North"), &tagged, &literal);
        }

        let literal = song("Live", "Live");
        let tagged = song("Live (Live)", "Live");
        assert_only_recording("Live by Live", &literal, &tagged);
        assert_only_recording("Live by Live live", &tagged, &literal);

        let mut single = song("Live Forever (Official Audio)", "Oasis - Topic");
        single.album = Some("Live Forever".into());
        let live = song("Live Forever (Live)", "Oasis");
        assert_only_recording("Live Forever by Oasis", &single, &live);
        assert_only_recording("Live Forever by Oasis live", &live, &single);
        assert_only_recording("Live Forever live by Oasis", &live, &single);

        let original = song("Live - River of Light (Official Video)", "Live - Topic");
        let concert = song("Live - River of Light (Live)", "Live - Topic");
        assert_only_recording("River of Light by Live", &original, &concert);
        assert_only_recording("River of Light by Live live", &concert, &original);

        for (title, artist) in [
            ("Live Forever (Live)", "Oasis, River North"),
            ("Oasis Live Forever (Live)", "Oasis - Topic"),
            ("Oasis — Live Forever (Live)", "Silver Label"),
        ] {
            assert_only_recording("Live Forever by Oasis live", &song(title, artist), &single);
        }
    }

    #[test]
    fn explicit_versions_still_require_unambiguous_title_and_artist_boundaries() {
        let right = song("Live Forever (Live)", "Mira Vale");
        let other = song("Live Forever Mira (Live)", "Vale");
        let band = song("Live Forever", "Mira Vale Live");
        for source in [
            Source::Catalog,
            Source::Prefetch,
            Source::Memory,
            Source::Pinned,
        ] {
            for (query, first, second) in [
                ("Live Forever Mira Vale live", &right, &other),
                ("Live Forever by Mira Vale live", &right, &band),
                (
                    "Karaoke Queen Mira Vale",
                    &song("Karaoke Queen", "Mira Vale"),
                    &song("Queen (Karaoke)", "Mira Vale"),
                ),
            ] {
                for choices in [
                    vec![first.clone(), second.clone()],
                    vec![second.clone(), first.clone()],
                ] {
                    assert!(ranked(query, source, choices).is_empty(), "{query}");
                }
            }
        }
        assert_only_recording("Mira Vale Live — Live Forever", &band, &right);
        assert_only_recording("Mira Vale — Live Forever live", &right, &band);
        for wrong in [
            other,
            song("Live Forever by Mira Vale", "Live"),
            song("Live Forever by Mira Vale (Live)", "Another Band"),
            song("Forever (Live)", "Mira Vale"),
            song("Live Forever (Live)", "Vale"),
        ] {
            assert_only_recording("Live Forever by Mira Vale live", &right, &wrong);
        }
    }

    #[test]
    fn latin_diacritics_fold_without_collapsing_distinct_cyrillic_letters() {
        let record = song("Étoile", "Brönd");
        for query in ["Etoile by Brond", "Etoile של Brönd", "Эtoile от Brond"] {
            if query.starts_with('Э') {
                assert!(pick(query, vec![record.clone()]).is_none());
            } else {
                assert_eq!(pick(query, vec![record.clone()]), Some(record.clone()));
            }
        }
        assert_ne!(words("мой"), words("мои"));
    }

    #[test]
    fn title_artist_agreement_beats_provider_order_across_scripts_and_word_orders() {
        for (query, title, artist) in [
            ("Lantern Mira Vale", "Lantern", "Mira Vale"),
            (
                "Saffron Tide by Mira Vale",
                "Saffron Tide",
                "Mira Vale - Topic",
            ),
            (
                "Mira Vale — Saffron Tide",
                "Saffron Tide (Official Audio)",
                "Mira Vale",
            ),
            ("גחלילית נטע רקיע", "גַּחְלִילִית", "נטע רקיע"),
            (
                "גאות זהובה של נטע רקיע",
                "גאות זהובה (קליפ רשמי)",
                "נטע רקיע - הערוץ הרשמי",
            ),
            ("Маяк Тася Заря", "МАЯК", "Тася Заря"),
            (
                "Тася Заря — Жёлтый парус",
                "Желтый парус",
                "ТАСЯ ЗАРЯ - Topic",
            ),
            ("Маяк от Тася Заря", "Маяк (официальный клип)", "Тася Заря"),
            ("Маяк נטע רקיע", "Маяк", "נטע רקיע"),
            ("גחלילית by Mira Vale", "גחלילית", "Mira Vale"),
            ("Don't Fade, ג׳וי רום!", "Don’t Fade", "ג'וי רום"),
            ("Я Mira Vale", "Я", "Mira Vale"),
            ("Lantern Lantern Vale", "Lantern", "Lantern Vale"),
        ] {
            let original = song(title, artist);
            let mut decoy = song("Paper River", artist);
            decoy.album = Some(title.into());
            for tracks in [
                vec![decoy.clone(), song(title, "Other Band"), original.clone()],
                vec![original.clone(), decoy.clone()],
            ] {
                assert_eq!(pick(query, tracks).as_ref(), Some(&original), "{query}");
            }
            assert!(pick(query, vec![decoy]).is_none(), "{query}");
        }
    }

    #[test]
    fn repeated_single_word_title_requires_a_separate_artist_match() {
        for (title, artist, by) in [
            ("Lantern", "Mira Vale", "by"),
            ("גחלילית", "נטע רקיע", "של"),
            ("Маяк", "Тася Заря", "от"),
            ("Маяк", "Тася Заря", "в исполнении"),
        ] {
            let twice = format!("{title} {title}");
            let single = song(title, artist);
            let double = song(&twice, artist);
            let karaoke = song(&format!("{twice} (Karaoke)"), artist);
            for join in ["", by] {
                for (wanted, exact, alternate) in [
                    (title, &single, &double),
                    (twice.as_str(), &double, &single),
                ] {
                    let query = format!("{wanted} {join} {artist}");
                    let mut tracks = vec![song("Paper River", artist), karaoke.clone()];
                    assert!(pick(&query, tracks.clone()).is_none(), "{query}");
                    tracks.push(alternate.clone());
                    assert_eq!(
                        pick(&query, tracks.clone()).as_ref(),
                        Some(alternate),
                        "{query}"
                    );
                    tracks.push(exact.clone());
                    assert_eq!(pick(&query, tracks).as_ref(), Some(exact), "{query}");
                }
            }
        }
        for query in [
            "Lantern Lantern by Other Band",
            "Lantern Light by Mira Vale",
            "Lantern by Mira Mira Vale",
        ] {
            assert!(
                pick(query, vec![song("Lantern", "Mira Vale")]).is_none(),
                "{query}"
            );
        }
    }

    #[test]
    fn conflicting_title_boundaries_need_a_separator_but_duplicate_credits_are_stable() {
        let right = song("Lantern", "Mira Vale");
        let other = song("Lantern Mira", "Vale");
        let duplicate = song("Lantern (Official Audio)", "Mira Vale - Topic");
        assert!(pick("Lantern Mira Vale", vec![other.clone(), right.clone()]).is_none());
        assert_eq!(
            pick(
                "Lantern by Mira Vale",
                vec![other, duplicate, right.clone()]
            )
            .unwrap()
            .artist,
            "Mira Vale - Topic"
        );
        let wrong = song("Lantern by Mira", "Vale");
        assert_eq!(
            pick("Lantern by Mira Vale", vec![wrong, right.clone()]),
            Some(right)
        );
    }

    #[test]
    fn explicit_identifiers_are_case_sensitive_and_outrank_text_even_for_a_karaoke_pin() {
        let mut requested = song("Lantern (Karaoke)", "Mira Vale");
        requested.track_id = "qkOther0002".into();
        requested.play_uri = format!("https://music.youtube.com/watch?v={}", requested.track_id);
        for q in [&requested.track_id, &requested.play_uri] {
            let list = vec![song(q, "Other Band"), requested.clone()];
            assert_eq!(pick(q, list), Some(requested.clone()));
        }
        // A pin without a title uses its ID as its title, even after a cache-key collision.
        requested.title = requested.track_id.clone();
        assert!(pick("qkother0002", vec![requested]).is_none());
    }

    #[test]
    fn studio_credits_and_video_title_credits_are_both_supported() {
        for (query, title, artist) in [
            (
                "Lantern by Mira Vale",
                "Lantern (Official Audio)",
                "MiraValeVEVO",
            ),
            (
                "Lantern Mira Vale",
                "Mira Vale Lantern (Official Audio)",
                "Mira Vale - Topic",
            ),
            (
                "Lantern Mira Vale",
                "Mira Vale - Lantern (Official Music Video)",
                "Silver Label",
            ),
            ("Mira Vale Lantern", "Lantern — Mira Vale", "Silver Label"),
            (
                "Lantern by Mira Vale",
                "Mira Vale—Lantern (Official Audio)",
                "Silver Label",
            ),
            ("Lantern Mira Vale", "Mira Vale — Lantern", "YouTube Music"),
            (
                "Lantern by Mira Vale",
                "Lantern (feat. River North)",
                "Mira Vale, River North",
            ),
            (
                "גאות זהובה של נטע רקיע",
                "נטע רקיע - גאות זהובה (קליפ רשמי)",
                "נטע רקיע",
            ),
        ] {
            let right = song(title, artist);
            assert_eq!(
                pick(query, vec![song("Paper River", artist), right.clone()]),
                Some(right)
            );
        }
        for kind in [
            MusicProviderKind::Spotify,
            MusicProviderKind::AppleMusic,
            MusicProviderKind::HttpPlugin,
            MusicProviderKind::YouTube,
        ] {
            let mut right = song("Lantern - 2024 Remaster", "Mira Vale, River North");
            right.provider_kind = kind;
            assert_eq!(pick("Lantern Mira Vale", vec![right.clone()]), Some(right));
        }
    }

    #[test]
    fn no_missing_words_substrings_or_artist_only_substitution_for_specific_requests() {
        for (query, title, artist) in [
            ("Lantern Mira Vale", "Lanterns", "Mira Vale"),
            ("Lantern Mira Vale", "Paper Lantern", "Mira Vale"),
            (
                "Mira Vale Lantern",
                "Mira Vale — Lantern Dance",
                "Mira Vale",
            ),
            (
                "Lantern Mira Vale",
                "Paper Lantern — Mira Vale",
                "Silver Label",
            ),
            ("Jazz Mira Vale", "Paper River", "Mira Vale"),
            ("Jazz Mira Vale", "Paper River", "Other Band"),
            ("Рок Тася Заря", "Парус", "Other Band"),
            ("Jazz by Mira Vale", "Paper River", "Other Band"),
            ("Mira Vale — Chill", "Paper River", "Mira Vale"),
            ("Lantern Mira Vale", "Mira Vale — Paper River", "Mira Vale"),
            ("Lantern Mira Vale", "Lantern", "Mira Valley"),
            ("Lantern Mira Vale", "Paper River", "Other Band"),
            ("Lantern Mira Vale", "Lantern", "Mira"),
            ("Lantern by Mira Vale", "Lantern", "Other Band"),
            ("Lantern Mira", "River", "Mira"),
            ("Saffron Tide Mira Vale", "Tide", "Mira Vale"),
            ("Saffron Tide Mira Vale", "Tide Saffron", "Mira Vale"),
            ("ים נטע רקיע", "ימים", "נטע רקיע"),
            ("Маяк Тася Заря", "Маяки", "Тася Заря"),
            ("Маяк Тася Заря", "Парус", "Тася Заря"),
        ] {
            assert!(
                pick(query, vec![song(title, artist)]).is_none(),
                "{query} / {title}"
            );
        }
    }

    #[test]
    fn unrequested_variants_in_each_field_never_displace_an_original() {
        let query = "Glass Atlas Mira Vale";
        let original = song("Glass Atlas", "Mira Vale");
        let mut album_only = original.clone();
        album_only.album = Some("Late Night Karaoke Collection".into());
        for other in [
            album_only,
            song("Glass Atlas (Karaoke Version)", "Mira Vale"),
            song("Glass Atlas - קאבר", "Mira Vale"),
            song("Glass Atlas", "Mira Vale Караоке"),
            song("Glass Atlas (Cover)", "Mira Vale"),
            song("Glass Atlas (кавер)", "Mira Vale"),
            song("Glass Atlas (קריוקי)", "Mira Vale"),
        ] {
            assert_eq!(
                pick(query, vec![other.clone(), original.clone()]),
                Some(original.clone())
            );
            assert!(pick(query, vec![other]).is_none());
        }
        for version in [
            "Remix",
            "Live",
            "Instrumental",
            "Sped Up",
            "Slowed + Reverb",
        ] {
            let alternate = song(&format!("Glass Atlas ({version})"), "Mira Vale");
            assert_eq!(
                pick(query, vec![alternate, original.clone()]),
                Some(original.clone())
            );
        }
    }

    #[test]
    fn explicit_versions_and_verbatim_titles_are_not_treated_as_noise() {
        for (query, title, artist) in [
            (
                "Glass Atlas Mira Vale karaoke",
                "Glass Atlas (Karaoke Version)",
                "Mira Vale",
            ),
            (
                "Lantern by Mira Vale karaoke",
                "Lantern (Originally Performed by Mira Vale) [Karaoke Version]",
                "Sun Karaoke",
            ),
            (
                "Lantern Mira Vale karaoke",
                "Mira Vale - Lantern (Karaoke Version)",
                "Sun Karaoke",
            ),
            ("קריוקי גחלילית נטע רקיע", "גחלילית (Karaoke)", "נטע רקיע"),
            ("Маяк Тася Заря караоке", "Маяк (караоке)", "Тася Заря"),
            (
                "cover of Lantern by Mira Vale",
                "Lantern (Cover)",
                "Mira Vale",
            ),
            (
                "Lantern by Mira Vale cover",
                "Lantern (Mira Vale Cover)",
                "Silver Trio",
            ),
            ("גחלילית נטע רקיע קאבר", "גחלילית (קאבר)", "נטע רקיע"),
            (
                "גחלילית של נטע רקיע קאבר",
                "גחלילית (נטע רקיע קאבר)",
                "Silver Trio",
            ),
            ("Маяк Тася Заря кавер", "Маяк (Cover)", "Тася Заря"),
            (
                "Маяк от Тася Заря кавер",
                "Маяк (Тася Заря Cover)",
                "Silver Trio",
            ),
            ("Undercover Mira Vale", "Undercover", "Mira Vale"),
            ("Down by the Cove", "Down by the Cove", "Mira Vale"),
            ("Stand by Me", "Stand by Me", "Ben E. King"),
            ("Cover Me Mira Vale", "Cover Me", "Mira Vale"),
        ] {
            let right = song(title, artist);
            assert_eq!(
                pick(query, vec![song("Glass Atlas", "Mira Vale"), right.clone()]),
                Some(right),
                "{query}"
            );
        }
        assert!(
            pick(
                "Glass Atlas Mira Vale karaoke",
                vec![song("Glass Atlas", "Mira Vale")]
            )
            .is_none()
        );
    }

    #[test]
    fn music_voice_open_genres_do_not_relax_explicit_recordings() {
        let first = song("River", "Silver Valley");
        for request in [
            "reggae", "techno", "country", "hip hop", "sleep music", "something relaxing",
            "מזרחית", "מוזיקה רגועה לילדים", "שירי ילדים", "משהו רגוע",
            "рэп", "классика", "что-нибудь спокойное", "музыка для сна",
        ] {
            for source in [Source::Catalog, Source::Prefetch] {
                assert_eq!(ranked(request, source, vec![first.clone()]), [first.clone()], "{request}");
            }
            for source in [Source::Pinned, Source::Memory] {
                assert!(ranked(request, source, vec![first.clone()]).is_empty(), "{request}");
            }
        }
        for request in [
            "Reggae by Silver Valley", "Silver Valley — Techno", "Reggae Silver Valley",
            "מזרחית של צפון", "Классика группы Север", "North Country by Silver Valley",
        ] {
            assert!(pick(request, vec![first.clone()]).is_none(), "{request}");
        }
    }

    #[test]
    fn music_voice_artist_requests_require_the_actual_performer() {
        let first = song("Other Song", "Silver Valley Orchestra");
        let wanted = song("River", "Silver Valley");
        for query in [
            "a song by Silver Valley", "anything by Silver Valley", "something by Silver Valley",
            "hits by Silver Valley", "שיר של Silver Valley", "משהו של Silver Valley",
            "песню группы Silver Valley", "что-нибудь от Silver Valley",
        ] {
            assert_eq!(pick(query, vec![first.clone(), wanted.clone()]), Some(wanted.clone()), "{query}");
            assert!(pick(query, vec![first.clone()]).is_none(), "{query}");
        }
    }

    #[test]
    fn artist_only_broad_requests_and_provider_order_survive() {
        let first = song("Paper River", "Mira Vale - Topic");
        let second = song("Moon Orchard", "Mira Vale");
        for query in [
            "Mira Vale",
            "quiet jazz",
            "jazz for studying",
            "ג׳אז לעבודה שקטה",
            "джаз для работы",
            "chill beats",
            "soft piano",
            "lo-fi",
            "מוזיקה רגועה",
            "утренний джаз",
            "тихая музыка для сна",
        ] {
            assert_eq!(
                pick(query, vec![first.clone(), second.clone()]),
                Some(first.clone())
            );
        }
        for query in [
            "songs by Mira Vale",
            "Mira Vale music",
            "שירים של Mira Vale",
            "песни от Mira Vale",
        ] {
            let tracks = vec![song("Other Song", "Other Band"), first.clone()];
            assert_eq!(pick(query, tracks), Some(first.clone()));
        }
        let artist = song("Meadow", "Live - Topic");
        assert_eq!(pick("songs by Live", vec![artist.clone()]), Some(artist));
        for query in [
            "Mira Vale",
            "נטע רקיע",
            "Тася Заря",
            "Silver Orchard Quartet",
        ] {
            let right = song("Paper River", query);
            assert_eq!(
                pick(
                    query,
                    vec![song("Wrong Channel", "Other Band"), right.clone()]
                ),
                Some(right)
            );
        }
        let pin = song("Cozy Kitchen Jazz & Rain", "Mira Vale");
        assert_eq!(
            ranked("Cozy Kitchen Jazz", Source::Pinned, vec![pin.clone()]),
            vec![pin]
        );
        assert!(ranked("quiet jazz", Source::Pinned, vec![first]).is_empty());
    }

    #[test]
    fn titles_with_commas_and_ampersands_match_while_artist_boundaries_stay_strict() {
        for (query, title, artist) in [
            ("Row Row Row Your Boat", "Row, Row, Row Your Boat", "Raffi"),
            (
                "Row, Row, Row Your Boat by Raffi",
                "Row, Row, Row Your Boat",
                "Raffi",
            ),
            (
                "Head Shoulders Knees and Toes",
                "Head, Shoulders, Knees & Toes",
                "Super Simple Songs",
            ),
            (
                "Head, Shoulders, Knees & Toes",
                "Head, Shoulders, Knees & Toes",
                "Super Simple Songs",
            ),
            ("Hello Goodbye", "Hello, Goodbye", "The Beatles"),
            (
                "Спи моя радость усни",
                "Спи, моя радость, усни",
                "Елена Камбурова",
            ),
            ("Come, Stand by Me", "Come, Stand by Me", "Mira Vale"),
            ("Bloom by Artist B and Artist A", "Bloom", "Artist A & Artist B"),
            ("Bloom by Lee, Amber", "Bloom", "Lee & Amber"),
        ] {
            let right = song(title, artist);
            assert_eq!(pick(query, vec![right.clone()]), Some(right), "{query}");
        }
        assert!(
            pick(
                "Bloom by Lee, Amber",
                vec![song("Bloom by Lee, Amber", "Someone Else")]
            )
            .is_none()
        );
        assert!(pick("Bloom by Lee, Amber", vec![song("Bloom", "Lee Amber")]).is_none());
    }

    #[test]
    fn hebrew_and_russian_literal_preposition_titles_with_artist_match_while_competing_pairs_win() {
        for (query, title, artist) in [
            ("לילה של כוכבים נטע רקיע", "לילה של כוכבים", "נטע רקיע"),
            ("שיר של יום חולין אילנית", "שיר של יום חולין", "אילנית"),
            ("Письмо от мамы Тася Заря", "Письмо от мамы", "Тася Заря"),
            ("Standing by the River", "Standing by the River", "Mira Vale"),
            ("Sitting by the Fire", "Sitting by the Fire", "Mira Vale"),
        ] {
            let studio = song(title, artist);
            let karaoke = song(&format!("{title} (Karaoke)"), artist);
            assert_only_recording(query, &studio, &karaoke);
        }
        // A real separated pair still wins over a literal-preposition title+artist match.
        let pair = song("אור ירוק", "קו החוף");
        let literal = song("אור ירוק של קו החוף", "Another Band");
        assert_eq!(
            ranked("אור ירוק של קו החוף", Source::Catalog, vec![literal, pair.clone()]),
            vec![pair]
        );
        // Explicit performer prefixes never relax to title+artist absorption.
        assert!(
            pick(
                "Маяк группы Тихая Вода",
                vec![song("Маяк группы Тихая", "Вода")]
            )
            .is_none()
        );
    }

    #[test]
    fn memory_source_replays_broad_hits_with_full_title_coverage_only() {
        let cached = song("Kids Lullaby Bedtime Sleep Songs", "Gentle Music");
        for source in [Source::Catalog, Source::Memory] {
            assert_eq!(
                ranked("kids lullaby bedtime sleep songs", source, vec![cached.clone()]),
                vec![cached.clone()]
            );
        }
        // Unrelated stale cache entry must never hijack a broad memory query.
        assert!(
            ranked(
                "kids lullaby bedtime sleep songs",
                Source::Memory,
                vec![song("River", "Silver Valley")]
            )
            .is_empty()
        );
        // Variant tracks remain rejected in Memory broad replay.
        assert!(
            ranked(
                "kids lullaby bedtime sleep songs",
                Source::Memory,
                vec![song("Kids Lullaby Bedtime Sleep Songs (Karaoke)", "Gentle Music")]
            )
            .is_empty()
        );
    }

    #[test]
    fn wrappers_and_compilation_albums_resolve_without_breaking_literal_titles_or_variant_albums() {
        for (query, title, artist) in [
            ("the song Lantern by Mira Vale", "Lantern", "Mira Vale"),
            ("the track Lantern", "Lantern", "Mira Vale"),
            ("השיר גחלילית של נטע רקיע", "גחלילית", "נטע רקיע"),
            ("שיר גחלילית", "גחלילית", "נטע רקיע"),
            ("את השיר גחלילית", "גחלילית", "נטע רקיע"),
            ("песню Маяк от Тася Заря", "Маяк", "Тася Заря"),
            (
                "the original version of Live Forever by Oasis",
                "Live Forever",
                "Oasis",
            ),
            (
                "הגרסה המקורית של גחלילית של נטע רקיע",
                "גחלילית",
                "נטע רקיע",
            ),
            ("שיר קטן מעל הים של אור אביב", "שיר קטן מעל הים", "אור אביב"),
        ] {
            let studio = song(title, artist);
            let live = song(&format!("{title} (Live)"), artist);
            assert_only_recording(query, &studio, &live);
        }

        // Clean studio track on a Greatest Hits / Best Of compilation is accepted.
        let mut comp = song("Glass Atlas", "Mira Vale");
        comp.album = Some("Greatest Hits (Bonus Live)".into());
        assert_eq!(pick("Glass Atlas by Mira Vale", vec![comp.clone()]), Some(comp));

        // Single with edition-tagged album repeating its title is accepted.
        let mut deluxe = song("Live Forever", "Oasis");
        deluxe.album = Some("Live Forever (Deluxe Edition)".into());
        assert_eq!(
            pick("Live Forever by Oasis", vec![deluxe.clone()]),
            Some(deluxe)
        );

        // Hard variant / non-compilation / whole-album variant compilations remain rejected,
        // including singles whose album adds karaoke/live tags after repeating the title or artist.
        for bad_album in [
            "Live Sessions",
            "Late Night Karaoke Collection",
            "Greatest Hits Karaoke",
            "Greatest Hits Live",
            "Best of Covers",
            "Top Hits Remix Compilation",
            "Greatest Hits (Bonus Karaoke Track)",
            "Glass Atlas - Karaoke Version",
            "Glass Atlas (Live at Red Rocks)",
            "Mira Vale - Karaoke Edition",
        ] {
            let mut bad = song("Glass Atlas", "Mira Vale");
            bad.album = Some(bad_album.into());
            assert!(
                pick("Glass Atlas by Mira Vale", vec![bad]).is_none(),
                "{bad_album}"
            );
        }
    }

    #[test]
    fn spoken_title_equivalences_preserve_organic_rank_and_reject_variant_or_single_word_drift() {
        // 1. Medial "n" <-> "and" ("Bright N Clear" / "Rock 'n' Roll") without corrupting
        // artist names containing "N'" or karaoke embedded-credit lookups.
        let medial = song("Bright N Clear", "Mira Vale");
        let medial_quote = song("Bright 'N' Clear", "Mira Vale");
        let medial_karaoke = song("Bright N Clear (Karaoke)", "Mira Vale");
        assert_only_recording("Bright and Clear by Mira Vale", &medial, &medial_karaoke);
        assert_only_recording("Bright and Clear by Mira Vale", &medial_quote, &medial_karaoke);
        assert_eq!(
            pick("Rock and Roll by Mira Vale", vec![song("Rock 'n' Roll", "Mira Vale")]),
            Some(song("Rock 'n' Roll", "Mira Vale"))
        );
        let gnr = song("Paradise City", "Guns N' Roses");
        assert_eq!(pick("Guns N' Roses", vec![gnr.clone()]), Some(gnr.clone()));
        assert_eq!(
            pick("Paradise City Guns N' Roses", vec![gnr.clone()]),
            Some(gnr.clone())
        );
        assert_eq!(
            pick("Guns N' Roses songs", vec![song("Other", "Other Band"), gnr.clone()]),
            Some(gnr)
        );
        let snp = song("Push It", "Salt-N-Pepa");
        assert_eq!(pick("Salt-N-Pepa Push It", vec![snp.clone()]), Some(snp));
        let embedded_karaoke = song(
            "Bright N Clear (Originally Performed by Mira Vale) [Karaoke Version]",
            "Sun Karaoke",
        );
        assert_eq!(
            pick("Bright N Clear by Mira Vale karaoke", vec![embedded_karaoke.clone()]),
            Some(embedded_karaoke)
        );
        // Leading/terminal "n" is never rewritten to "and", and "and" is never dropped.
        assert!(pick("Plan and by Mira Vale", vec![song("Plan N", "Mira Vale")]).is_none());
        assert!(pick("and Sync by Mira Vale", vec![song("N Sync", "Mira Vale")]).is_none());
        assert!(pick("Fire and Rain by Mira Vale", vec![song("Fire Rain", "Mira Vale")]).is_none());

        // 2. Multi-word English singular/plural, leading articles, and small cardinals tie at
        // Match::Title so provider organic Rank #0 canonical recordings beat obscure literal covers,
        // while exact titles still win when a performer is specified.
        let canonical_plural = song("Little Meadow Ponies", "Canonical Studio Band");
        let obscure_singular = song("Little Meadow Pony", "Obscure Cover Act");
        assert_eq!(
            pick(
                "Little Meadow Pony",
                vec![canonical_plural.clone(), obscure_singular.clone()]
            ),
            Some(canonical_plural.clone())
        );
        let summer_nights = song("Summer Nights", "Coastline");
        let summer_night = song("Summer Night", "Coastline");
        assert_eq!(
            pick(
                "Summer Night by Coastline",
                vec![summer_nights, summer_night.clone()]
            ),
            Some(summer_night)
        );
        let the_harbor = song("The Harbor Light", "Coastline");
        let a_harbor = song("A Harbor Light", "Coastline");
        assert_eq!(
            pick("A Harbor Light by Coastline", vec![the_harbor, a_harbor.clone()]),
            Some(a_harbor)
        );
        let the_beatles = song("Here Comes the Sun", "The Beatles");
        let beatles = song("Here Comes the Sun", "Beatles");
        assert_eq!(
            pick(
                "Here Comes the Sun The Beatles",
                vec![beatles, the_beatles.clone()]
            ),
            Some(the_beatles)
        );

        let canonical_no_article = song("Lanterns on the Hill", "Coastline");
        let obscure_with_article = song("The Lanterns on the Hill", "Random Channel");
        assert_eq!(
            pick(
                "The Lanterns on the Hill",
                vec![canonical_no_article.clone(), obscure_with_article]
            ),
            Some(canonical_no_article.clone())
        );
        assert_eq!(
            ranked(
                "The Lanterns on the Hill by Coastline",
                Source::Memory,
                vec![canonical_no_article.clone()]
            ),
            vec![canonical_no_article]
        );

        let canonical_digit = song("5 Little River Otters", "Coastline");
        let obscure_word = song("Five Little River Otters", "Random Channel");
        assert_eq!(
            pick(
                "Five Little River Otters",
                vec![canonical_digit.clone(), obscure_word]
            ),
            Some(canonical_digit)
        );
        assert_eq!(
            pick("Nine to Five by Mira Vale", vec![song("9 to 5", "Mira Vale")]),
            Some(song("9 to 5", "Mira Vale"))
        );
        assert_eq!(
            pick(
                "The Lanterns on the Hill by Coastline",
                vec![song("Lanterns on the Hill", "CoastlineVEVO")]
            ),
            Some(song("Lanterns on the Hill", "CoastlineVEVO"))
        );
        // Broad genre queries must not be hijacked or emptied by plural-folded track titles.
        let calm = song("Soft Guitar", "Calm Trio");
        assert_eq!(
            pick("chill beats", vec![calm.clone(), song("Chill Beat", "Random Act")]),
            Some(calm.clone())
        );
        assert_eq!(
            pick("love songs", vec![song("Love Song", "Random Act")]),
            Some(song("Love Song", "Random Act"))
        );
        // Collaborations with an exact title beat a solo plural variant, and pinned plural
        // tracks never preempt a live exact-title search.
        let collab_exact = song("Summer Night", "Coastline & Mira Vale");
        assert_eq!(
            pick(
                "Summer Night by Coastline",
                vec![song("Summer Nights", "Coastline"), collab_exact.clone()]
            ),
            Some(collab_exact)
        );
        assert!(
            ranked(
                "Summer Night by Coastline",
                Source::Pinned,
                vec![
                    song("Summer Nights", "Coastline"),
                    song("Coastline - Summer Nights", "Silver Label"),
                    song("Coastline Summer Nights", "Coastline"),
                ]
            )
            .is_empty()
        );
        // Normalized exact-noun titles outrank plural-inflected titles (including embedded uploads).
        assert_eq!(
            pick(
                "The Summer Night by Coastline",
                vec![
                    song("Coastline - Summer Nights", "Silver Label"),
                    song("Summer Nights", "Coastline"),
                    song("Summer Night", "Coastline"),
                ]
            ),
            Some(song("Summer Night", "Coastline"))
        );
        assert_eq!(
            edition_fallback(
                "The Summer Night by Coastline",
                vec![
                    song("Summer Nights (Dance Party Version)", "Coastline"),
                    song("Summer Night (Dance Party Version)", "Coastline"),
                ]
            ),
            Some(song("Summer Night (Dance Party Version)", "Coastline"))
        );
        // Misheard prefers exact plain over plural plain and plain over edition.
        assert_eq!(
            misheard(
                "Summer Night by Costalinen",
                vec![
                    song("Summer Nights", "Coastline"),
                    song("Summer Night", "Coastline")
                ]
            ),
            Some(song("Summer Night", "Coastline"))
        );
        // Requesting the original/studio version refuses re-recording editions in both
        // `edition_fallback` and `misheard`, and conflicting credits block `edition_fallback`.
        let rerecording = song("Starlight Story (Mira's Version)", "Mira Vale");
        assert!(
            edition_fallback(
                "the original version of Starlight Story by Mira Vale",
                vec![rerecording.clone()]
            )
            .is_none()
        );
        assert!(
            misheard(
                "the original version of Starlight Story by Miras Vale",
                vec![rerecording]
            )
            .is_none()
        );
        assert!(
            edition_fallback(
                "Harbor Light Silver Valley",
                vec![
                    song("Harbor", "Light Silver Valley"),
                    song("Harbor Light (Dance Party Version)", "Silver Valley"),
                ]
            )
            .is_none()
        );
        // Edition recovery also works on non-YouTube providers (Spotify / Apple Music).
        let mut spotify_edition = song("Starlight Story (Mira's Version)", "Mira Vale");
        spotify_edition.provider_kind = MusicProviderKind::Spotify;
        assert_eq!(
            edition_fallback("Starlight Story by Mira Vale", vec![spotify_edition.clone()]),
            Some(spotify_edition)
        );

        // Single-core-word titles stay strictly exact (no plural, cardinal, or article folding),
        // pronouns never inflect ("I'm Your" != "I'm Yours"), and trailing articles never leak
        // from an adjacent artist name like "The Band".
        for (query, title, artist) in [
            ("Lantern by Mira Vale", "Lanterns", "Mira Vale"),
            ("One by Mira Vale", "1", "Mira Vale"),
            ("The Night by Mira Vale", "Night", "Mira Vale"),
            ("I'm Yours", "I'm Your", "Mira Vale"),
            ("Little Meadow Pony", "Little Meadows Ponies", "Mira Vale"),
            ("Lanterns on the Hill The Band", "Lanterns on the Hill", "Band"),
        ] {
            assert!(pick(query, vec![song(title, artist)]).is_none(), "{query} / {title}");
        }

        // 3. Strict `ranked` never accepts edition parentheticals (so earlier stages cannot
        // displace a plain original in another stage); `edition_fallback` accepts ONLY
        // allowlisted artist-verified benign editions and rejects variants, arrangements,
        // non-owner possessives, and title-only lookups.
        let edition = song("Little Meadow Ponies (Dance Party Version)", "Coastline");
        let plain = song("Little Meadow Ponies", "Coastline");
        assert!(pick("Little Meadow Pony, by Coastline", vec![edition.clone()]).is_none());
        assert_eq!(
            pick(
                "Little Meadow Pony, by Coastline",
                vec![edition.clone(), plain.clone()]
            ),
            Some(plain.clone())
        );
        assert_eq!(
            edition_fallback("Little Meadow Pony, by Coastline", vec![edition.clone()]),
            Some(edition.clone())
        );
        assert_eq!(
            edition_fallback(
                "Starlight Story by Mira Vale",
                vec![song("Starlight Story (Mira's Version)", "Mira Vale")]
            ),
            Some(song("Starlight Story (Mira's Version)", "Mira Vale"))
        );
        // Non-owner possessive and title-only lookups stay rejected.
        assert!(
            edition_fallback(
                "Starlight Story by Coastline",
                vec![song("Starlight Story (Mira's Version)", "Coastline")]
            )
            .is_none()
        );
        assert!(edition_fallback("Little Meadow Pony", vec![edition.clone()]).is_none());
        // Recording variants, genre/instrument arrangements, localized instrumentals, and parts stay rejected.
        for rejected in [
            "Little Meadow Ponies (Karaoke Version)",
            "Little Meadow Ponies (Live Version)",
            "Little Meadow Ponies (Acoustic Version)",
            "Little Meadow Ponies (Remix Version)",
            "Little Meadow Ponies (Lo-Fi Version)",
            "Little Meadow Ponies (8-Bit Version)",
            "Little Meadow Ponies (Violin Version)",
            "Little Meadow Ponies (Orchestra Version)",
            "Little Meadow Ponies (Music Box Version)",
            "Little Meadow Ponies (Stripped Version)",
            "Little Meadow Ponies (Hip-Hop Version)",
            "Little Meadow Ponies (Phonk Edit)",
            "Little Meadow Ponies (Инструментальная версия)",
            "Little Meadow Ponies (Ускоренная версия)",
            "Little Meadow Ponies (גרסה אינסטרומנטלית)",
            "Little Meadow Ponies (Piano Version)",
            "Little Meadow Ponies (Lullaby Version)",
            "Little Meadow Ponies (Dubstep Version)",
            "Little Meadow Ponies (Extended Version)",
            "Little Meadow Ponies (Demo Version)",
            "Little Meadow Ponies (Dubstep)",
            "Little Meadow Ponies (Part 2)",
            "Other Meadow Ponies (Dance Party Version)",
        ] {
            assert!(
                edition_fallback(
                    "Little Meadow Pony by Coastline",
                    vec![song(rejected, "Coastline")]
                )
                .is_none(),
                "must reject {rejected}"
            );
        }
        // Misheard artist recovery handles plural + allowlisted edition and prefers plain over edition.
        assert_eq!(
            misheard("Little Meadow Pony by Costalinen", vec![edition.clone()]),
            Some(edition.clone())
        );
        assert_eq!(
            misheard("Little Meadow Pony by Costalinen", vec![edition, plain.clone()]),
            Some(plain)
        );
    }

    #[test]
    fn trailing_song_wrappers_ddex_dash_tails_and_named_kids_brands_match_without_weakening_guards() {
        // 1. Trailing "song" / "track" wrappers resolve when >= 2 core words remain,
        // both title-only and before an explicit artist connector, while literal titles win first.
        let shark = song("Baby Shark", "Pinkfong");
        let birthday = song("Happy Birthday", "Super Simple Songs");
        let wheels = song("Wheels on the Bus", "CoComelon");
        assert_eq!(pick("Baby Shark song", vec![shark.clone()]), Some(shark.clone()));
        assert_eq!(
            pick("The Happy Birthday song", vec![birthday.clone()]),
            Some(birthday.clone())
        );
        assert_eq!(
            pick("Baby Shark song by Pinkfong", vec![shark.clone()]),
            Some(shark.clone())
        );
        assert_eq!(
            pick("Wheels on the Bus track by CoComelon", vec![wheels.clone()]),
            Some(wheels.clone())
        );
        // Russian nominative wrapper ("песня Маяк") resolves cleanly.
        let beacon = song("Маяк", "Тася Заря");
        assert_eq!(pick("песня Маяк", vec![beacon.clone()]), Some(beacon));

        // Literal "... Song" tracks win directly over stripped matches, and 1-core-word titles
        // ("The Happy Song", "Love Song", "The Duck Song") NEVER strip "song" to match a shorter title.
        let literal_song = song("Little Meadow Song", "Coastline");
        let shorter = song("Little Meadow", "Coastline");
        assert_eq!(
            pick("Little Meadow Song", vec![shorter.clone(), literal_song.clone()]),
            Some(literal_song)
        );
        assert!(pick("The Happy Song", vec![song("Happy", "Mira Vale")]).is_none());
        assert!(pick("The Duck Song", vec![song("Duck", "Mira Vale")]).is_none());
        assert!(pick("Love Song by Mira Vale", vec![song("Love", "Mira Vale")]).is_none());
        // Wrong artist and unrequested karaoke variants remain rejected even after wrapper stripping.
        assert!(
            pick("Baby Shark song by Pinkfong", vec![song("Baby Shark", "Other Band")]).is_none()
        );
        assert!(
            pick(
                "Baby Shark song",
                vec![song("Baby Shark (Karaoke)", "Pinkfong")]
            )
            .is_none()
        );
        // Trailing "song" also reaches edition_fallback / misheard when no plain original exists.
        let shark_ed = song("Baby Shark (Dance Party Version)", "Pinkfong");
        assert_eq!(
            edition_fallback("Baby Shark song by Pinkfong", vec![shark_ed.clone()]),
            Some(shark_ed)
        );

        // 2. DDEX `" - From \"Movie\""`, `" - מתוך ..."`, `" - Single Version"` and named kids
        // brands with `" - "` titles match cleanly while variants stay rejected.
        let ost_dash = song("How Far I'll Go - From \"Moana\"", "Auli'i Cravalho");
        let ost_remix = song("How Far I'll Go - From \"Moana\" Remix", "Auli'i Cravalho");
        assert_only_recording("How Far I'll Go", &ost_dash, &ost_remix);
        assert_only_recording("How Far I'll Go by Auli'i Cravalho", &ost_dash, &ost_remix);

        let he_ost = song("האוטו שלנו - מתוך התוכנית", "הופ! ילדות ישראלית");
        let he_karaoke = song("האוטו שלנו (קריוקי)", "הופ! ילדות ישראלית");
        assert_only_recording("האוטו שלנו", &he_ost, &he_karaoke);
        assert_only_recording("האוטו שלנו של הופ ילדות ישראלית", &he_ost, &he_karaoke);

        let kids_single = song("Five Little Ducks - Single Version", "CoComelon");
        let kids_cover = song("Five Little Ducks - Cover", "CoComelon");
        assert_only_recording("Five Little Ducks by CoComelon", &kids_single, &kids_cover);
    }
}
