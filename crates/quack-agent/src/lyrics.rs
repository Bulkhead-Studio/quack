// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Free, keyless synced lyrics lookup for Apple Music / Spotify / AirPlay via LRCLIB.
//!
//! Queries `GET https://lrclib.net/api/get?artist_name=...&track_name=...` with a bounded
//! 4 s timeout. Falls back cleanly to plain lyrics or `None` when instrumental, missing,
//! or offline so the Now Playing UI never surfaces an error.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_LRCLIB_BASE_URL: &str = "https://lrclib.net";
pub const DEFAULT_LYRICS_TIMEOUT: Duration = Duration::from_secs(4);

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
pub fn active_lyric_window(lines: &[LyricLine], position_ms: u64) -> LyricWindow {
    if lines.is_empty() {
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

/// Fetch synced (or plain fallback) lyrics from LRCLIB (`base_url` defaults to `https://lrclib.net`).
/// Never surfaces offline/404/instrumental failures as UI errors — returns `Ok(None)` cleanly.
pub async fn fetch_synced_lyrics(
    base_url: Option<&str>,
    artist: &str,
    title: &str,
) -> Result<Option<SyncedLyrics>, String> {
    let artist = artist.trim();
    let title = title.trim();
    if artist.is_empty() || title.is_empty() {
        return Ok(None);
    }

    ensure_rustls_crypto_provider();
    let client = match reqwest::Client::builder()
        .timeout(DEFAULT_LYRICS_TIMEOUT)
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
    let url = format!("{base}/api/get");

    let Ok(resp) = client
        .get(&url)
        .query(&[("artist_name", artist), ("track_name", title)])
        .send()
        .await
    else {
        return Ok(None);
    };
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(v) = resp.json::<Value>().await else {
        return Ok(None);
    };
    if v.get("instrumental").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(None);
    }

    if let Some(synced_raw) = v.get("syncedLyrics").and_then(Value::as_str) {
        let lines = parse_lrc(synced_raw);
        if !lines.is_empty() {
            return Ok(Some(SyncedLyrics {
                synced: true,
                lines,
            }));
        }
    }

    if let Some(plain_raw) = v.get("plainLyrics").and_then(Value::as_str) {
        let lines: Vec<LyricLine> = plain_raw
            .lines()
            .map(|l| sanitize_text(l.trim(), 200))
            .filter(|l| !l.is_empty())
            .map(|text| LyricLine { at_ms: 0, text })
            .collect();
        if !lines.is_empty() {
            return Ok(Some(SyncedLyrics {
                synced: false,
                lines,
            }));
        }
    }

    Ok(None)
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
                    let (status, body) = if first.contains("track_name=Synced") {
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
                                "plainLyrics": "Line one\nLine two\n"
                            })
                            .to_string(),
                        )
                    } else if first.contains("track_name=Instrumental") {
                        ("200 OK", json!({ "instrumental": true }).to_string())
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
        assert_eq!(plain.lines.len(), 2);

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
