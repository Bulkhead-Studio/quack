// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Free, keyless synced lyrics lookup for Apple Music / Spotify / AirPlay via LRCLIB.
//!
//! Queries `GET https://lrclib.net/api/get` (passing `artist_name`, `track_name`, optional
//! `album_name` and `duration`) and falls back to `GET https://lrclib.net/api/search` with
//! normalized punctuation/remaster matching when `/api/get` returns 404 or lacks synced lyrics.
//! Falls back cleanly to plain lyrics or `None` when instrumental, missing, or offline so the
//! Now Playing UI never surfaces an error.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_LRCLIB_BASE_URL: &str = "https://lrclib.net";
pub const DEFAULT_LYRICS_TIMEOUT: Duration = Duration::from_secs(4);
const UNSYNCED_LINE_STEP_MS: u64 = 4_000;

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

/// Resolved lyrics payload (`synced == true` for timestamped LRC, `false` for plain fallback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedLyrics {
    pub synced: bool,
    pub lines: Vec<LyricLine>,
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
/// For unsynced `plainLyrics` where every line carries `at_ms == 0`, advances smoothly through
/// the lyrics by playback time instead of pinning permanently on line 0 or the final line.
pub fn active_lyric_window(lines: &[LyricLine], position_ms: u64) -> LyricWindow {
    if lines.is_empty() {
        return LyricWindow::default();
    }
    if lines.len() > 1 && lines.iter().all(|l| l.at_ms == 0) {
        let cur = ((position_ms / UNSYNCED_LINE_STEP_MS) as usize).min(lines.len() - 1);
        return LyricWindow {
            prev_line: cur.checked_sub(1).and_then(|i| lines.get(i)).map(|l| l.text.clone()),
            current_line: lines.get(cur).map(|l| l.text.clone()),
            next_line: lines.get(cur + 1).map(|l| l.text.clone()),
            next_line_2: lines.get(cur + 2).map(|l| l.text.clone()),
        };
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

/// Normalize a track title or artist name for fuzzy LRCLIB search matching:
/// strips remaster/deluxe/edition tags and collapses punctuation (e.g. `"Wings for Marie, Pt. 1"`
/// and `"Wings for Marie (Pt 1)"` both normalize to `"wings for marie pt 1"`).
pub fn normalize_lyrics_text(raw: &str) -> String {
    let stripped = strip_edition_suffixes(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = true;
    for ch in stripped.chars() {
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
        let lower = tail.to_ascii_lowercase();
        if [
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

    // Strip parenthetical / bracketed noise tags like "(Remastered 2019)" or "(feat. ...)".
    // Keep meaningful part markers like "(Pt 1)" / "(Part 2)" so part numbers still match.
    let mut out = String::with_capacity(base.len());
    let mut chars = base.chars().peekable();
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
            let lower = inner.to_ascii_lowercase();
            let is_noise = [
                "remaster",
                "deluxe",
                "edition",
                "radio edit",
                "single version",
                "album version",
                "bonus track",
                "explicit",
                "clean",
                "feat.",
                "feat ",
                "ft.",
                "ft ",
                "mono",
                "stereo",
            ]
            .iter()
            .any(|kw| lower.contains(kw));
            if !is_noise {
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
    let total_ms = duration_secs.filter(|&d| d > 0).map(|d| d.saturating_mul(1_000));
    let count = texts.len() as u64;
    let lines = texts
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            let at_ms = match total_ms {
                Some(dur_ms) if count > 1 => (idx as u64).saturating_mul(dur_ms) / count,
                _ => 0,
            };
            LyricLine { at_ms, text }
        })
        .collect();
    Some(SyncedLyrics {
        synced: false,
        lines,
    })
}

fn parse_lrclib_record(v: &Value, duration_secs: Option<u64>) -> Option<SyncedLyrics> {
    if v.get("instrumental").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    if let Some(synced_raw) = v.get("syncedLyrics").and_then(Value::as_str) {
        let lines = parse_lrc(synced_raw);
        if !lines.is_empty() {
            return Some(SyncedLyrics {
                synced: true,
                lines,
            });
        }
    }
    if let Some(plain_raw) = v.get("plainLyrics").and_then(Value::as_str) {
        let dur = duration_secs.or_else(|| {
            v.get("duration")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| d.round() as u64)
        });
        return build_plain_lyrics(plain_raw, dur);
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

fn select_best_search_match(candidates: &[Value], query: &LyricsQuery<'_>) -> Option<SyncedLyrics> {
    let want_artist = normalize_lyrics_text(query.artist);
    let want_title = normalize_lyrics_text(query.title);
    let want_album = query
        .album
        .map(normalize_lyrics_text)
        .filter(|s| !s.is_empty());
    if want_artist.is_empty() || want_title.is_empty() {
        return None;
    }

    let mut best: Option<(i32, SyncedLyrics)> = None;
    for candidate in candidates {
        if candidate
            .get("instrumental")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let cand_artist = candidate
            .get("artistName")
            .and_then(Value::as_str)
            .map(normalize_lyrics_text)
            .unwrap_or_default();
        let cand_title = candidate
            .get("trackName")
            .or_else(|| candidate.get("name"))
            .and_then(Value::as_str)
            .map(normalize_lyrics_text)
            .unwrap_or_default();
        if cand_artist.is_empty() || cand_title.is_empty() {
            continue;
        }

        // Artist must match (exact, substring, or strong token match).
        let artist_score = if cand_artist == want_artist {
            50
        } else if cand_artist.contains(&want_artist) || want_artist.contains(&cand_artist) {
            35
        } else if token_overlap_ratio(&want_artist, &cand_artist) >= 0.75 {
            25
        } else {
            continue;
        };

        // Title must match closely after punctuation/edition normalization.
        let title_score = if cand_title == want_title {
            80
        } else if token_overlap_ratio(&want_title, &cand_title) >= 0.75 {
            55
        } else if cand_title.contains(&want_title) || want_title.contains(&cand_title) {
            40
        } else {
            continue;
        };

        let Some(lyrics) = parse_lrclib_record(candidate, query.duration_secs) else {
            continue;
        };

        let mut score = artist_score + title_score;
        if lyrics.synced {
            score += 100;
        }
        if let Some(ref album) = want_album {
            let cand_album = candidate
                .get("albumName")
                .and_then(Value::as_str)
                .map(normalize_lyrics_text)
                .unwrap_or_default();
            if !cand_album.is_empty() && (cand_album == *album || cand_album.contains(album) || album.contains(&cand_album)) {
                score += 15;
            }
        }
        if let (Some(want_dur), Some(cand_dur)) = (
            query.duration_secs.filter(|&d| d > 0),
            candidate
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite() && *d > 0.0),
        ) {
            let diff = (cand_dur.round() as i64 - want_dur as i64).abs();
            if diff <= 3 {
                score += 40;
            } else if diff <= 10 {
                score += 20;
            } else if diff <= 20 {
                score += 5;
            } else if lyrics.synced && diff > 30 {
                // Reject synced LRC from a wildly different cut (e.g. radio edit vs album track).
                continue;
            } else {
                score -= 25;
            }
        }

        if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
            best = Some((score, lyrics));
        }
    }
    best.map(|(_, lyrics)| lyrics)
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
) -> Option<SyncedLyrics> {
    let url = format!("{base}/api/search");
    let resp = client.get(&url).query(params).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let list = read_bounded_json(resp, MAX_LYRICS_JSON_BYTES).await?;
    let candidates = list.as_array()?;
    select_best_search_match(candidates, query)
}

/// Fetch synced (or plain fallback) lyrics from LRCLIB (`base_url` defaults to `https://lrclib.net`).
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

/// Fetch synced (or plain fallback) lyrics using full metadata (`artist`, `title`, optional `album`
/// and `duration_secs`), falling back from `/api/get` to `/api/search` when needed.
pub async fn fetch_synced_lyrics_for(
    base_url: Option<&str>,
    query: &LyricsQuery<'_>,
) -> Result<Option<SyncedLyrics>, String> {
    let artist = query.artist.trim();
    let title = query.title.trim();
    if artist.is_empty() || title.is_empty() {
        return Ok(None);
    }
    let album = query.album.map(str::trim).filter(|s| !s.is_empty());
    let duration_secs = query.duration_secs.filter(|&d| d > 0);
    let normalized_query = LyricsQuery {
        artist,
        title,
        album,
        duration_secs,
    };

    ensure_rustls_crypto_provider();
    let client = match reqwest::Client::builder()
        .timeout(DEFAULT_LYRICS_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ProjectQuack/0.3 (LRCLIB client)")
        .build()
    {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let base = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LRCLIB_BASE_URL)
        .trim_end_matches('/');

    // 1. Exact lookup via /api/get (passing album_name & duration when available).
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
    let mut plain_fallback: Option<SyncedLyrics> = None;
    let get_url = format!("{base}/api/get");
    if let Ok(resp) = client.get(&get_url).query(&get_params).send().await
        && resp.status().is_success()
        && let Some(v) = read_bounded_json(resp, MAX_LYRICS_JSON_BYTES).await
    {
        if v.get("instrumental").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        if let Some(parsed) = parse_lrclib_record(&v, duration_secs) {
            if parsed.synced {
                return Ok(Some(parsed));
            }
            plain_fallback = Some(parsed);
        }
    }

    // 2. Fallback to /api/search with structured artist + track params.
    if let Some(found) = query_lrclib_search(
        &client,
        base,
        &[("artist_name", artist), ("track_name", title)],
        &normalized_query,
    )
    .await
    {
        if found.synced {
            return Ok(Some(found));
        }
        if plain_fallback.is_none() {
            plain_fallback = Some(found);
        }
    }

    // 3. Fallback to /api/search?q=... with normalized punctuation/edition title
    //    (e.g. "Wings for Marie, Pt. 1" -> "tool wings for marie pt 1").
    let norm_artist = normalize_lyrics_text(artist);
    let norm_title = normalize_lyrics_text(title);
    if !norm_artist.is_empty() && !norm_title.is_empty() {
        let free_q = format!("{norm_artist} {norm_title}");
        if let Some(found) =
            query_lrclib_search(&client, base, &[("q", free_q.as_str())], &normalized_query).await
        {
            if found.synced {
                return Ok(Some(found));
            }
            if plain_fallback.is_none() {
                plain_fallback = Some(found);
            }
        }
    }

    Ok(plain_fallback)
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
        assert_eq!(plain.lines.len(), 3);
        // Unsynced plainLyrics advance smoothly instead of pinning forever on line 0 or jumping to end.
        let p0 = active_lyric_window(&plain.lines, 0);
        assert_eq!(p0.current_line.as_deref(), Some("Line one"));
        assert_eq!(p0.next_line.as_deref(), Some("Line two"));
        assert_eq!(p0.next_line_2.as_deref(), Some("Line three"));
        let p1 = active_lyric_window(&plain.lines, 4_500);
        assert_eq!(p1.prev_line.as_deref(), Some("Line one"));
        assert_eq!(p1.current_line.as_deref(), Some("Line two"));
        assert_eq!(p1.next_line.as_deref(), Some("Line three"));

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

        // Plain lyrics with duration spread timestamps proportionally while staying synced == false.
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
        assert_eq!(plain_dur.lines[0].at_ms, 0);
        assert_eq!(plain_dur.lines[1].at_ms, 30_000);
        assert_eq!(plain_dur.lines[2].at_ms, 60_000);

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
}
