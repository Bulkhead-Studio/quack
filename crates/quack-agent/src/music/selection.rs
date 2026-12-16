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
    Prefetch,
    Memory,
    Pinned,
}

pub(super) fn search_limit(kind: MusicProviderKind) -> usize {
    // WEB_REMIX ranks album-browse rows ahead of direct hits before truncation.
    // Retain the full bounded shortlist for the title/artist check.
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
    ExactPair,
    SeparatedPair,
    Identifier,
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
    for phrase in ["בהופעה חיה", "הופעה חיה", "живое исполнение", "живой звук"]
    {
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

fn artist_link(word: &str) -> bool {
    matches!(
        word,
        "by" | "של" | "מאת" | "בביצוע" | "от" | "исполняет" | "группы"
    )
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

fn complete_pair(query: &[String], title: &[String], artist: &[String]) -> Option<Match> {
    // INVARIANT: never use the same occurrence for both title and artist. Only
    // collapse a doubled single-word title after a complete artist match.
    if title.is_empty() || artist.is_empty() {
        return None;
    }
    for requested in titles_for(query, artist) {
        if requested == title {
            return Some(if query.len() > title.len() + artist.len() {
                Match::SeparatedPair
            } else {
                Match::ExactPair
            });
        }
        if matches!((requested, title), ([a, b], [c]) | ([c], [a, b]) if a == b && b == c) {
            return Some(Match::RepeatedTitle);
        }
    }
    None
}

fn fields(query: &[String], title: &[String], artist: &[String]) -> Match {
    if query.is_empty() || title.is_empty() {
        return Match::Broad;
    }
    if let Some(quality) = complete_pair(query, title, artist) {
        return quality;
    }
    // The artist field may contain multiple credits or a bilingual channel name.
    if query
        .strip_prefix(title)
        .is_some_and(|rest| artist_matches(artist, after_link(rest)))
        || query
            .strip_suffix(title)
            .is_some_and(|rest| artist_matches(artist, rest))
    {
        Match::TitleAndArtist
    } else if query == title {
        Match::Title
    } else if query == artist {
        Match::Artist
    } else if artist_matches(artist, query) {
        Match::ArtistPhrase
    } else {
        Match::Broad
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

fn without_version(words: &[String]) -> Vec<String> {
    words
        .iter()
        .filter(|w| version(w).is_none() && !matches!(w.as_str(), "version" | "версия" | "גרסת"))
        .cloned()
        .collect()
}

fn artist_request(query: &[String]) -> Option<&[String]> {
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

const SEPARATORS: [&str; 4] = [" - ", "—", "–", "|"];

fn broad(query: &[String], raw: &str) -> bool {
    if is_valid_youtube_video_id(raw)
        || SEPARATORS.iter().any(|sep| raw.contains(sep))
        || query.iter().any(|w| artist_link(w) || w == "исполнении")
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
        "jazz",
        "rock",
        "pop",
        "lofi",
        "classical",
        "chill",
        "relaxing",
        "workout",
        "piano",
        "listening",
        "ambient",
        "folk",
        "blues",
        "מוזיקה",
        "מוסיקה",
        "מוזיקת",
        "שירים",
        "פלייליסט",
        "גאז",
        "רוק",
        "פופ",
        "музыка",
        "музыку",
        "песни",
        "плейлист",
        "джаз",
        "рок",
        "поп",
    ];
    let broad_word = |w: &String| OPEN_ENDED.contains(&w.as_str());
    // A genre followed by two unknown words could be the title of a
    // specific song. Require a genre ending or an explicit purpose.
    query.last().is_some_and(broad_word)
        || matches!(query, [a, b] if broad_word(a) || matches!(b.as_str(), "song" | "track" | "video"))
        || matches!(query, [.., a, b] if matches!((a.as_str(), b.as_str()), ("hip", "hop") | ("lo", "fi")))
        || query.windows(2).any(|p| {
            broad_word(&p[0])
                && matches!(
                    p[1].as_str(),
                    "for" | "to" | "для" | "לעבודה" | "לשינה" | "לילדים" | "ללימודים"
                )
        })
}

/// A label can upload "Artist — Title" under its own channel. Match the two
/// explicit credits instead of treating the channel as the performer.
fn embedded(query: &[String], raw: &str, requested_version: bool) -> bool {
    let part = |s: &str| {
        let w = words(&normalize_lyrics_text(s));
        if requested_version {
            without_version(&w)
        } else {
            w
        }
    };
    SEPARATORS.iter().any(|sep| {
        raw.split_once(sep).is_some_and(|(a, b)| {
            let (a, b) = (part(a), part(b));
            complete_pair(query, &a, &b).is_some() || complete_pair(query, &b, &a).is_some()
        })
    })
}

/// Match credits in karaoke and cover titles without weakening literal titles
/// such as "Cover Me". The caller has already verified the version marker.
fn version_match(base: &[String], clean_title: &str, artist: &[String]) -> Match {
    let canonical = clean_title
        .to_lowercase()
        .replace("originally performed by", "");
    let mut evidence = fields(base, &without_version(&words(&canonical)), artist);
    if let Some((main, credit)) = canonical.split_once(['(', '[']) {
        let main = words(main);
        evidence = evidence.max(fields(base, &main, artist));
        if complete_pair(base, &main, &without_version(&words(credit))).is_some() {
            evidence = evidence.max(Match::EmbeddedCredits);
        }
    }
    evidence.min(Match::TitleAndArtist)
}

/// Return suitable candidates in confidence order, preserving provider order on ties.
/// Pins and durable history are not search results for an open-ended request.
pub(super) fn ranked(query: &str, source: Source, tracks: Vec<MusicTrack>) -> Vec<MusicTrack> {
    if tracks.is_empty() && !matches!(source, Source::Catalog) {
        return tracks;
    }
    let raw = query.trim();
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
        .map(|(artist, title)| (words(artist), words(title)))
        .filter(|(a, t)| !a.is_empty() && !t.is_empty());
    let query = if let Some((artist, title)) = &separated {
        [title.as_slice(), &["by".to_string()], artist.as_slice()].concat()
    } else {
        words(raw)
    };
    let requested: Vec<_> = query.iter().filter_map(|w| version(w)).collect();
    let unmarked = (!requested.is_empty()).then(|| without_version(&query));
    let base = match unmarked.as_deref() {
        Some([of, rest @ ..]) if of == "of" => rest,
        Some(words) => words,
        None => query.as_slice(),
    };
    let wanted_artist = artist_request(&query);
    let is_broad = broad(&query, raw);
    let mut open_ended = matches!(source, Source::Catalog | Source::Prefetch)
        && is_broad
        && !requested.iter().any(|v| matches!(*v, "karaoke" | "cover"));
    let count = tracks.len();
    let kind = tracks
        .first()
        .map_or("unknown", |t| t.provider_kind.as_str());
    let mut variants = 0;
    let mut matches = Vec::new();
    let mut first_credit = None;
    let mut ambiguous = false;
    let mut first_title_hits = 0;
    let mut first_artist_hits = 0;
    for (index, track) in tracks.into_iter().enumerate() {
        if identifier {
            if raw == track.track_id || raw == track.play_uri {
                matches.push((Match::Identifier, index, track));
            }
            continue;
        }
        let title = words(&track.title);
        let artist = words(&track.artist);
        if index == 0 {
            first_title_hits = query.iter().filter(|w| title.contains(w)).count();
            first_artist_hits = query.iter().filter(|w| artist.contains(w)).count();
        }
        let (clean_title, clean_artist) = if is_youtube_provider(track.provider_kind) {
            clean_youtube_track_metadata(&track.title, &track.artist)
        } else {
            (normalize_lyrics_text(&track.title), track.artist.clone())
        };
        let clean = words(&clean_title);
        let credit = words(&clean_artist);
        let credits = crate::lyrics::split_raw_artists(&clean_artist)
            .iter()
            .map(|name| words(name))
            .collect::<Vec<_>>();
        // A genre can itself be a song name. A known artist at the other end
        // rules out falling back to an arbitrary result for the entire batch.
        let anchored = titles_for(&query, &credit).next().is_some();
        open_ended &= !anchored && query != credit && query != clean;
        let album = words(track.album.as_deref().unwrap_or(""));
        let offered: Vec<_> = title
            .iter()
            .chain(&artist)
            .chain(&album)
            .filter_map(|w| version(w))
            .collect();
        let extra = offered.iter().filter(|v| !requested.contains(v));
        if extra.clone().any(|v| !matches!(*v, "live" | "remix")) {
            variants += 1;
            continue;
        }
        let alternate = extra.count() > 0;
        let missing = requested.iter().any(|v| !offered.contains(v));

        let mut evidence = fields(&query, &title, &artist).max(fields(&query, &clean, &credit));
        for component in &credits {
            // An explicit co-credit counts as a performer. A substring of an
            // unrelated longer band name is never an alternate performer.
            evidence = evidence.max(fields(&query, &clean, component).min(Match::TitleAndArtist));
        }
        if wanted_artist.is_some_and(|q| artist_matches(&credit, q)) {
            evidence = evidence.max(Match::Artist);
        }
        // Video titles sometimes repeat the channel credit without a dash.
        if anchored {
            for song in titles_for(&clean, &credit) {
                if let Some(quality) = complete_pair(&query, song, &credit) {
                    evidence = evidence.max(quality.min(Match::EmbeddedCredits));
                }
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
        {
            evidence = evidence.max(Match::TitlePhrase);
        }
        if !requested.is_empty() && !missing {
            evidence = evidence.max(version_match(base, &clean_title, &credit));
        }
        if embedded(base, &track.title, !requested.is_empty()) {
            evidence = evidence.max(Match::EmbeddedCredits);
        }
        if separated.is_some() && evidence < Match::RepeatedTitle {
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
        if quality == Match::ExactPair {
            ambiguous |= first_credit.as_ref().is_some_and(|other| other != &credit);
            first_credit = Some(credit);
        }
        matches.push((quality, index, track));
    }
    // Only a stronger, explicitly separated match may resolve conflicting
    // assignments of the same words to different songs and performers.
    matches.retain(|(quality, _, _)| {
        (*quality != Match::Broad || open_ended) && (!ambiguous || *quality > Match::ExactPair)
    });
    matches.sort_by_key(|(quality, _, _)| Reverse(*quality));
    let source = match source {
        Source::Catalog => "catalog",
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
        rejected_variants = variants,
        conflicting_credits = ambiguous,
        accepted = matches.len(),
        selected_rank = matches.first().map_or(0, |(_, index, _)| index + 1);
        "Evaluated music candidates"
    );
    matches.into_iter().map(|(_, _, track)| track).collect()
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
}
