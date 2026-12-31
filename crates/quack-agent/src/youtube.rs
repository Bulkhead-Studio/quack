// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube backend: catalog search, Google OAuth Device Flow / TV-code linking, and
//! single-mixer playback state machine (`youtube.search`, `youtube.play`, `youtube.control`).
//!
//! Design invariants:
//! - Pluggable `YouTubeCatalogProvider` (`FixtureYouTubeProvider` for offline/deterministic tests
//!   + `HttpInvidiousProvider` querying standard `/api/v1/search` with bounded timeouts & 16:9 thumbs).
//! - Google OAuth limited-input Device Flow (`https://oauth2.googleapis.com/device/code`) that
//!   **explicitly omits Google Calendar scopes** per `SECURITY.md`.
//! - Single-mixer speaker ownership: starting YouTube playback stops any active Sound playback,
//!   and `media.stop` stops both Sounds and YouTube.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backup::{read_private_regular_file, write_file_atomic_durable};
use crate::policy::sanitize_text;
use crate::security::{
    HttpSchemePolicy, SsrfPolicy, is_blocked_ip, is_loopback_host, parse_url_host_ip,
    validate_parsed_ssrf_url, validate_ssrf_url,
};
use crate::voice::ensure_rustls_crypto_provider;
pub use crate::youtube_enrichment::{
    SponsorSkipSegment, YouTubeCaptionCue, YouTubeCaptionTrack, YouTubeChapter,
};

pub const DEFAULT_GOOGLE_DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";

tokio::task_local! {
    static EXPECTED_PLAY_STOP_REV: u64;
}

tokio::task_local! {
    static IN_TOUCH_FIFO_STOP: bool;
}

pub async fn scope_play_expected_stop_rev<F: std::future::Future>(
    stop_rev: u64,
    fut: F,
) -> F::Output {
    EXPECTED_PLAY_STOP_REV.scope(stop_rev, fut).await
}

pub fn current_expected_play_stop_rev() -> Option<u64> {
    EXPECTED_PLAY_STOP_REV.try_with(|r| *r).ok()
}

std::thread_local! {
    static SYNC_TOUCH_FIFO_STOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub async fn scope_touch_fifo_stop<F: std::future::Future>(fut: F) -> F::Output {
    IN_TOUCH_FIFO_STOP.scope(true, fut).await
}

pub fn with_sync_touch_fifo_stop<R>(f: impl FnOnce() -> R) -> R {
    struct ResetGuard(bool);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            SYNC_TOUCH_FIFO_STOP.with(|c| c.set(self.0));
        }
    }
    let prev = SYNC_TOUCH_FIFO_STOP.with(|c| {
        let prev = c.get();
        c.set(true);
        prev
    });
    let _guard = ResetGuard(prev);
    f()
}

pub fn is_in_touch_fifo_stop() -> bool {
    IN_TOUCH_FIFO_STOP.try_with(|v| *v).unwrap_or(false)
        || SYNC_TOUCH_FIFO_STOP.with(|c| c.get())
}
pub const DEFAULT_GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const YOUTUBE_DEVICE_SCOPES: &str = "https://www.googleapis.com/auth/youtube.readonly";
pub const YOUTUBE_TV_URL: &str = "https://www.youtube.com/tv";
pub const DEFAULT_YOUTUBE_INNERTUBE_BASE_URL: &str = "https://www.youtube.com";
pub const DEFAULT_YOUTUBE_MUSIC_INNERTUBE_BASE_URL: &str = "https://music.youtube.com";
pub const DEFAULT_YOUTUBE_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_YOUTUBE_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_INNERTUBE_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Universal `/youtubei/v1/search` responses occasionally exceed 4.5 MiB when YouTube returns
/// expanded shelves; keep a dedicated 8 MiB ceiling for search while leaving `/player` and `/next`
/// at [`MAX_INNERTUBE_JSON_BYTES`].
pub const MAX_INNERTUBE_SEARCH_JSON_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_YOUTUBE_REDIRECTS: usize = 3;
pub const YOUTUBE_WEB_CLIENT_VERSION: &str = "2.20260601.00.00";
pub const YOUTUBE_WEB_CLIENT_ID: &str = "1";
pub const YOUTUBE_WEB_REMIX_CLIENT_VERSION: &str = "1.20261201.01.00";
pub const YOUTUBE_WEB_REMIX_CLIENT_ID: &str = "67";
pub const YOUTUBE_VISIONOS_CLIENT_VERSION: &str = "1.02";
pub const YOUTUBE_VISIONOS_UA: &str =
    "com.google.ios.youtube/1.02 (RealityDevice17,1; U; CPU OS 26_5 like Mac OS X)";
pub const YOUTUBE_IOS_PRODUCER_CLIENT_VERSION: &str = "0.147.945";
pub const YOUTUBE_IOS_PRODUCER_UA: &str =
    "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
pub const YOUTUBE_ANDROID_KIDS_CLIENT_VERSION: &str = "7.36.1";
pub const YOUTUBE_ANDROID_KIDS_UA: &str =
    "com.google.android.apps.youtube.kids/7.36.1 (Linux; U; Android 14)";
/// Kept solely for the explicit caption-only `ANDROID_VR_CAPTION_PROFILE` constant (never used in video streaming).
pub const YOUTUBE_ANDROID_VR_CLIENT_VERSION: &str = "1.65.10";
pub const YOUTUBE_ANDROID_VR_UA: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const DEFAULT_UNITY_LOUDNESS_GAIN_MILLI: u16 = 1000;
const YOUTUBE_CONSENT_COOKIE: &str = "CONSENT=YES+cb.20210328-17-p0.en+FX+999; SOCS=CAI";
const MAX_INNERTUBE_JSON_DEPTH: usize = 48;
const YOUTUBE_STREAM_CACHE_TTL: Duration = Duration::from_secs(600);
const YOUTUBE_STREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const YOUTUBE_WEB_REMIX_TIMEOUT: Duration = Duration::from_secs(4);
const YOUTUBE_CLIENTS_OVERRIDE_FILE: &str = "youtube-clients.json";
const MAX_YOUTUBE_CLIENTS_FILE_BYTES: usize = 16 * 1024;
const YOUTUBE_VISITOR_STATE_FILE: &str = "youtube-visitor.json";
const MAX_YOUTUBE_VISITOR_FILE_BYTES: usize = 8 * 1024;
const YOUTUBE_VISITOR_TTL_SECS: i64 = 7 * 24 * 3600;
const YOUTUBE_VISITOR_REROLL_WINDOW_SECS: i64 = 6 * 3600;
const YOUTUBE_VISITOR_MAX_REROLLS_PER_WINDOW: usize = 2;
const YOUTUBE_BOT_WALL_BASE_BACKOFF_SECS: u64 = 60;
const YOUTUBE_BOT_WALL_MAX_BACKOFF_SECS: u64 = 1800;
const YOUTUBE_DEPRIORITIZED_CLIENT_TTL: Duration = Duration::from_secs(600);
const YT_DLP_FORMAT: &str = "bestvideo[height<=720][fps<=30][vcodec^=avc1]+bestaudio[acodec^=mp4a]/bestvideo[height<=720][vcodec^=avc1]+bestaudio[acodec^=mp4a]/best[height<=720][ext=mp4]/best[height<=720]";
const MAX_YOUTUBE_HISTORY: usize = 20;
const MAX_UP_NEXT: usize = 10;
const MAX_CAST_PLAYLIST: usize = 200;
/// Default browse/search result count (multiple of 3-col landscape and 2-col portrait grids).
pub const DEFAULT_YOUTUBE_BROWSE_LIMIT: usize = 12;

pub(crate) fn default_unity_loudness_gain_milli() -> u16 {
    DEFAULT_UNITY_LOUDNESS_GAIN_MILLI
}

pub fn is_valid_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

const MAX_YOUTUBE_URL_TIMESTAMP_SECS: u64 = 7 * 24 * 3600;

fn parse_youtube_timestamp_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Ok(secs) = lower.parse::<u64>() {
        return Some(secs.min(MAX_YOUTUBE_URL_TIMESTAMP_SECS));
    }
    if let Some(num) = lower.strip_suffix('s')
        && num.bytes().all(|b| b.is_ascii_digit())
        && !num.is_empty()
    {
        return num
            .parse::<u64>()
            .ok()
            .map(|s| s.min(MAX_YOUTUBE_URL_TIMESTAMP_SECS));
    }
    let mut total: u64 = 0;
    let mut current: u64 = 0;
    let mut has_digits = false;
    let mut saw_h = false;
    let mut saw_m = false;
    let mut saw_s = false;
    for ch in lower.chars() {
        if let Some(d) = ch.to_digit(10) {
            current = current.saturating_mul(10).saturating_add(d as u64);
            has_digits = true;
            continue;
        }
        if !has_digits {
            return None;
        }
        match ch {
            'h' if !saw_h && !saw_m && !saw_s => {
                saw_h = true;
                total = total.saturating_add(current.saturating_mul(3600));
            }
            'm' if !saw_m && !saw_s => {
                saw_m = true;
                total = total.saturating_add(current.saturating_mul(60));
            }
            's' if !saw_s => {
                saw_s = true;
                total = total.saturating_add(current);
            }
            _ => return None,
        }
        current = 0;
        has_digits = false;
    }
    if has_digits {
        if saw_s {
            return None;
        }
        total = total.saturating_add(current);
    }
    if saw_h || saw_m || saw_s {
        Some(total.min(MAX_YOUTUBE_URL_TIMESTAMP_SECS))
    } else {
        None
    }
}

/// Extract `(video_id, optional_position_secs)` from a valid YouTube HTTP/HTTPS URL.
/// Accepts `youtube.com/watch`, `m.youtube.com/watch`, `music.youtube.com/watch`,
/// `youtu.be/<id>`, `youtube.com/shorts/<id>`, `youtube.com/live/<id>`, and
/// `youtube.com/embed/<id>` (plus `youtube-nocookie.com/embed/<id>`), rejecting all other hosts.
pub fn parse_youtube_url(raw: &str) -> Option<(String, Option<u64>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_short_host = matches!(host.as_str(), "youtu.be" | "www.youtu.be");
    let is_youtube_host = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    );
    if !is_short_host && !is_youtube_host {
        return None;
    }
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let video_id: String = if is_short_host {
        segs.first().copied()?.trim().to_string()
    } else if segs.first().copied() == Some("watch") || segs.is_empty() {
        parsed
            .query_pairs()
            .find_map(|(k, v)| (k == "v").then(|| v.trim().to_string()))?
    } else if matches!(
        segs.first().copied(),
        Some("shorts" | "live" | "embed" | "v")
    ) {
        segs.get(1).copied()?.trim().to_string()
    } else {
        return None;
    };
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    let mut timestamp: Option<u64> = None;
    for (k, v) in parsed.query_pairs() {
        if k == "t" {
            if let Some(secs) = parse_youtube_timestamp_secs(&v) {
                timestamp = Some(secs);
                break;
            }
        } else if k == "start" && timestamp.is_none() {
            timestamp = parse_youtube_timestamp_secs(&v);
        }
    }
    Some((video_id, timestamp))
}

fn sanitize_youtube_thumb_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return None;
    }
    Some(trimmed.to_string())
}

pub(crate) async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("{label} response exceeds {max_bytes} byte cap"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("{label} body error: {}", e.without_url()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("{label} response exceeds {max_bytes} byte cap"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn read_bounded_json(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Value, String> {
    let buf = read_bounded_bytes(resp, max_bytes, label).await?;
    serde_json::from_slice(&buf).map_err(|e| format!("{label} JSON decode: {e}"))
}

async fn read_bounded_text(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    let buf = read_bounded_bytes(resp, max_bytes, label).await?;
    String::from_utf8(buf).map_err(|e| format!("{label} UTF-8 decode: {e}"))
}

/// YouTube viewer backend used by Quack.
/// - `NativeGStreamer`: native 30 fps hardware-decoded GStreamer pipeline rendered directly over Slint UI.
/// - `CatTube`: wraps external CatTube TV client.
/// - `MpvYtDlp`: launches `mpv` with `yt-dlp` stream resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum YouTubeViewerBackend {
    #[default]
    #[serde(rename = "native_gstreamer", alias = "wpe_tv")]
    NativeGStreamer,
    #[serde(rename = "cattube")]
    CatTube,
    #[serde(rename = "mpv_ytdlp")]
    MpvYtDlp,
}

impl YouTubeViewerBackend {
    /// Legacy alias kept so existing config/tests compiling against `WpeTv` bind cleanly to `NativeGStreamer`.
    #[allow(non_upper_case_globals)]
    pub const WpeTv: Self = Self::NativeGStreamer;

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeGStreamer => "native_gstreamer",
            Self::CatTube => "cattube",
            Self::MpvYtDlp => "mpv_ytdlp",
        }
    }
}

/// Resolved direct CDN playback stream URLs for native playback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedYouTubeStreams {
    pub video_url: Option<String>,
    pub audio_url: Option<String>,
    #[serde(default)]
    pub opus_audio_url: Option<String>,
    pub muxed_url: Option<String>,
    pub duration_secs: Option<u64>,
    pub title: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub user_agent: Option<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    /// Fixed-point linear loudness attenuation in [100, 1000] (1000 == 1.0 unity gain).
    #[serde(default = "default_unity_loudness_gain_milli")]
    pub loudness_gain_milli: u16,
    #[serde(default)]
    pub short_description: Option<String>,
    #[serde(default)]
    pub caption_tracks: Vec<YouTubeCaptionTrack>,
}

/// Resolved WebM/Opus or Ogg/Opus audio stream + verified metadata for offline pinning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPinnedAudioStream {
    pub audio_url: String,
    pub title: Option<String>,
    pub channel_id: Option<String>,
    pub user_agent: Option<String>,
}

/// One searchable/playable YouTube video with 16:9 thumbnail metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeVideo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    pub video_id: String,
    pub title: String,
    pub channel: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub duration_secs: u64,
    pub thumb_url: String,
}

impl YouTubeVideo {
    fn cast_placeholder(video_id: &str) -> Self {
        Self {
            category: String::new(),
            video_id: video_id.to_string(),
            title: "YouTube Video".into(),
            channel: "YouTube Cast".into(),
            channel_id: None,
            duration_secs: 0,
            thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
        }
    }

    fn is_short(&self) -> bool {
        (1..=60).contains(&self.duration_secs) || self.title.to_ascii_lowercase().contains("#shorts")
    }
}

/// Pluggable async YouTube catalog provider.
#[async_trait]
pub trait YouTubeCatalogProvider: Send + Sync {
    fn is_configured(&self) -> bool {
        true
    }
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String>;
    async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String>;
}

/// Fail-closed YouTube catalog provider used when no real search backend (e.g. Invidious)
/// is configured on the device. Never returns canned/fixture videos.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnconfiguredYouTubeProvider;

#[async_trait]
impl YouTubeCatalogProvider for UnconfiguredYouTubeProvider {
    fn is_configured(&self) -> bool {
        false
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        Err("YouTube search is not configured on this device".into())
    }

    async fn get_video(&self, _video_id: &str) -> Result<Option<YouTubeVideo>, String> {
        Ok(None)
    }
}

/// Deterministic offline YouTube catalog fixture (EN/HE/RU household friendly).
pub struct FixtureYouTubeProvider {
    videos: Vec<YouTubeVideo>,
}

impl FixtureYouTubeProvider {
    pub fn is_fixture_video_id(id: &str) -> bool {
        static VIDEOS: std::sync::LazyLock<Vec<YouTubeVideo>> =
            std::sync::LazyLock::new(FixtureYouTubeProvider::default_videos);
        VIDEOS.iter().any(|video| video.video_id == id)
    }

    /// Deterministic offline 12-item catalog matching [`DEFAULT_YOUTUBE_BROWSE_LIMIT`].
    pub fn default_videos() -> Vec<YouTubeVideo> {
        vec![
            YouTubeVideo {
                category: "Music".into(),
                video_id: "dQw4w9WgXcQ".into(),
                title: "Cozy Kitchen Jazz & Rain Ambience".into(),
                channel: "Quack Lounge".into(),
                channel_id: Some("UCQuackFixture0000000001".into()),
                duration_secs: 3600,
                thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkDuckSng01".into(),
                title: "Five Little Ducks — Kids Sing-Along".into(),
                channel: "Little Pond Music".into(),
                channel_id: Some("UCQuackFixture0000000002".into()),
                duration_secs: 185,
                thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkLullaby02".into(),
                title: "Gentle Piano Lullaby for Bedtime".into(),
                channel: "Quiet Night Studio".into(),
                channel_id: Some("UCQuackFixture0000000003".into()),
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Cooking".into(),
                video_id: "qkPasta0003".into(),
                title: "10-Minute Weeknight Tomato Pasta".into(),
                channel: "Everyday Kitchen".into(),
                channel_id: Some("UCQuackFixture0000000004".into()),
                duration_secs: 612,
                thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkHeKids004".into(),
                title: "שירי ילדים שמחים — ברווזונים".into(),
                channel: "מוזיקה למשפחה".into(),
                channel_id: Some("UCQuackFixture0000000005".into()),
                duration_secs: 240,
                thumb_url: "https://i.ytimg.com/vi/qkHeKids004/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Music".into(),
                video_id: "qkRuLull005".into(),
                title: "Спокойная колыбельная для малышей".into(),
                channel: "Тихий вечер".into(),
                channel_id: Some("UCQuackFixture0000000006".into()),
                duration_secs: 900,
                thumb_url: "https://i.ytimg.com/vi/qkRuLull005/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkKidsA0006".into(),
                title: "Blippi Explores the Fire Truck — Kids Adventure".into(),
                channel: "Kids Workshop".into(),
                channel_id: Some("UCQuackFixture0000000007".into()),
                duration_secs: 420,
                thumb_url: "https://i.ytimg.com/vi/qkKidsA0006/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkKidsB0007".into(),
                title: "Wheels on the Bus — Happy Kids Sing-Along".into(),
                channel: "Sunny Kids Band".into(),
                channel_id: Some("UCQuackFixture0000000008".into()),
                duration_secs: 210,
                thumb_url: "https://i.ytimg.com/vi/qkKidsB0007/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkNature008".into(),
                title: "Morning Forest Birds & Brook — 4K Nature".into(),
                channel: "Quiet Nature Cinema".into(),
                channel_id: Some("UCQuackFixture0000000009".into()),
                duration_secs: 2400,
                thumb_url: "https://i.ytimg.com/vi/qkNature008/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkNature009".into(),
                title: "Alpine Rain & Cedar Leaves — Nature Ambience".into(),
                channel: "Wilderness Soundscape".into(),
                channel_id: Some("UCQuackFixture0000000010".into()),
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkNature009/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Music".into(),
                video_id: "qkMusic0010".into(),
                title: "Acoustic Morning Coffee — Warm Guitar Music".into(),
                channel: "Countertop Records".into(),
                channel_id: Some("UCQuackFixture0000000011".into()),
                duration_secs: 1320,
                thumb_url: "https://i.ytimg.com/vi/qkMusic0010/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Cooking".into(),
                video_id: "qkCook00011".into(),
                title: "Crispy Roast Potatoes & Herb Oil — Kitchen Guide".into(),
                channel: "Hearth & Pan".into(),
                channel_id: Some("UCQuackFixture0000000012".into()),
                duration_secs: 540,
                thumb_url: "https://i.ytimg.com/vi/qkCook00011/hqdefault.jpg".into(),
            },
        ]
    }
}

impl Default for FixtureYouTubeProvider {
    fn default() -> Self {
        Self {
            videos: Self::default_videos(),
        }
    }
}

#[async_trait]
impl YouTubeCatalogProvider for FixtureYouTubeProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        let q = query.trim().to_lowercase();
        let limit = limit.clamp(1, 20);
        if q.is_empty() || q == "popular family music kids" {
            return Ok(self.videos.iter().take(limit).cloned().collect());
        }
        let tokens: Vec<&str> = q.split_whitespace().collect();
        let mut matched: Vec<YouTubeVideo> = self
            .videos
            .iter()
            .filter(|v| {
                let hay = format!(
                    "{} {} {}",
                    v.title.to_lowercase(),
                    v.channel.to_lowercase(),
                    v.video_id.to_lowercase()
                );
                tokens.iter().any(|t| hay.contains(t))
            })
            .cloned()
            .collect();
        if matched.is_empty() {
            // Deterministic fallback so generic voice queries still return playable fixture items.
            matched = self.videos.iter().take(limit).cloned().collect();
        } else {
            matched.truncate(limit);
        }
        Ok(matched)
    }

    async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
        Ok(self
            .videos
            .iter()
            .find(|v| v.video_id == video_id)
            .cloned())
    }
}

/// Real HTTP Invidious catalog provider querying `/api/v1/search` and `/api/v1/videos/<id>`
/// with bounded timeouts and 16:9 thumbnail selection.
pub struct HttpInvidiousProvider {
    base_url: String,
    client: reqwest::Client,
}

impl HttpInvidiousProvider {
    pub fn new(base_url: impl Into<String>, timeout: Option<Duration>) -> Result<Self, String> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            return Err("Invidious base_url must start with http:// or https://".into());
        }
        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(timeout.unwrap_or(DEFAULT_YOUTUBE_HTTP_TIMEOUT))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("init invidious client: {e}"))?;
        Ok(Self { base_url, client })
    }
}

#[async_trait]
impl YouTubeCatalogProvider for HttpInvidiousProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        let limit = limit.clamp(1, 20);
        let url = format!("{}/api/v1/search", self.base_url);
        let resp = self
            .client
            .get(&url)
            .query(&[("q", query), ("type", "video")])
            .send()
            .await
            .map_err(|e| format!("invidious search error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("invidious search HTTP {}", resp.status()));
        }
        let val = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "invidious search").await?;
        let items = val
            .as_array()
            .ok_or_else(|| "invidious search JSON decode: expected array".to_string())?;
        let mut out = Vec::with_capacity(items.len().min(limit));
        for item in items {
            if let Some(video) = parse_invidious_video(item) {
                out.push(video);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
        let clean = video_id.trim();
        if !is_valid_youtube_video_id(clean) {
            return Err(format!("invalid video_id '{clean}'"));
        }
        let url = format!("{}/api/v1/videos/{}", self.base_url, clean);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("invidious video error: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("invidious video HTTP {}", resp.status()));
        }
        let item = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "invidious video").await?;
        Ok(parse_invidious_video(&item))
    }
}

fn parse_invidious_video(item: &Value) -> Option<YouTubeVideo> {
    let video_id = item.get("videoId")?.as_str()?.trim().to_string();
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    let title = sanitize_text(
        item.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        160,
    );
    let channel = sanitize_text(
        item.get("author").and_then(Value::as_str).unwrap_or("YouTube"),
        96,
    );
    let duration_secs = item
        .get("lengthSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let thumb_url = pick_16_9_thumbnail(item)
        .and_then(|u| sanitize_youtube_thumb_url(&u))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));

    let channel_id = item
        .get("authorId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
        .map(ToString::to_string);

    Some(YouTubeVideo {
        category: sanitize_text(item.get("genre").and_then(Value::as_str).unwrap_or(""), 48),
        video_id,
        title,
        channel,
        channel_id,
        duration_secs,
        thumb_url,
    })
}

fn pick_16_9_thumbnail(item: &Value) -> Option<String> {
    let thumbs = item.get("videoThumbnails")?.as_array()?;
    // Prefer a 16:9 (or medium/high) thumbnail URL.
    let mut best: Option<(u64, String)> = None;
    for t in thumbs {
        let Some(url) = t
            .get("url")
            .and_then(Value::as_str)
            .and_then(sanitize_youtube_thumb_url)
        else {
            continue;
        };
        let w = t.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = t.get("height").and_then(Value::as_u64).unwrap_or(0);
        let is_16_9 = w > 0 && h > 0 && ((w as f64 / h as f64) - (16.0 / 9.0)).abs() < 0.12;
        let score = if is_16_9 { 10_000 + w } else { w };
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, url));
        }
    }
    best.map(|(_, u)| u)
}

/// Zero-config YouTube catalog provider querying YouTube's public Innertube `/youtubei/v1/search`
/// and `/oembed` endpoints with strict video ID validation, 2 MiB bounded JSON reads, and no redirects.
pub struct HttpYouTubeInnertubeProvider {
    base_url: String,
    client: reqwest::Client,
}

impl Default for HttpYouTubeInnertubeProvider {
    fn default() -> Self {
        Self::new(DEFAULT_YOUTUBE_INNERTUBE_BASE_URL, None)
            .expect("default YouTube Innertube client")
    }
}

impl HttpYouTubeInnertubeProvider {
    pub fn new(base_url: impl Into<String>, timeout: Option<Duration>) -> Result<Self, String> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            return Err("YouTube Innertube base_url must start with http:// or https://".into());
        }
        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(timeout.unwrap_or(DEFAULT_YOUTUBE_HTTP_TIMEOUT))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Mozilla/5.0")
            .build()
            .map_err(|e| format!("init youtube innertube client: {e}"))?;
        Ok(Self { base_url, client })
    }
}

fn youtube_ssrf_policy(allow_loopback: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if allow_loopback {
            HttpSchemePolicy::HttpsOrLoopbackHttp
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: true,
        block_internal_tld: true,
        block_env_placeholders: true,
    }
}

fn is_youtube_cookie_host(url: &reqwest::Url, allow_loopback: bool) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "youtube.com"
        || lower.ends_with(".youtube.com")
        || lower == "youtu.be"
        || (allow_loopback && is_loopback_host(&lower))
}

fn has_forbidden_control_chars(s: &str) -> bool {
    s.bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || b < 0x20 || b == 0x7f)
        || s.chars().any(char::is_control)
}

pub(crate) async fn validate_parsed_ssrf_url_with_dns(
    url: &reqwest::Url,
    policy: SsrfPolicy,
) -> Result<(), String> {
    validate_parsed_ssrf_url(url, policy).map_err(|e| e.to_string())?;
    if policy.allow_loopback {
        return Ok(());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?;
    if parse_url_host_ip(host).is_some() {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| "DNS lookup timed out".to_string())?
    .map_err(|e| format!("DNS lookup failed: {e}"))?;
    let mut resolved_any = false;
    for addr in addrs {
        resolved_any = true;
        if is_blocked_ip(addr.ip(), policy) {
            return Err("DNS resolved to blocked non-public IP address".to_string());
        }
    }
    if !resolved_any {
        return Err("DNS returned no addresses".to_string());
    }
    Ok(())
}

async fn validate_ssrf_url_with_dns(
    raw: &str,
    policy: SsrfPolicy,
) -> Result<reqwest::Url, String> {
    let parsed = validate_ssrf_url(raw, policy).map_err(|e| e.to_string())?;
    validate_parsed_ssrf_url_with_dns(&parsed, policy).await?;
    Ok(parsed)
}

async fn post_json_with_safe_redirects(
    client: &reqwest::Client,
    initial_url: &str,
    body: &Value,
    user_agent: &str,
    extra_headers: &[(&str, &str)],
    allow_loopback: bool,
    label: &str,
) -> Result<reqwest::Response, String> {
    let policy = youtube_ssrf_policy(allow_loopback);
    let mut current_url = validate_ssrf_url_with_dns(initial_url, policy)
        .await
        .map_err(|e| format!("{label} blocked URL: {e}"))?;
    let mut use_post = true;

    for hop in 0..=MAX_YOUTUBE_REDIRECTS {
        let mut req = if use_post {
            client.post(current_url.clone()).json(body)
        } else {
            client.get(current_url.clone())
        };
        req = req.header(reqwest::header::USER_AGENT, user_agent);
        if is_youtube_cookie_host(&current_url, allow_loopback) {
            req = req.header(reqwest::header::COOKIE, YOUTUBE_CONSENT_COOKIE);
            for (name, val) in extra_headers {
                if !name.is_empty()
                    && !val.is_empty()
                    && !has_forbidden_control_chars(name)
                    && !has_forbidden_control_chars(val)
                {
                    req = req.header(*name, *val);
                }
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("{label} error: {}", e.without_url()))?;

        if resp.status().is_redirection() {
            if hop >= MAX_YOUTUBE_REDIRECTS {
                return Err(format!("{label} exceeded {MAX_YOUTUBE_REDIRECTS} redirects"));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("{label} redirect missing Location header"))?;
            let next_url = current_url
                .join(loc)
                .map_err(|_| format!("{label} invalid redirect Location"))?;
            validate_parsed_ssrf_url_with_dns(&next_url, policy)
                .await
                .map_err(|e| format!("{label} blocked redirect target: {e}"))?;
            let code = resp.status().as_u16();
            if code != 307 && code != 308 {
                use_post = false;
            }
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }

    Err(format!("{label} exceeded redirect budget"))
}

fn search_locale_for_query(query: &str) -> (&'static str, &'static str) {
    if query.chars().any(|c| matches!(c, '\u{0590}'..='\u{05ff}')) {
        ("he", "IL")
    } else if query.chars().any(|c| matches!(c, '\u{0400}'..='\u{04ff}')) {
        ("ru", "US")
    } else {
        ("en", "US")
    }
}

#[derive(Clone, Copy)]
struct SearchVideoFilter {
    limit: usize,
    require_duration: bool,
}

pub(crate) async fn query_innertube_search(
    client: &reqwest::Client,
    base_url: &str,
    query: &str,
    limit: usize,
    (hl, gl): (&'static str, &'static str),
) -> Result<Vec<YouTubeVideo>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 20);
    let filter = SearchVideoFilter {
        limit,
        // Localized live badges can evade the English LIVE check. Reject those cards
        // before deduplication or counting them toward the requested page size.
        require_duration: hl != "en",
    };
    let clean_base = base_url.trim().trim_end_matches('/');
    if !clean_base.starts_with("http://") && !clean_base.starts_with("https://") {
        return Err("YouTube Innertube base_url must start with http:// or https://".into());
    }
    let allow_loopback = reqwest::Url::parse(clean_base)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    let url = format!("{clean_base}/youtubei/v1/search?prettyPrint=false");
    let context = serde_json::json!({
        "client": {
            "clientName": "WEB",
            "clientVersion": YOUTUBE_WEB_CLIENT_VERSION,
            "hl": hl,
            "gl": gl
        }
    });
    let headers = [
        ("X-YouTube-Client-Name", YOUTUBE_WEB_CLIENT_ID),
        ("X-YouTube-Client-Version", YOUTUBE_WEB_CLIENT_VERSION),
    ];
    // WHY: Passing YouTube's `Type: Video` filter (`params: "EgIQAQ%3D%3D"`) routes
    // `/youtubei/v1/search` through the filtered-search backend, disabling universal
    // phonetic/semantic query recovery and degrading canonical ranking on speech-misheard
    // queries. Omit `params`, extract primary organic non-Short video results locally
    // (skipping ads, Shorts carousels, standalone Shorts, sidebars, and non-organic shelves),
    // use the 2-page continuation budget, and only issue a single deduplicated filtered backfill
    // when Shorts filtering or continuation truncation leaves fewer than `limit` videos.
    let q_words = innertube_search_words(q);
    let mut body = serde_json::json!({
        "context": context,
        "query": q
    });
    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    let mut deferred_pages: Vec<Value> = Vec::new();
    let mut pages_fetched = 0usize;
    let mut spell_correction_applied = false;
    let mut spell_correction_suggested = false;
    let mut shorts_skipped = 0usize;
    let mut duration_skipped = 0usize;
    let mut had_more_continuation = false;
    for page in 0..2 {
        let page_result: Result<Value, String> = async {
            let resp = post_json_with_safe_redirects(
                client,
                &url,
                &body,
                "Mozilla/5.0",
                &headers,
                allow_loopback,
                "youtube innertube search",
            )
            .await?;
            if !resp.status().is_success() {
                return Err(format!("youtube innertube search HTTP {}", resp.status()));
            }
            read_bounded_json(resp, MAX_INNERTUBE_SEARCH_JSON_BYTES, "youtube innertube search")
                .await
        }
        .await;
        let val = match page_result {
            Ok(v) => v,
            Err(err) => {
                if page == 0 || (out.is_empty() && deferred_pages.is_empty()) {
                    log::info!(
                        event = "yt_search",
                        ok = false,
                        query_words = q_words.len(),
                        pages = pages_fetched,
                        candidates = 0usize,
                        top_title_hits = 0usize,
                        top_channel_hits = 0usize,
                        top_duration_secs = 0u64,
                        spell_correction_applied = false,
                        spell_correction_suggested = false,
                        shorts_skipped = shorts_skipped,
                        backfill = false,
                        shelf_fallback = false;
                        "YouTube Innertube search failed"
                    );
                    return Err(err);
                }
                break;
            }
        };
        pages_fetched += 1;
        if page == 0 {
            let (applied, suggested) = detect_innertube_spell_correction(&val, 0);
            spell_correction_applied = applied;
            spell_correction_suggested = suggested;
        }
        collect_innertube_search_videos_depth(
            &val,
            filter,
            0,
            false,
            &mut seen,
            &mut out,
            &mut shorts_skipped,
            &mut duration_skipped,
        );
        let next_token = if out.len() >= limit {
            None
        } else {
            search_continuation(&val, 0).map(ToString::to_string)
        };
        if out.is_empty() {
            deferred_pages.push(val);
        } else if !deferred_pages.is_empty() {
            deferred_pages.clear();
        }
        if page == 1 {
            had_more_continuation = next_token.is_some();
            break;
        }
        let Some(token) = next_token else { break };
        body = serde_json::json!({"context": context, "continuation": token});
    }
    let mut backfill = false;
    if out.len() < limit && (shorts_skipped > 0 || duration_skipped > 0 || had_more_continuation) {
        let backfill_body = serde_json::json!({
            "context": context,
            "query": q,
            "params": "EgIQAQ%3D%3D"
        });
        if let Ok(resp) = post_json_with_safe_redirects(
            client,
            &url,
            &backfill_body,
            "Mozilla/5.0",
            &headers,
            allow_loopback,
            "youtube innertube search backfill",
        )
        .await
            && resp.status().is_success()
            && let Ok(val) = read_bounded_json(
                resp,
                MAX_INNERTUBE_SEARCH_JSON_BYTES,
                "youtube innertube search backfill",
            )
            .await
        {
            pages_fetched += 1;
            let before = out.len();
            collect_innertube_search_videos_depth(
                &val,
                filter,
                0,
                false,
                &mut seen,
                &mut out,
                &mut shorts_skipped,
                &mut duration_skipped,
            );
            backfill = out.len() > before;
        }
    }
    let mut shelf_fallback = false;
    if out.is_empty() && !deferred_pages.is_empty() {
        // Deferred pages were already scanned in the organic pass; avoid double-counting Shorts.
        let mut fallback_shorts_ignored = 0usize;
        let mut fallback_duration_ignored = 0usize;
        for page_val in &deferred_pages {
            collect_innertube_search_videos_depth(
                page_val,
                filter,
                0,
                true,
                &mut seen,
                &mut out,
                &mut fallback_shorts_ignored,
                &mut fallback_duration_ignored,
            );
            if out.len() >= limit {
                break;
            }
        }
        shelf_fallback = !out.is_empty();
    }
    let (top_title_hits, top_channel_hits) = out.first().map_or((0, 0), |top| {
        let top_title = innertube_search_words(&top.title);
        let top_channel = innertube_search_words(&top.channel);
        (
            q_words.iter().filter(|w| top_title.contains(w)).count(),
            q_words.iter().filter(|w| top_channel.contains(w)).count(),
        )
    });
    log::info!(
        event = "yt_search",
        ok = true,
        query_words = q_words.len(),
        pages = pages_fetched,
        candidates = out.len(),
        top_title_hits = top_title_hits,
        top_channel_hits = top_channel_hits,
        top_duration_secs = out.first().map_or(0, |v| v.duration_secs),
        spell_correction_applied = spell_correction_applied,
        spell_correction_suggested = spell_correction_suggested,
        shorts_skipped = shorts_skipped,
        backfill = backfill,
        shelf_fallback = shelf_fallback;
        "Completed YouTube Innertube search"
    );
    Ok(out)
}

#[async_trait]
impl YouTubeCatalogProvider for HttpYouTubeInnertubeProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        query_innertube_search(
            &self.client,
            &self.base_url,
            query,
            limit,
            search_locale_for_query(query),
        )
        .await
    }

    async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
        let clean = video_id.trim();
        if !is_valid_youtube_video_id(clean) {
            return Err(format!("invalid video_id '{clean}'"));
        }
        let watch_url = format!("https://www.youtube.com/watch?v={clean}");
        let url = format!("{}/oembed", self.base_url);
        let resp = self
            .client
            .get(&url)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .query(&[("url", watch_url.as_str()), ("format", "json")])
            .send()
            .await
            .map_err(|e| format!("youtube oembed error: {}", e.without_url()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            || resp.status() == reqwest::StatusCode::BAD_REQUEST
        {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("youtube oembed HTTP {}", resp.status()));
        }
        let item = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "youtube oembed").await?;
        let title = sanitize_text(
            item.get("title").and_then(Value::as_str).unwrap_or("").trim(),
            160,
        );
        if title.trim().is_empty() {
            return Ok(None);
        }
        let channel_raw = sanitize_text(
            item.get("author_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim(),
            96,
        );
        let channel = if channel_raw.trim().is_empty() {
            "YouTube".to_string()
        } else {
            channel_raw
        };
        let thumb_url = item
            .get("thumbnail_url")
            .and_then(Value::as_str)
            .and_then(sanitize_youtube_thumb_url)
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{clean}/hqdefault.jpg"));
        Ok(Some(YouTubeVideo {
            category: String::new(),
            video_id: clean.to_string(),
            title,
            channel,
            channel_id: None,
            duration_secs: 0,
            thumb_url,
        }))
    }
}

pub(crate) fn extract_innertube_text(val: Option<&Value>) -> String {
    let Some(val) = val else {
        return String::new();
    };
    if let Some(raw) = val.as_str() {
        return raw.to_string();
    }
    if let Some(content) = val.get("content").and_then(Value::as_str) {
        return content.to_string();
    }
    if let Some(simple) = val.get("simpleText").and_then(Value::as_str) {
        return simple.to_string();
    }
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(t) = run.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

fn parse_duration_hms_or_ms(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        })
        .collect();
    let parts: Vec<&str> = cleaned.trim().split(':').collect();
    match parts.as_slice() {
        [mins, secs] => {
            let m: u64 = mins.trim().parse().ok()?;
            let s: u64 = secs.trim().parse().ok()?;
            if s >= 60 {
                return None;
            }
            Some(m.saturating_mul(60).saturating_add(s))
        }
        [hours, mins, secs] => {
            let h: u64 = hours.trim().parse().ok()?;
            let m: u64 = mins.trim().parse().ok()?;
            let s: u64 = secs.trim().parse().ok()?;
            if m >= 60 || s >= 60 {
                return None;
            }
            Some(
                h.saturating_mul(3600)
                    .saturating_add(m.saturating_mul(60))
                    .saturating_add(s),
            )
        }
        _ => None,
    }
}

fn is_live_video_renderer(obj: &Value) -> bool {
    if obj.get("upcomingEventData").is_some() {
        return true;
    }
    if let Some(badges) = obj.get("badges").and_then(Value::as_array) {
        for badge in badges {
            let style = badge
                .pointer("/metadataBadgeRenderer/style")
                .and_then(Value::as_str)
                .unwrap_or("");
            let label = badge
                .pointer("/metadataBadgeRenderer/label")
                .and_then(Value::as_str)
                .unwrap_or("");
            if style.to_ascii_uppercase().contains("LIVE") || label.eq_ignore_ascii_case("LIVE") {
                return true;
            }
        }
    }
    if let Some(overlays) = obj.get("thumbnailOverlays").and_then(Value::as_array) {
        for overlay in overlays {
            let style = overlay
                .pointer("/thumbnailOverlayTimeStatusRenderer/style")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = extract_innertube_text(
                overlay.pointer("/thumbnailOverlayTimeStatusRenderer/text"),
            );
            if style.eq_ignore_ascii_case("LIVE") || text.trim().eq_ignore_ascii_case("LIVE") {
                return true;
            }
        }
    }
    let view_text = extract_innertube_text(obj.get("viewCountText"));
    if obj.get("lengthText").is_none() && view_text.to_ascii_lowercase().contains("watching") {
        return true;
    }
    false
}

fn pick_innertube_thumbnail_from_array(thumbs: &[Value]) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for t in thumbs {
        let Some(url) = t
            .get("url")
            .and_then(Value::as_str)
            .and_then(sanitize_youtube_thumb_url)
        else {
            continue;
        };
        let w = t.get("width").and_then(Value::as_u64).unwrap_or(0);
        if best.as_ref().is_none_or(|(b, _)| w >= *b) {
            best = Some((w, url));
        }
    }
    best.map(|(_, u)| u)
}

fn pick_innertube_thumbnail(obj: &Value) -> Option<String> {
    let thumbs = obj.pointer("/thumbnail/thumbnails")?.as_array()?;
    pick_innertube_thumbnail_from_array(thumbs)
}

fn extract_overlay_duration_text(obj: &Value) -> Option<String> {
    let overlays = obj.get("thumbnailOverlays").and_then(Value::as_array)?;
    for overlay in overlays {
        if let Some(t) = overlay.pointer("/thumbnailOverlayTimeStatusRenderer/text") {
            let txt = extract_innertube_text(Some(t));
            if !txt.trim().is_empty() {
                return Some(txt);
            }
        }
    }
    None
}

fn extract_innertube_channel_id(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        for run in runs {
            if let Some(id) = run
                .pointer("/navigationEndpoint/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
            {
                return Some(id.to_string());
            }
        }
    }
    val.pointer("/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
        .map(ToString::to_string)
}

fn parse_innertube_video_renderer(obj: &Value) -> Option<YouTubeVideo> {
    let video_id = obj.get("videoId")?.as_str()?.trim().to_string();
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    if is_live_video_renderer(obj) || obj.get("isPlayable") == Some(&Value::Bool(false)) {
        return None;
    }
    let title = sanitize_text(extract_innertube_text(obj.get("title")).trim(), 160);
    if title.trim().is_empty() {
        return None;
    }
    let parse_non_live = |raw: &str| -> Option<u64> {
        if raw.trim().eq_ignore_ascii_case("LIVE") {
            return None;
        }
        parse_duration_hms_or_ms(raw)
    };
    let duration_secs = match obj.get("lengthText") {
        Some(lt) => {
            let text = extract_innertube_text(Some(lt));
            if text.trim().eq_ignore_ascii_case("LIVE") {
                return None;
            }
            parse_non_live(&text)
                .or_else(|| extract_overlay_duration_text(obj).and_then(|o| parse_non_live(&o)))?
        }
        None => extract_overlay_duration_text(obj).and_then(|o| parse_non_live(&o))?,
    };
    let channel_raw = [
        obj.get("ownerText"),
        obj.get("longBylineText"),
        obj.get("shortBylineText"),
    ]
    .into_iter()
    .map(|v| sanitize_text(extract_innertube_text(v).trim(), 96))
    .find(|s| !s.trim().is_empty());
    let channel = channel_raw.unwrap_or_else(|| "YouTube".to_string());
    let channel_id = [
        obj.get("ownerText"),
        obj.get("shortBylineText"),
        obj.get("longBylineText"),
    ]
    .into_iter()
    .find_map(extract_innertube_channel_id)
    .or_else(|| {
        obj.pointer("/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/navigationEndpoint/browseEndpoint/browseId")
            .or_else(|| obj.get("channelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
            .map(ToString::to_string)
    });
    let thumb_url = pick_innertube_thumbnail(obj)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    Some(YouTubeVideo {
        category: String::new(),
        video_id,
        title,
        channel,
        channel_id,
        duration_secs,
        thumb_url,
    })
}

fn parse_innertube_lockup_view_model(obj: &Value) -> Option<YouTubeVideo> {
    if obj.get("isPlayable") == Some(&Value::Bool(false)) {
        return None;
    }
    let content_type = obj.get("contentType").and_then(Value::as_str).unwrap_or("");
    if !content_type.is_empty() && content_type != "LOCKUP_CONTENT_TYPE_VIDEO" {
        return None;
    }
    let video_id = obj.get("contentId")?.as_str()?.trim().to_string();
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    let title = sanitize_text(
        extract_innertube_text(obj.pointer("/metadata/lockupMetadataViewModel/title")).trim(),
        160,
    );
    if title.trim().is_empty() {
        return None;
    }
    let mut duration_secs: Option<u64> = None;
    let overlays = obj
        .pointer("/contentImage/thumbnailViewModel/overlays")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for overlay in std::iter::once(obj).chain(overlays) {
        for path in [
            "/thumbnailBottomOverlayViewModel/badges",
            "/thumbnailOverlayBadgeViewModel/thumbnailBadges",
        ] {
            if let Some(badges) = overlay
                .pointer(path)
                .and_then(Value::as_array)
            {
                for badge in badges {
                    let badge = badge.get("thumbnailBadgeViewModel").unwrap_or(badge);
                    let style = badge
                        .get("badgeStyle")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let txt = extract_innertube_text(badge.get("text"));
                    if style.to_ascii_uppercase().contains("LIVE")
                        || txt.trim().eq_ignore_ascii_case("LIVE")
                    {
                        return None;
                    }
                    if duration_secs.is_none()
                        && let Some(parsed) = parse_duration_hms_or_ms(&txt)
                    {
                        duration_secs = Some(parsed);
                    }
                }
            }
        }
        if let Some(txt) = overlay
            .pointer("/thumbnailOverlayTimeStatusRenderer/text")
            .map(|t| extract_innertube_text(Some(t)))
        {
            if txt.trim().eq_ignore_ascii_case("LIVE") {
                return None;
            }
            if duration_secs.is_none() {
                duration_secs = parse_duration_hms_or_ms(&txt);
            }
        }
    }
    let channel_raw = obj
        .pointer("/metadata/lockupMetadataViewModel/metadata/contentMetadataViewModel/metadataRows/0/metadataParts/0/text")
        .map(|v| sanitize_text(extract_innertube_text(Some(v)).trim(), 96))
        .filter(|s| !s.trim().is_empty());
    let channel = channel_raw.unwrap_or_else(|| "YouTube".to_string());
    let channel_id = obj
        .pointer("/metadata/lockupMetadataViewModel/image/decoratedAvatarViewModel/rendererContext/commandContext/onTap/innertubeCommand/browseEndpoint/browseId")
        .or_else(|| obj.get("channelId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
        .map(ToString::to_string)
        .or_else(|| extract_lockup_metadata_channel_id(obj));
    let thumb_url = obj
        .pointer("/contentImage/thumbnailViewModel/image/sources")
        .and_then(Value::as_array)
        .and_then(|arr| pick_innertube_thumbnail_from_array(arr))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    Some(YouTubeVideo {
        category: String::new(),
        video_id,
        title,
        channel,
        channel_id,
        duration_secs: duration_secs.unwrap_or(0),
        thumb_url,
    })
}

/// Extract the owner channel ID strictly from the primary channel slot (`metadataRows[0].metadataParts[0]`).
/// Fails closed (`None`) on secondary rows/parts, nonzero `startIndex`, or multi-channel collaborator runs so
/// Kids Mode can never inherit an unrelated collaborator's allowlisted channel ID.
fn extract_lockup_metadata_channel_id(obj: &Value) -> Option<String> {
    let runs = obj
        .pointer("/metadata/lockupMetadataViewModel/metadata/contentMetadataViewModel/metadataRows/0/metadataParts/0/text/commandRuns")
        .and_then(Value::as_array)?;
    let first = runs.first()?;
    if first
        .get("startIndex")
        .and_then(Value::as_u64)
        .is_some_and(|idx| idx != 0)
    {
        return None;
    }
    let owner_id = first
        .pointer("/onTap/innertubeCommand/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| crate::youtube_policy::is_valid_channel_id(id))?;
    // Fail closed if another commandRun in the same text names a different channel (collaborator).
    for extra in runs.iter().skip(1) {
        if let Some(other) = extra
            .pointer("/onTap/innertubeCommand/browseEndpoint/browseId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
            && other != owner_id
        {
            return None;
        }
    }
    Some(owner_id.to_string())
}

fn is_shorts_video_renderer(obj: &Value) -> bool {
    if obj.pointer("/navigationEndpoint/reelWatchEndpoint").is_some() {
        return true;
    }
    if obj
        .pointer("/navigationEndpoint/commandMetadata/webCommandMetadata/url")
        .and_then(Value::as_str)
        .is_some_and(|u| u.starts_with("/shorts/"))
    {
        return true;
    }
    if let Some(overlays) = obj.get("thumbnailOverlays").and_then(Value::as_array) {
        for overlay in overlays {
            let style = overlay
                .pointer("/thumbnailOverlayTimeStatusRenderer/style")
                .and_then(Value::as_str)
                .unwrap_or("");
            if style.eq_ignore_ascii_case("SHORTS") {
                return true;
            }
        }
    }
    false
}

fn is_shorts_lockup_view_model(obj: &Value) -> bool {
    if obj
        .pointer("/rendererContext/commandContext/onTap/innertubeCommand/reelWatchEndpoint")
        .is_some()
    {
        return true;
    }
    if obj
        .pointer("/rendererContext/commandContext/onTap/innertubeCommand/commandMetadata/webCommandMetadata/url")
        .and_then(Value::as_str)
        .is_some_and(|u| u.starts_with("/shorts/"))
    {
        return true;
    }
    let overlays = obj
        .pointer("/contentImage/thumbnailViewModel/overlays")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for overlay in std::iter::once(obj).chain(overlays) {
        if overlay
            .pointer("/thumbnailOverlayTimeStatusRenderer/style")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("SHORTS"))
        {
            return true;
        }
        for path in [
            "/thumbnailBottomOverlayViewModel/badges",
            "/thumbnailOverlayBadgeViewModel/thumbnailBadges",
        ] {
            if let Some(badges) = overlay.pointer(path).and_then(Value::as_array) {
                for badge in badges {
                    let badge = badge.get("thumbnailBadgeViewModel").unwrap_or(badge);
                    let style = badge
                        .get("badgeStyle")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if style.to_ascii_uppercase().contains("SHORTS") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Containers in `/youtubei/v1/search` responses that must never contribute playable search results
/// (sponsored ads, Shorts carousels, and right-hand sidebar panels).
const INNERTUBE_SEARCH_BLOCKED_CONTAINERS: &[&str] = &[
    "adSlotRenderer",
    "promotedSparklesWebRenderer",
    "inFeedAdLayoutRenderer",
    "promotedVideoRenderer",
    "searchPyvRenderer",
    "reelShelfRenderer",
    "gridShelfViewModel",
    "secondaryContents",
];

/// Non-organic horizontal/topic shelves in universal `/youtubei/v1/search` responses
/// ("Latest from ...", "People also watched", "For you", artist `- Topic` header cards).
/// Skipped during the primary organic search pass so they never displace YouTube's top ranked
/// videos; consulted only if organic extraction across fetched pages finds zero videos.
const INNERTUBE_SEARCH_DEFERRED_CONTAINERS: &[&str] = &[
    "shelfRenderer",
    "officialCardViewModel",
    "horizontalCardListRenderer",
    "watchCardSectionSequenceRenderer",
];

fn innertube_search_words(raw: &str) -> Vec<String> {
    raw.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Return `(applied, suggested)` spell-correction flags from a `/youtubei/v1/search` response.
fn detect_innertube_spell_correction(val: &Value, depth: usize) -> (bool, bool) {
    if depth >= MAX_INNERTUBE_JSON_DEPTH {
        return (false, false);
    }
    match val {
        Value::Object(map) => {
            let mut applied = map.contains_key("showingResultsForRenderer")
                || map.contains_key("includingResultsForRenderer");
            let mut suggested = map.contains_key("didYouMeanRenderer");
            if applied && suggested {
                return (true, true);
            }
            for (k, child) in map {
                if INNERTUBE_SEARCH_BLOCKED_CONTAINERS.contains(&k.as_str()) {
                    continue;
                }
                let (a, s) = detect_innertube_spell_correction(child, depth + 1);
                applied |= a;
                suggested |= s;
                if applied && suggested {
                    return (true, true);
                }
            }
            (applied, suggested)
        }
        Value::Array(items) => {
            let mut applied = false;
            let mut suggested = false;
            for child in items {
                let (a, s) = detect_innertube_spell_correction(child, depth + 1);
                applied |= a;
                suggested |= s;
                if applied && suggested {
                    return (true, true);
                }
            }
            (applied, suggested)
        }
        _ => (false, false),
    }
}

fn search_continuation(val: &Value, depth: usize) -> Option<&str> {
    if depth >= MAX_INNERTUBE_JSON_DEPTH {
        return None;
    }
    match val {
        Value::Object(map) => map.get("continuationItemRenderer")
            .and_then(|item| item.pointer("/continuationEndpoint/continuationCommand/token"))
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .or_else(|| {
                map.iter().find_map(|(k, child)| {
                    if INNERTUBE_SEARCH_BLOCKED_CONTAINERS.contains(&k.as_str()) {
                        None
                    } else {
                        search_continuation(child, depth + 1)
                    }
                })
            }),
        Value::Array(items) => items.iter().find_map(|child| search_continuation(child, depth + 1)),
        _ => None,
    }
}

fn collect_innertube_search_videos_depth(
    val: &Value,
    filter: SearchVideoFilter,
    depth: usize,
    include_deferred_shelves: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<YouTubeVideo>,
    shorts_skipped: &mut usize,
    duration_skipped: &mut usize,
) {
    let limit = filter.limit;
    if out.len() >= limit || depth >= MAX_INNERTUBE_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            for renderer_key in ["videoRenderer", "gridVideoRenderer", "compactVideoRenderer"] {
                if let Some(renderer) = map.get(renderer_key) {
                    if is_shorts_video_renderer(renderer) {
                        *shorts_skipped += 1;
                        continue;
                    }
                    if let Some(video) = parse_innertube_video_renderer(renderer) {
                        if filter.require_duration && video.duration_secs == 0 {
                            *duration_skipped += 1;
                            continue;
                        }
                        if seen.insert(video.video_id.clone()) {
                            out.push(video);
                            if out.len() >= limit {
                                return;
                            }
                        }
                    }
                }
            }
            if let Some(lockup) = map.get("lockupViewModel") {
                if is_shorts_lockup_view_model(lockup) {
                    *shorts_skipped += 1;
                } else if let Some(video) = parse_innertube_lockup_view_model(lockup) {
                    if filter.require_duration && video.duration_secs == 0 {
                        *duration_skipped += 1;
                    } else if seen.insert(video.video_id.clone()) {
                        out.push(video);
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            for (k, child) in map {
                if matches!(k.as_str(), "reelShelfRenderer" | "gridShelfViewModel") {
                    *shorts_skipped += 1;
                    continue;
                }
                if matches!(
                    k.as_str(),
                    "videoRenderer" | "gridVideoRenderer" | "compactVideoRenderer" | "lockupViewModel"
                ) || INNERTUBE_SEARCH_BLOCKED_CONTAINERS.contains(&k.as_str())
                    || (!include_deferred_shelves
                        && INNERTUBE_SEARCH_DEFERRED_CONTAINERS.contains(&k.as_str()))
                {
                    continue;
                }
                collect_innertube_search_videos_depth(
                    child,
                    filter,
                    depth + 1,
                    include_deferred_shelves,
                    seen,
                    out,
                    shorts_skipped,
                    duration_skipped,
                );
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_innertube_search_videos_depth(
                    child,
                    filter,
                    depth + 1,
                    include_deferred_shelves,
                    seen,
                    out,
                    shorts_skipped,
                    duration_skipped,
                );
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn collect_innertube_videos_depth(
    val: &Value,
    limit: usize,
    depth: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<YouTubeVideo>,
) {
    if out.len() >= limit || depth >= MAX_INNERTUBE_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            for renderer_key in ["videoRenderer", "gridVideoRenderer", "compactVideoRenderer"] {
                if let Some(renderer) = map.get(renderer_key)
                    && let Some(video) = parse_innertube_video_renderer(renderer)
                    && seen.insert(video.video_id.clone())
                {
                    out.push(video);
                    if out.len() >= limit {
                        return;
                    }
                }
            }
            if let Some(lockup) = map.get("lockupViewModel")
                && let Some(video) = parse_innertube_lockup_view_model(lockup)
                && seen.insert(video.video_id.clone())
            {
                out.push(video);
                if out.len() >= limit {
                    return;
                }
            }
            for (k, child) in map {
                if matches!(
                    k.as_str(),
                    "videoRenderer" | "gridVideoRenderer" | "compactVideoRenderer" | "lockupViewModel"
                ) {
                    continue;
                }
                collect_innertube_videos_depth(child, limit, depth + 1, seen, out);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_innertube_videos_depth(child, limit, depth + 1, seen, out);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Google OAuth Device Flow / TV-code linking configuration.
#[derive(Clone)]
pub struct YouTubeDeviceFlowConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub device_code_url: String,
    pub token_url: String,
    pub scope: String,
    pub timeout: Duration,
}

impl fmt::Debug for YouTubeDeviceFlowConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YouTubeDeviceFlowConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "<redacted>"))
            .field("device_code_url", &self.device_code_url)
            .field("token_url", &self.token_url)
            .field("scope", &self.scope)
            .finish()
    }
}

impl YouTubeDeviceFlowConfig {
    /// Build a standard Google TV-code Device Flow config.
    /// Explicitly omits Calendar scopes per `SECURITY.md`.
    pub fn google_default(client_id: impl Into<String>, client_secret: Option<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret,
            device_code_url: DEFAULT_GOOGLE_DEVICE_CODE_URL.to_string(),
            token_url: DEFAULT_GOOGLE_TOKEN_URL.to_string(),
            scope: YOUTUBE_DEVICE_SCOPES.to_string(),
            timeout: DEFAULT_YOUTUBE_HTTP_TIMEOUT,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.client_id.trim().is_empty() {
            return Err("YouTube device-flow client_id must not be empty".into());
        }
        if self.scope.to_ascii_lowercase().contains("calendar") {
            return Err(
                "YouTube OAuth device flow must NOT request Calendar scopes (use read-only iCal instead)"
                    .into(),
            );
        }
        Ok(())
    }
}

/// TV-code / Google OAuth Device Flow sign-in state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum YouTubeLinkState {
    Unlinked,
    PendingCode {
        user_code: String,
        verification_url: String,
        expires_at_unix: u64,
    },
    Linked {
        account_label: String,
    },
}

struct DeviceLink {
    state: YouTubeLinkState,
    device_code: Option<String>,
    generation: u64,
}

impl DeviceLink {
    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.device_code = None;
        if matches!(self.state, YouTubeLinkState::PendingCode { .. }) {
            self.state = YouTubeLinkState::Unlinked;
        }
    }

    fn expire(&mut self, now: u64) {
        if matches!(&self.state, YouTubeLinkState::PendingCode { expires_at_unix, .. } if now >= *expires_at_unix)
        {
            self.cancel();
        }
    }
}

/// Active playback state for the single-mixer YouTube controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YouTubeStatus {
    Idle,
    Browsing,
    Playing,
    Paused,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub enum EosAutoplayAdvance {
    Advanced {
        playback: YouTubePlaybackState,
        launch_revision: u64,
        stop_revision: u64,
    },
    FinishWithoutAutoplay,
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EosCountdownTick {
    Updated,
    FinishWithoutAutoplay,
    Superseded,
}

/// Original sender indices survive malformed rows and skips. IDs are shared across UI snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct YouTubeCastPlaylist {
    list_id: Option<String>,
    index: usize,
    entries: Arc<[(usize, String)]>,
}

impl YouTubeCastPlaylist {
    fn ordered(&self) -> bool {
        self.entries.len() > 1
    }

    fn select(&self, id: &str, forward: bool) -> Option<Self> {
        let matches = |(index, vid): &&(usize, String)| {
            vid == id && if forward { *index > self.index } else { *index < self.index }
        };
        let (index, _) = if forward {
            self.entries.iter().find(matches)
        } else {
            self.entries.iter().rev().find(matches)
        }?;
        Some(Self { index: *index, ..self.clone() })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubePlaybackState {
    pub status: YouTubeStatus,
    pub viewer_backend: YouTubeViewerBackend,
    pub viewer_url: Option<String>,
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub duration_secs: u64,
    pub position_secs: u64,
    pub thumb_url: Option<String>,
    #[serde(default = "default_true")]
    pub autoplay_next: bool,
    #[serde(default)]
    pub up_next: Vec<YouTubeVideo>,
    #[serde(skip)]
    cast_playlist: Option<YouTubeCastPlaylist>,
    #[serde(default)]
    pub eos_countdown_secs: Option<u8>,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub captions_enabled: bool,
    #[serde(default)]
    pub caption_lang: Option<String>,
    #[serde(default)]
    pub chapters: Vec<YouTubeChapter>,
    #[serde(default)]
    pub highlight_secs: Option<u64>,
    #[serde(default)]
    pub sponsor_segments: Vec<SponsorSkipSegment>,
    #[serde(skip)]
    pending_seek: Option<(u64, Instant)>,
}

impl Default for YouTubePlaybackState {
    fn default() -> Self {
        Self {
            status: YouTubeStatus::Idle,
            viewer_backend: YouTubeViewerBackend::NativeGStreamer,
            viewer_url: None,
            video_id: None,
            title: None,
            channel: None,
            channel_id: None,
            duration_secs: 0,
            position_secs: 0,
            thumb_url: None,
            autoplay_next: true,
            up_next: Vec::new(),
            cast_playlist: None,
            eos_countdown_secs: None,
            audio_only: false,
            captions_enabled: false,
            caption_lang: None,
            chapters: Vec::new(),
            highlight_secs: None,
            sponsor_segments: Vec::new(),
            pending_seek: None,
        }
    }
}

#[derive(Debug, Default)]
struct YouTubeEnrichmentCache {
    video_id: Option<String>,
    caption_tracks: Vec<YouTubeCaptionTrack>,
    caption_translatable: HashMap<String, bool>,
    cues: Vec<YouTubeCaptionCue>,
    cues_lang: Option<String>,
    chapters_are_auto: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct YouTubeVisitorState {
    #[serde(default)]
    visitor_data: Option<String>,
    #[serde(default)]
    created_epoch: i64,
    #[serde(default)]
    reroll_epochs: Vec<i64>,
}

#[derive(Debug, Default)]
struct BotWallState {
    consecutive_hits: u32,
    backoff_until: Option<Instant>,
    last_backoff_secs: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YouTubeClientOverrideEntry {
    client_name: String,
    client_version: String,
    #[serde(default)]
    os_version: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
}

#[derive(Debug, Clone)]
struct EffectiveInnertubeProfile {
    client_name: &'static str,
    client_id: &'static str,
    client_version: String,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: String,
    android_sdk_version: Option<u32>,
    user_agent: String,
}

impl From<&InnertubePlayerProfile> for EffectiveInnertubeProfile {
    fn from(p: &InnertubePlayerProfile) -> Self {
        Self {
            client_name: p.client_name,
            client_id: p.client_id,
            client_version: p.client_version.to_string(),
            device_make: p.device_make,
            device_model: p.device_model,
            os_name: p.os_name,
            os_version: p.os_version.to_string(),
            android_sdk_version: p.android_sdk_version,
            user_agent: p.user_agent.to_string(),
        }
    }
}

fn now_unix_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn is_valid_visitor_data(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 512
        && !has_forbidden_control_chars(raw)
        && raw.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn is_valid_override_token(raw: &str, max_len: usize) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= max_len
        && !has_forbidden_control_chars(raw)
        && !raw.contains("://")
}

/// Unified YouTube service: native 30 fps player (plus CatTube / mpv_ytdlp),
/// catalog search, TV-code OAuth, stream resolution, Lounge cast helpers, and single-mixer state.
pub struct YouTubeService {
    provider: Arc<dyn YouTubeCatalogProvider>,
    viewer_backend: YouTubeViewerBackend,
    viewer_ready: AtomicBool,
    playback: Mutex<YouTubePlaybackState>,
    launch_revision: AtomicU64,
    stop_revision: AtomicU64,
    external_stop_revision: AtomicU64,
    control_revision: AtomicU64,
    seek_revision: AtomicU64,
    last_results: Mutex<Vec<YouTubeVideo>>,
    history: Mutex<Vec<YouTubeVideo>>,
    recent_ids: Mutex<Vec<String>>,
    latest_played: Mutex<Vec<YouTubeVideo>>,
    stream_cache: Mutex<HashMap<String, (Instant, ResolvedYouTubeStreams)>>,
    deprioritized_clients: Mutex<HashMap<String, Vec<(String, Instant)>>>,
    in_flight_resolves: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    state_dir: Mutex<Option<PathBuf>>,
    visitor_state: Mutex<YouTubeVisitorState>,
    bot_wall: Mutex<BotWallState>,
    browse_category: Mutex<String>,
    device_link: Mutex<DeviceLink>,
    device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    innertube_base_url: String,
    sponsorblock_base_url: String,
    sponsorblock_enabled: AtomicBool,
    dearrow_enabled: AtomicBool,
    enrichment: Mutex<YouTubeEnrichmentCache>,
    policy_store: std::sync::RwLock<Option<Arc<crate::youtube_policy::YouTubePolicyStore>>>,
    history_store: std::sync::RwLock<Option<Arc<crate::youtube_policy::YouTubeHistoryStore>>>,
    last_history_saved: Mutex<Option<(String, u64)>>,
    lounge_status: Mutex<YouTubeLoungePublicStatus>,
    http: reqwest::Client,
    lounge_stream_http: reqwest::Client,
    #[cfg(test)]
    before_stop_lock_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_commit_lock_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    in_commit_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl YouTubeService {
    pub fn new(
        provider: Arc<dyn YouTubeCatalogProvider>,
        device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    ) -> Result<Self, String> {
        Self::with_backend(
            provider,
            YouTubeViewerBackend::NativeGStreamer,
            device_flow_cfg,
        )
    }

    pub fn with_backend(
        provider: Arc<dyn YouTubeCatalogProvider>,
        viewer_backend: YouTubeViewerBackend,
        device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    ) -> Result<Self, String> {
        if let Some(ref cfg) = device_flow_cfg {
            cfg.validate()?;
        }
        ensure_rustls_crypto_provider();
        let timeout = device_flow_cfg
            .as_ref()
            .map(|c| c.timeout)
            .unwrap_or(DEFAULT_YOUTUBE_HTTP_TIMEOUT);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("init youtube http client: {e}"))?;
        let lounge_stream_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("init youtube lounge stream http client: {e}"))?;
        let mut initial_pb = YouTubePlaybackState::default();
        initial_pb.viewer_backend = viewer_backend;
        Ok(Self {
            provider,
            viewer_backend,
            viewer_ready: AtomicBool::new(true),
            playback: Mutex::new(initial_pb),
            launch_revision: AtomicU64::new(0),
            stop_revision: AtomicU64::new(0),
            external_stop_revision: AtomicU64::new(0),
            control_revision: AtomicU64::new(0),
            seek_revision: AtomicU64::new(0),
            last_results: Mutex::new(Vec::new()),
            history: Mutex::new(Vec::new()),
            recent_ids: Mutex::new(Vec::new()),
            latest_played: Mutex::new(Vec::new()),
            stream_cache: Mutex::new(HashMap::new()),
            deprioritized_clients: Mutex::new(HashMap::new()),
            in_flight_resolves: Mutex::new(HashMap::new()),
            state_dir: Mutex::new(None),
            visitor_state: Mutex::new(YouTubeVisitorState::default()),
            bot_wall: Mutex::new(BotWallState::default()),
            browse_category: Mutex::new("All".to_string()),
            device_link: Mutex::new(DeviceLink {
                state: YouTubeLinkState::Unlinked,
                device_code: None,
                generation: 0,
            }),
            device_flow_cfg,
            innertube_base_url: DEFAULT_YOUTUBE_INNERTUBE_BASE_URL.to_string(),
            sponsorblock_base_url: crate::youtube_enrichment::DEFAULT_SPONSORBLOCK_BASE_URL
                .to_string(),
            sponsorblock_enabled: AtomicBool::new(true),
            dearrow_enabled: AtomicBool::new(false),
            enrichment: Mutex::new(YouTubeEnrichmentCache::default()),
            policy_store: std::sync::RwLock::new(None),
            history_store: std::sync::RwLock::new(None),
            last_history_saved: Mutex::new(None),
            lounge_status: Mutex::new(YouTubeLoungePublicStatus::default()),
            http,
            lounge_stream_http,
            #[cfg(test)]
            before_stop_lock_hook: Mutex::new(None),
            #[cfg(test)]
            before_commit_lock_hook: Mutex::new(None),
            #[cfg(test)]
            in_commit_hook: Mutex::new(None),
        })
    }

    /// Attach a persistent state directory for hot-reloaded `youtube-clients.json` overrides and
    /// 7-day `0600` `youtube-visitor.json` session persistence.
    pub fn with_state_dir(mut self, dir: PathBuf) -> Self {
        *self.state_dir.get_mut().unwrap() = Some(dir.clone());
        self.load_visitor_state_from_dir(&dir);
        self
    }

    /// Attach a persistent state directory only if none has been configured yet.
    pub(crate) fn set_state_dir_if_unset(&self, dir: PathBuf) {
        let should_load = {
            let mut slot = self.state_dir.lock().unwrap();
            if slot.is_some() {
                false
            } else {
                *slot = Some(dir.clone());
                true
            }
        };
        if should_load {
            self.load_visitor_state_from_dir(&dir);
        }
    }

    /// Attach the canonical Kids/Calm policy store enforced fail-closed across search, playback,
    /// cast, stream resolution, EOS autoplay, and radio mix.
    pub fn set_policy_store(&self, store: Arc<crate::youtube_policy::YouTubePolicyStore>) {
        *self.policy_store.write().unwrap() = Some(store);
    }

    pub fn policy_store(&self) -> Option<Arc<crate::youtube_policy::YouTubePolicyStore>> {
        self.policy_store.read().unwrap().clone()
    }

    /// Attach the bounded local watch-history store (`youtube-history.json`).
    pub fn set_history_store(&self, store: Arc<crate::youtube_policy::YouTubeHistoryStore>) {
        *self.history_store.write().unwrap() = Some(store);
    }

    pub fn history_store(&self) -> Option<Arc<crate::youtube_policy::YouTubeHistoryStore>> {
        self.history_store.read().unwrap().clone()
    }

    /// Erase in-memory and on-disk `youtube-visitor.json` session data (called on Unpair-All).
    pub fn erase_visitor_data(&self) {
        *self.visitor_state.lock().unwrap() = YouTubeVisitorState::default();
        if let Some(dir) = self.state_dir.lock().unwrap().clone() {
            let path = dir.join(YOUTUBE_VISITOR_STATE_FILE);
            let _ = std::fs::remove_file(&path);
        }
        tracing::info!(
            event = "yt_visitor_erased",
            "erased youtube visitor session state"
        );
    }

    fn is_kids_mode_active(&self) -> bool {
        self.policy_store()
            .is_some_and(|p| p.is_kids_mode_active())
    }

    fn is_video_allowed_by_policy(&self, video: &YouTubeVideo) -> bool {
        self.policy_store()
            .is_none_or(|p| p.is_channel_allowed(video.channel_id.as_deref()))
    }

    fn check_video_policy(
        &self,
        channel_id: Option<&str>,
        is_audio_only: bool,
        is_music: bool,
    ) -> Result<(), String> {
        let Some(policy) = self.policy_store() else {
            return Ok(());
        };
        if let Some(reason) = policy.blocked_reason(is_audio_only, is_music) {
            tracing::info!(
                event = "yt_policy_blocked",
                reason = reason.as_str(),
                audio_only = is_audio_only,
                "youtube playback blocked by kids schedule or limit"
            );
            return Err(format!("YouTube playback blocked by Kids Mode ({reason})"));
        }
        if !policy.is_channel_allowed(channel_id) {
            tracing::info!(
                event = "yt_policy_blocked",
                reason = "channel_not_allowed",
                has_channel_id = channel_id.is_some(),
                "youtube playback blocked by kids channel allowlist"
            );
            return Err("YouTube video is not on the household Kids Mode allowlist".to_string());
        }
        Ok(())
    }

    fn filter_videos_for_policy(&self, videos: Vec<YouTubeVideo>) -> Vec<YouTubeVideo> {
        let Some(policy) = self.policy_store() else {
            return videos;
        };
        let mut out = if policy.is_kids_mode_active() {
            videos
                .into_iter()
                .filter(|v| policy.is_channel_allowed(v.channel_id.as_deref()))
                .collect()
        } else {
            videos
        };
        if policy.is_calm_browse() {
            // Calm Browse drops Shorts (#shorts or duration <= 60s) and prioritizes continue-watching & allowlisted channels.
            out.retain(|v| !v.is_short());
            let history_ids: HashSet<String> = self
                .history_store()
                .map(|h| {
                    h.list(crate::youtube_policy::MAX_YOUTUBE_HISTORY_ENTRIES)
                        .into_iter()
                        .map(|e| e.video_id)
                        .collect()
                })
                .unwrap_or_default();
            let allowlist_ids: HashSet<String> = policy
                .snapshot()
                .household_allowlist
                .into_iter()
                .map(|c| c.channel_id)
                .collect();
            out.sort_by_key(|v| {
                if history_ids.contains(&v.video_id) {
                    0u8
                } else if v
                    .channel_id
                    .as_deref()
                    .is_some_and(|cid| allowlist_ids.contains(cid))
                {
                    1u8
                } else {
                    2u8
                }
            });
        }
        out
    }

    fn record_history_from_pb_locked(&self, pb: &YouTubePlaybackState, force: bool) {
        let Some(history) = self.history_store() else {
            return;
        };
        let Some(vid) = pb.video_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if !force {
            let saved = self.last_history_saved.lock().unwrap();
            if let Some((ref last_vid, last_pos)) = *saved
                && last_vid == vid
                && !(pb.position_secs > 0 && last_pos == 0)
                && pb.position_secs.abs_diff(last_pos) < 5
            {
                return;
            }
        }
        *self.last_history_saved.lock().unwrap() = Some((vid.to_string(), pb.position_secs));
        history.record_position(crate::youtube_policy::YouTubeHistoryEntry {
            video_id: vid.to_string(),
            title: pb
                .title
                .clone()
                .unwrap_or_else(|| "YouTube Video".to_string()),
            channel: pb
                .channel
                .clone()
                .unwrap_or_else(|| "YouTube".to_string()),
            channel_id: pb.channel_id.clone(),
            position_secs: pb.position_secs,
            duration_secs: pb.duration_secs,
            audio_only: pb.audio_only,
            updated_at_epoch: now_unix_epoch_secs(),
        });
    }

    /// Evict cached streams for `video_id` and optionally deprioritize `deprioritize_client`
    /// for 10 minutes so the next resolve tries healthy InnerTube clients first.
    pub fn invalidate_stream_cache(&self, video_id: &str, deprioritize_client: Option<&str>) {
        let vid = video_id.trim();
        if vid.is_empty() {
            return;
        }
        self.stream_cache.lock().unwrap().remove(vid);
        if let Some(client) = deprioritize_client
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut map = self.deprioritized_clients.lock().unwrap();
            let now = Instant::now();
            map.retain(|_, entries| {
                entries.retain(|(_, ts)| {
                    now.saturating_duration_since(*ts) < YOUTUBE_DEPRIORITIZED_CLIENT_TTL
                });
                !entries.is_empty()
            });
            let entries = map.entry(vid.to_string()).or_default();
            entries.retain(|(c, _)| !c.eq_ignore_ascii_case(client));
            entries.push((client.to_string(), now));
        }
    }

    /// Returns `true` while an exponential `BOT_WALL` backoff window is active.
    pub fn is_bot_wall_active(&self) -> bool {
        let mut state = self.bot_wall.lock().unwrap();
        if let Some(until) = state.backoff_until {
            if Instant::now() < until {
                return true;
            }
            state.backoff_until = None;
        }
        false
    }

    /// Returns `true` when background up-next stream prewarming is permitted (suppressed during
    /// active `BOT_WALL` backoff to avoid exacerbating anti-bot rate limits).
    pub fn prewarm_up_next_allowed(&self) -> bool {
        !self.is_bot_wall_active()
    }

    fn load_visitor_state_from_dir(&self, dir: &Path) {
        let path = dir.join(YOUTUBE_VISITOR_STATE_FILE);
        let Ok(Some(bytes)) = read_private_regular_file(&path, MAX_YOUTUBE_VISITOR_FILE_BYTES)
        else {
            return;
        };
        let Ok(mut loaded) = serde_json::from_slice::<YouTubeVisitorState>(&bytes) else {
            return;
        };
        let now = now_unix_epoch_secs();
        loaded
            .reroll_epochs
            .retain(|&ts| ts > 0 && now.saturating_sub(ts) < YOUTUBE_VISITOR_REROLL_WINDOW_SECS);
        let valid_vd = loaded
            .visitor_data
            .as_deref()
            .filter(|vd| is_valid_visitor_data(vd))
            .is_some();
        let expired = loaded.created_epoch <= 0
            || now.saturating_sub(loaded.created_epoch) >= YOUTUBE_VISITOR_TTL_SECS;
        if !valid_vd || expired {
            loaded.visitor_data = None;
            loaded.created_epoch = 0;
        }
        *self.visitor_state.lock().unwrap() = loaded;
    }

    fn persist_visitor_state_snapshot(&self, snapshot: &YouTubeVisitorState) {
        let Some(dir) = self.state_dir.lock().unwrap().clone() else {
            return;
        };
        if let Ok(bytes) = serde_json::to_vec(snapshot) {
            let _ = write_file_atomic_durable(&dir.join(YOUTUBE_VISITOR_STATE_FILE), &bytes, 0o600);
        }
    }

    fn current_visitor_data(&self) -> Option<String> {
        let now = now_unix_epoch_secs();
        let mut st = self.visitor_state.lock().unwrap();
        if let Some(ref vd) = st.visitor_data {
            let expired = st.created_epoch <= 0
                || now.saturating_sub(st.created_epoch) >= YOUTUBE_VISITOR_TTL_SECS;
            if !expired && is_valid_visitor_data(vd) {
                return Some(vd.clone());
            }
            st.visitor_data = None;
            st.created_epoch = 0;
        }
        None
    }

    fn record_visitor_data_if_needed(&self, candidate: Option<&str>) {
        let Some(raw) = candidate.map(str::trim).filter(|s| is_valid_visitor_data(s)) else {
            return;
        };
        let now = now_unix_epoch_secs();
        let updated = {
            let mut st = self.visitor_state.lock().unwrap();
            let needs_refresh = st.visitor_data.is_none()
                || st.created_epoch <= 0
                || now.saturating_sub(st.created_epoch) >= YOUTUBE_VISITOR_TTL_SECS;
            if needs_refresh {
                st.visitor_data = Some(raw.to_string());
                st.created_epoch = now;
                Some(st.clone())
            } else {
                None
            }
        };
        if let Some(snapshot) = updated {
            self.persist_visitor_state_snapshot(&snapshot);
        }
    }

    fn reroll_visitor_data_on_bot_wall(&self) {
        let now = now_unix_epoch_secs();
        let updated = {
            let mut st = self.visitor_state.lock().unwrap();
            st.reroll_epochs
                .retain(|&ts| ts > 0 && now.saturating_sub(ts) < YOUTUBE_VISITOR_REROLL_WINDOW_SECS);
            if st.reroll_epochs.len() < YOUTUBE_VISITOR_MAX_REROLLS_PER_WINDOW {
                st.visitor_data = None;
                st.created_epoch = 0;
                st.reroll_epochs.push(now);
                Some(st.clone())
            } else {
                None
            }
        };
        if let Some(snapshot) = updated {
            self.persist_visitor_state_snapshot(&snapshot);
        }
    }

    fn record_bot_wall_hit(&self) -> u64 {
        let backoff_secs = {
            let mut bw = self.bot_wall.lock().unwrap();
            bw.consecutive_hits = bw.consecutive_hits.saturating_add(1);
            let shift = bw.consecutive_hits.saturating_sub(1).min(10);
            let secs = YOUTUBE_BOT_WALL_BASE_BACKOFF_SECS
                .saturating_mul(1u64 << shift)
                .min(YOUTUBE_BOT_WALL_MAX_BACKOFF_SECS);
            bw.backoff_until = Some(Instant::now() + Duration::from_secs(secs));
            bw.last_backoff_secs = secs;
            bw.last_backoff_secs
        };
        self.reroll_visitor_data_on_bot_wall();
        tracing::warn!(
            event = "yt_bot_wall",
            backoff_secs = backoff_secs,
            "youtube bot wall backoff active"
        );
        backoff_secs
    }

    fn reset_bot_wall(&self) {
        let mut bw = self.bot_wall.lock().unwrap();
        bw.consecutive_hits = 0;
        bw.backoff_until = None;
        bw.last_backoff_secs = 0;
    }

    fn effective_player_profiles(&self) -> Vec<EffectiveInnertubeProfile> {
        let defaults: Vec<EffectiveInnertubeProfile> = INNERTUBE_PLAYER_PROFILES
            .iter()
            .map(EffectiveInnertubeProfile::from)
            .collect();
        let Some(dir) = self.state_dir.lock().unwrap().clone() else {
            return defaults;
        };
        let path = dir.join(YOUTUBE_CLIENTS_OVERRIDE_FILE);
        let Ok(Some(bytes)) = read_private_regular_file(&path, MAX_YOUTUBE_CLIENTS_FILE_BYTES)
        else {
            return defaults;
        };
        let Ok(entries) = serde_json::from_slice::<Vec<YouTubeClientOverrideEntry>>(&bytes) else {
            return defaults;
        };
        if entries.is_empty() {
            return defaults;
        }
        let mut out = defaults.clone();
        let mut seen_clients = HashSet::new();
        for entry in entries {
            if !is_valid_override_token(&entry.client_name, 32)
                || !is_valid_override_token(&entry.client_version, 64)
            {
                return defaults;
            }
            if let Some(ref os_ver) = entry.os_version
                && !is_valid_override_token(os_ver, 64)
            {
                return defaults;
            }
            if let Some(ref ua) = entry.user_agent
                && !is_valid_override_token(ua, 256)
            {
                return defaults;
            }
            let Some(target) = out
                .iter_mut()
                .find(|p| p.client_name == entry.client_name.trim())
            else {
                return defaults;
            };
            if !seen_clients.insert(target.client_name) {
                return defaults;
            }
            target.client_version = entry.client_version.trim().to_string();
            if let Some(os_ver) = entry.os_version {
                target.os_version = os_ver.trim().to_string();
            }
            if let Some(ua) = entry.user_agent {
                target.user_agent = ua.trim().to_string();
            }
        }
        out
    }

    fn ordered_player_profiles_for_video(&self, vid: &str) -> Vec<EffectiveInnertubeProfile> {
        let mut profiles = self.effective_player_profiles();
        if self.is_kids_mode_active()
            && let Some(kids_pos) = profiles.iter().position(|p| p.client_name == "ANDROID_KIDS")
            && kids_pos > 0
        {
            let kids_profile = profiles.remove(kids_pos);
            profiles.insert(0, kids_profile);
        }
        let deprioritized: Vec<String> = {
            let mut map = self.deprioritized_clients.lock().unwrap();
            let now = Instant::now();
            if let Some(entries) = map.get_mut(vid) {
                entries.retain(|(_, ts)| {
                    now.saturating_duration_since(*ts) < YOUTUBE_DEPRIORITIZED_CLIENT_TTL
                });
                let names = entries.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>();
                if entries.is_empty() {
                    map.remove(vid);
                }
                names
            } else {
                Vec::new()
            }
        };
        if deprioritized.is_empty() {
            return profiles;
        }
        let mut normal = Vec::with_capacity(profiles.len());
        let mut demoted = Vec::new();
        for profile in profiles {
            if deprioritized
                .iter()
                .any(|c| c.eq_ignore_ascii_case(profile.client_name))
            {
                demoted.push(profile);
            } else {
                normal.push(profile);
            }
        }
        normal.extend(demoted);
        normal
    }

    /// Override the Innertube/Lounge base URL (primarily for deterministic loopback tests).
    pub fn with_innertube_base_url(mut self, base_url: impl Into<String>) -> Result<Self, String> {
        let trimmed = base_url.into().trim().trim_end_matches('/').to_string();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("innertube base_url must start with http:// or https://".into());
        }
        self.innertube_base_url = trimmed;
        Ok(self)
    }

    /// Override the SponsorBlock / DeArrow base URL (primarily for deterministic loopback tests).
    pub fn with_sponsorblock_base_url(
        mut self,
        base_url: impl Into<String>,
    ) -> Result<Self, String> {
        let trimmed = base_url.into().trim().trim_end_matches('/').to_string();
        let allow_loopback = reqwest::Url::parse(&trimmed)
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false);
        let policy = crate::youtube_enrichment::enrichment_ssrf_policy(allow_loopback);
        validate_ssrf_url(&trimmed, policy)
            .map_err(|e| format!("invalid sponsorblock base_url: {e}"))?;
        self.sponsorblock_base_url = trimmed;
        Ok(self)
    }

    /// Enable or disable SponsorBlock segment / highlight enrichment (default `true`).
    pub fn set_sponsorblock_enabled(&self, enabled: bool) {
        self.sponsorblock_enabled.store(enabled, Ordering::Release);
    }

    /// Enable or disable opt-in DeArrow title cleaning (default `false`).
    pub fn set_dearrow_enabled(&self, enabled: bool) {
        self.dearrow_enabled.store(enabled, Ordering::Release);
    }

    /// Toggle audio-only mode for YouTube playback, bumping `control_revision`.
    /// Disabling `audio_only` (restoring video) re-checks Kids Mode daily video cap, bedtime,
    /// and channel allowlist fail-closed so audio-only mode cannot bypass the video cap.
    pub fn set_audio_only(&self, enabled: bool) -> Result<bool, String> {
        let mut pb = self.playback.lock().unwrap();
        if !enabled && matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused) {
            let active_ch = pb.channel_id.clone().or_else(|| {
                pb.video_id
                    .as_deref()
                    .and_then(|vid| self.cached_streams_if_fresh(vid))
                    .and_then(|s| s.channel_id)
            });
            self.check_video_policy(active_ch.as_deref(), false, false)?;
        }
        pb.audio_only = enabled;
        self.control_revision.fetch_add(1, Ordering::AcqRel);
        Ok(pb.audio_only)
    }

    /// Re-evaluate active playback against current Kids Mode / allowlist / bedtime / daily-cap
    /// policy (e.g. immediately after Owner updates policy or syncs household allowlist).
    /// Stops active playback and returns `Some(reason)` if now disallowed.
    pub fn enforce_active_policy(&self) -> Option<String> {
        let mut pb = self.playback.lock().unwrap();
        if !matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused) {
            return None;
        }
        let active_ch = pb.channel_id.clone().or_else(|| {
            pb.video_id
                .as_deref()
                .and_then(|vid| self.cached_streams_if_fresh(vid))
                .and_then(|s| s.channel_id)
        });
        let Err(reason) = self.check_video_policy(active_ch.as_deref(), pb.audio_only, false)
        else {
            return None;
        };
        self.record_history_from_pb_locked(&pb, true);
        let autoplay_next = pb.autoplay_next;
        *pb = YouTubePlaybackState {
            status: YouTubeStatus::Idle,
            viewer_backend: self.viewer_backend,
            autoplay_next,
            ..YouTubePlaybackState::default()
        };
        self.clear_enrichment_for_video_locked(None);
        self.bump_stop_revision_locked();
        self.control_revision.fetch_add(1, Ordering::AcqRel);
        drop(pb);
        tracing::info!(
            event = "yt_policy_enforced_stop",
            "stopped active youtube playback after policy update"
        );
        Some(reason)
    }

    /// Enable/disable captions and optionally set a validated `^[a-z]{2,3}$` language code,
    /// bumping `control_revision`.
    pub fn set_captions(
        &self,
        enabled: bool,
        lang: Option<String>,
    ) -> Result<(bool, Option<String>), String> {
        if let Some(ref code) = lang
            && !crate::youtube_enrichment::is_valid_caption_lang(code)
        {
            return Err(format!(
                "invalid caption language '{code}' (expected 2-3 lowercase ASCII letters)"
            ));
        }
        let mut pb = self.playback.lock().unwrap();
        pb.captions_enabled = enabled;
        if let Some(code) = lang {
            pb.caption_lang = Some(code);
        }
        self.control_revision.fetch_add(1, Ordering::AcqRel);
        Ok((pb.captions_enabled, pb.caption_lang.clone()))
    }

    /// Seek active YouTube playback to an absolute timestamp in seconds.
    pub fn seek_to(&self, position_secs: u64) -> Result<YouTubePlaybackState, String> {
        let clamped = i64::try_from(position_secs).unwrap_or(i64::MAX);
        self.control("seek", Some(clamped))
    }

    /// Return the active cleaned WebVTT caption cue for `position_ms` when captions are enabled.
    pub fn active_caption_line(&self, position_ms: u64) -> Option<String> {
        let pb = self.playback.lock().unwrap();
        if !pb.captions_enabled {
            return None;
        }
        let vid = pb.video_id.as_deref()?;
        let enr = self.enrichment.lock().unwrap();
        if enr.video_id.as_deref() != Some(vid) {
            return None;
        }
        crate::youtube_enrichment::active_caption_line_from_cues(&enr.cues, position_ms)
    }

    /// Search active video chapters, caption transcript cues, or highlight peak for `query`.
    pub fn find_moment_secs(&self, query: &str) -> Option<(u64, String)> {
        let pb = self.playback.lock().unwrap();
        let vid = pb.video_id.as_deref()?;
        let enr = self.enrichment.lock().unwrap();
        let cues: &[YouTubeCaptionCue] = if enr.video_id.as_deref() == Some(vid) {
            &enr.cues
        } else {
            &[]
        };
        crate::youtube_enrichment::find_moment_in_chapters_or_cues(
            query,
            &pb.chapters,
            cues,
            pb.highlight_secs,
        )
    }

    /// Format compact redacted chapters (and optional highlight peak) for `# Live Device State`.
    pub fn compact_chapters_for_prompt(&self) -> Option<String> {
        let pb = self.playback.lock().unwrap();
        if !matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused) {
            return None;
        }
        crate::youtube_enrichment::format_compact_chapters_for_prompt(
            &pb.chapters,
            pb.highlight_secs,
        )
    }

    fn clear_enrichment_for_video_locked(&self, next_video_id: Option<&str>) {
        let mut enr = self.enrichment.lock().unwrap();
        enr.video_id = next_video_id.map(ToString::to_string);
        enr.caption_tracks.clear();
        enr.cues.clear();
        enr.cues_lang = None;
        enr.chapters_are_auto = false;
    }

    /// Fetch and cache cleaned WebVTT cues for the active video's current caption language
    /// when captions are enabled. Strictly fail-open and bounded.
    pub async fn fetch_captions_for_active(&self) -> usize {
        let (vid, launch_rev, stop_rev, desired_lang, tracks, translatable) = {
            let pb = self.playback.lock().unwrap();
            if !pb.captions_enabled {
                return 0;
            }
            let Some(vid) = pb.video_id.clone() else {
                return 0;
            };
            let launch_rev = self.launch_revision.load(Ordering::Acquire);
            let stop_rev = self.stop_revision.load(Ordering::Acquire);
            let desired_lang = pb.caption_lang.clone();
            let enr = self.enrichment.lock().unwrap();
            let already = enr.video_id.as_deref() == Some(vid.as_str())
                && !enr.cues.is_empty()
                && (desired_lang.is_none() || enr.cues_lang == desired_lang);
            let loaded_count = enr.cues.len();
            let mut tracks = if enr.video_id.as_deref() == Some(vid.as_str()) {
                enr.caption_tracks.clone()
            } else {
                Vec::new()
            };
            let translatable = enr.caption_translatable.clone();
            drop(enr);
            drop(pb);
            if already {
                return loaded_count;
            }
            if tracks.is_empty()
                && let Some(cached) = self.cached_streams_if_fresh(&vid)
            {
                tracks = cached.caption_tracks;
            }
            (vid, launch_rev, stop_rev, desired_lang, tracks, translatable)
        };

        let mut tracks = tracks;
        if tracks.is_empty() && !self.is_kids_mode_active() && !self.is_bot_wall_active() {
            let clean_base = self.innertube_base_url.trim_end_matches('/');
            let allow_loopback = reqwest::Url::parse(clean_base)
                .ok()
                .and_then(|u| u.host_str().map(is_loopback_host))
                .unwrap_or(false);
            let policy = youtube_ssrf_policy(allow_loopback);
            let player_url = format!("{clean_base}/youtubei/v1/player?prettyPrint=false");
            let vr_profile = EffectiveInnertubeProfile::from(&ANDROID_VR_CAPTION_PROFILE);
            if let Ok(vr_streams) = self
                .fetch_innertube_player_streams(&player_url, &vid, &vr_profile, allow_loopback, policy)
                .await
                && !vr_streams.caption_tracks.is_empty()
            {
                tracks = vr_streams.caption_tracks;
            }
        }

        let Some((track, tlang)) = crate::youtube_enrichment::select_caption_track(
            &tracks,
            desired_lang.as_deref(),
            &translatable,
        ) else {
            return 0;
        };
        let track_owned = track.clone();
        let effective_lang = tlang.clone().unwrap_or_else(|| track_owned.lang_code.clone());
        let allow_loopback = reqwest::Url::parse(self.innertube_base_url.trim_end_matches('/'))
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false);
        let cues = crate::youtube_enrichment::fetch_vtt_captions(
            &self.http,
            &track_owned,
            tlang.as_deref(),
            allow_loopback,
        )
        .await;
        if cues.is_empty() {
            return 0;
        }
        let count = cues.len();
        let mut pb = self.playback.lock().unwrap();
        if pb.video_id.as_deref() != Some(vid.as_str())
            || self.launch_revision.load(Ordering::Acquire) != launch_rev
            || self.stop_revision.load(Ordering::Acquire) != stop_rev
            || pb.caption_lang != desired_lang
        {
            return 0;
        }
        let mut enr = self.enrichment.lock().unwrap();
        enr.video_id = Some(vid);
        if !tracks.is_empty() && enr.caption_tracks.is_empty() {
            enr.caption_tracks = tracks;
        }
        enr.cues = cues;
        enr.cues_lang = Some(effective_lang);
        if pb.caption_lang.is_none() {
            pb.caption_lang = enr.cues_lang.clone();
        }
        count
    }

    /// Spawn strictly non-blocking background enrichment after playback starts: parses uploader
    /// description chapters, fetches SponsorBlock segments/highlight, optional DeArrow title,
    /// WebVTT captions, and computes zero-LLM TF-IDF auto-chapters when no uploader chapters exist.
    pub fn spawn_background_enrichment(
        self: &Arc<Self>,
        video_id: String,
        duration_secs: u64,
        description: Option<String>,
        caption_tracks: Vec<YouTubeCaptionTrack>,
    ) {
        let vid = video_id.trim().to_string();
        if !is_valid_youtube_video_id(&vid) {
            return;
        }

        let (
            expected_launch_rev,
            expected_stop_rev,
            effective_duration,
            desired_lang,
            effective_tracks,
            translatable_snapshot,
        ) = {
            let mut pb = self.playback.lock().unwrap();
            if pb.video_id.as_deref() != Some(vid.as_str()) {
                return;
            }
            let launch_rev = self.launch_revision.load(Ordering::Acquire);
            let stop_rev = self.stop_revision.load(Ordering::Acquire);
            let eff_dur = duration_secs.max(pb.duration_secs);
            let desired_lang = pb.caption_lang.clone();

            let mut enr = self.enrichment.lock().unwrap();
            if enr.video_id.as_deref() != Some(vid.as_str()) {
                enr.video_id = Some(vid.clone());
                enr.caption_tracks.clear();
                enr.cues.clear();
                enr.cues_lang = None;
                enr.chapters_are_auto = false;
            }
            if !caption_tracks.is_empty() {
                enr.caption_tracks = caption_tracks;
            }
            if let Some(ref desc) = description {
                let desc_chapters =
                    crate::youtube_enrichment::parse_description_chapters(desc, eff_dur);
                if !desc_chapters.is_empty() && (pb.chapters.is_empty() || enr.chapters_are_auto) {
                    pb.chapters = desc_chapters;
                    enr.chapters_are_auto = false;
                }
            }
            (
                launch_rev,
                stop_rev,
                eff_dur,
                desired_lang,
                enr.caption_tracks.clone(),
                enr.caption_translatable.clone(),
            )
        };

        let svc = Arc::clone(self);
        tokio::spawn(async move {
            svc.run_background_enrichment(
                vid,
                expected_launch_rev,
                expected_stop_rev,
                effective_duration,
                desired_lang,
                effective_tracks,
                translatable_snapshot,
            )
            .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_background_enrichment(
        &self,
        vid: String,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        effective_duration: u64,
        desired_lang: Option<String>,
        caption_tracks: Vec<YouTubeCaptionTrack>,
        translatable_snapshot: HashMap<String, bool>,
    ) {
        let run_sb = self.sponsorblock_enabled.load(Ordering::Acquire);
        let run_dearrow = self.dearrow_enabled.load(Ordering::Acquire);
        let vtt_allow_loopback =
            reqwest::Url::parse(self.innertube_base_url.trim_end_matches('/'))
                .ok()
                .and_then(|u| u.host_str().map(is_loopback_host))
                .unwrap_or(false);
        let selected_vtt = crate::youtube_enrichment::select_caption_track(
            &caption_tracks,
            desired_lang.as_deref(),
            &translatable_snapshot,
        )
        .map(|(t, tl)| (t.clone(), tl));

        let (sb_res, dearrow_title, vtt_cues) = tokio::join!(
            async {
                if run_sb {
                    crate::youtube_enrichment::fetch_sponsorblock_segments(
                        &self.http,
                        &self.sponsorblock_base_url,
                        &vid,
                    )
                    .await
                } else {
                    crate::youtube_enrichment::SponsorBlockResult::default()
                }
            },
            async {
                if run_dearrow {
                    crate::youtube_enrichment::fetch_dearrow_title(
                        &self.http,
                        &self.sponsorblock_base_url,
                        &vid,
                    )
                    .await
                } else {
                    None
                }
            },
            async {
                if let Some((ref track, ref tlang)) = selected_vtt {
                    crate::youtube_enrichment::fetch_vtt_captions(
                        &self.http,
                        track,
                        tlang.as_deref(),
                        vtt_allow_loopback,
                    )
                    .await
                } else {
                    Vec::new()
                }
            }
        );

        let needs_auto_chapters = {
            let pb = self.playback.lock().unwrap();
            pb.video_id.as_deref() == Some(vid.as_str())
                && self.launch_revision.load(Ordering::Acquire) == expected_launch_rev
                && self.stop_revision.load(Ordering::Acquire) == expected_stop_rev
                && pb.chapters.is_empty()
        };
        let auto_chapters = if needs_auto_chapters
            && effective_duration >= crate::youtube_enrichment::AUTO_CHAPTER_MIN_DURATION_SECS
            && !vtt_cues.is_empty()
        {
            crate::youtube_enrichment::generate_tfidf_auto_chapters(&vtt_cues, effective_duration)
        } else {
            Vec::new()
        };

        let fetched_lang = selected_vtt
            .as_ref()
            .map(|(track, tlang)| tlang.clone().unwrap_or_else(|| track.lang_code.clone()));

        let mut pb = self.playback.lock().unwrap();
        if pb.video_id.as_deref() != Some(vid.as_str())
            || self.launch_revision.load(Ordering::Acquire) != expected_launch_rev
            || self.stop_revision.load(Ordering::Acquire) != expected_stop_rev
        {
            return;
        }
        let mut enr = self.enrichment.lock().unwrap();
        if !sb_res.skip_segments.is_empty() {
            pb.sponsor_segments = sb_res.skip_segments;
        }
        if let Some(hl) = sb_res.highlight_secs {
            pb.highlight_secs = Some(hl);
        }
        let dearrow_applied = if let Some(clean_title) = dearrow_title {
            pb.title = Some(clean_title);
            true
        } else {
            false
        };
        if !vtt_cues.is_empty() {
            let lang_still_matches = pb.caption_lang == desired_lang || enr.cues.is_empty();
            if lang_still_matches {
                enr.video_id = Some(vid.clone());
                enr.cues = vtt_cues;
                enr.cues_lang = fetched_lang;
            }
        }
        if pb.chapters.is_empty() && !auto_chapters.is_empty() {
            pb.chapters = auto_chapters;
            enr.chapters_are_auto = true;
        }
        let chapter_source = if pb.chapters.is_empty() {
            "none"
        } else if enr.chapters_are_auto {
            "tfidf_auto"
        } else {
            "uploader"
        };
        tracing::info!(
            event = "yt_enrichment_complete",
            chapters_count = pb.chapters.len(),
            chapter_source = chapter_source,
            sponsor_segments_count = pb.sponsor_segments.len(),
            has_highlight = pb.highlight_secs.is_some(),
            has_dearrow_title = dearrow_applied,
            captions_cues_count = enr.cues.len(),
            "youtube background enrichment complete"
        );
    }

    pub fn unconfigured(
        viewer_backend: YouTubeViewerBackend,
        device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    ) -> Result<Self, String> {
        Self::with_backend(
            Arc::new(UnconfiguredYouTubeProvider),
            viewer_backend,
            device_flow_cfg,
        )
    }

    pub fn with_fixture() -> Self {
        Self::new(Arc::new(FixtureYouTubeProvider::default()), None)
            .expect("fixture YouTubeService init")
    }

    pub fn is_configured(&self) -> bool {
        self.provider.is_configured()
    }

    pub fn viewer_backend(&self) -> YouTubeViewerBackend {
        self.viewer_backend
    }

    pub fn last_results(&self) -> Vec<YouTubeVideo> {
        self.last_results.lock().unwrap().clone()
    }

    /// Distinct videos committed in this session, most recent first.
    pub fn latest_played(&self, limit: usize) -> Vec<YouTubeVideo> {
        self.latest_played
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn browse_snapshot(&self) -> (Vec<YouTubeVideo>, String) {
        let results = self.last_results.lock().unwrap();
        (results.clone(), self.browse_category())
    }

    pub fn needs_default_browse(&self) -> bool {
        let results = self.last_results.lock().unwrap();
        results.is_empty() || (results.len() < DEFAULT_YOUTUBE_BROWSE_LIMIT && self.browse_category() == "All")
    }

    pub fn browse_category(&self) -> String {
        self.browse_category.lock().unwrap().clone()
    }

    pub fn set_browse_category(&self, category: impl Into<String>) {
        let cat = sanitize_text(category.into().trim(), 48);
        if !cat.is_empty() {
            *self.browse_category.lock().unwrap() = cat;
        }
    }

    /// Update live playback telemetry (position, resolved duration/title, or EOS transition to Idle)
    /// without bumping `launch_revision`.
    pub fn update_playback_progress(
        &self,
        expected_video_id: Option<&str>,
        position_secs: Option<u64>,
        duration_secs: Option<u64>,
        status: Option<YouTubeStatus>,
        title: Option<&str>,
    ) {
        let mut pb = self.playback.lock().unwrap();
        if let Some(exp) = expected_video_id
            && pb.video_id.as_deref() != Some(exp)
        {
            return;
        }
        self.apply_playback_progress_locked(&mut pb, position_secs, duration_secs, status, title);
    }

    /// Atomically verify session ownership, update playback progress when owned, and invoke `f`
    /// with `(owned, &pb)` while still holding `self.playback`.
    #[allow(clippy::too_many_arguments)]
    pub fn update_playback_progress_and_run_if_revisions<R>(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        position_secs: Option<u64>,
        duration_secs: Option<u64>,
        status: Option<YouTubeStatus>,
        title: Option<&str>,
        f: impl FnOnce(bool, &YouTubePlaybackState) -> R,
    ) -> R {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            Some(expected_launch_revision),
            Some(expected_stop_revision),
        ) {
            return f(false, &pb);
        }
        self.apply_playback_progress_locked(&mut pb, position_secs, duration_secs, status, title);
        f(true, &pb)
    }

    /// Atomically verify active video session ownership, absence of an EOS countdown, and
    /// active transport state before updating `pb.status` and invoking `on_owned` under `self.playback`.
    pub fn update_transport_state_if_active(
        &self,
        expected_video_id: &str,
        expected_revisions: Option<(u64, u64)>,
        status: YouTubeStatus,
        on_owned: impl FnOnce(),
    ) -> bool {
        let mut pb = self.playback.lock().unwrap();
        let (exp_launch, exp_stop) = match expected_revisions {
            Some((l, s)) => (Some(l), Some(s)),
            None => (None, None),
        };
        if !self.eos_session_matches_locked(&pb, Some(expected_video_id), exp_launch, exp_stop)
            || pb.eos_countdown_secs.is_some()
            || !matches!(status, YouTubeStatus::Playing | YouTubeStatus::Paused)
            || pb.status != status
        {
            return false;
        }
        self.apply_playback_progress_locked(&mut pb, None, None, Some(status), None);
        on_owned();
        true
    }

    pub fn update_playback_progress_if_revisions(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        position_secs: Option<u64>,
        duration_secs: Option<u64>,
        status: Option<YouTubeStatus>,
        title: Option<&str>,
    ) -> bool {
        self.update_playback_progress_and_run_if_revisions(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            position_secs,
            duration_secs,
            status,
            title,
            |owned, _pb| owned,
        )
    }

    fn apply_playback_progress_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        position_secs: Option<u64>,
        duration_secs: Option<u64>,
        status: Option<YouTubeStatus>,
        title: Option<&str>,
    ) {
        if let Some(d) = duration_secs.filter(|d| *d > 0) {
            pb.duration_secs = d;
        }
        if let Some((target, until)) = pb.pending_seek
            && (Instant::now() >= until || position_secs.is_some_and(|pos| pos.abs_diff(target) <= 2))
        {
            pb.pending_seek = None;
        }
        if let Some(pos) = position_secs.filter(|_| pb.pending_seek.is_none()) {
            pb.position_secs = if pb.duration_secs > 0 {
                pos.min(pb.duration_secs)
            } else {
                pos
            };
        }
        if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
            pb.title = Some(sanitize_text(t, 160));
        }
        let forcing_history = matches!(
            status,
            Some(YouTubeStatus::Paused | YouTubeStatus::Idle | YouTubeStatus::Browsing)
        );
        if position_secs.is_some() || forcing_history {
            self.record_history_from_pb_locked(pb, forcing_history);
        }
        if let Some(st) = status {
            self.apply_eos_finished_status_locked(pb, st);
        }
    }

    fn apply_eos_finished_status_locked(&self, pb: &mut YouTubePlaybackState, st: YouTubeStatus) {
        if st == YouTubeStatus::Idle {
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                autoplay_next,
                ..YouTubePlaybackState::default()
            };
            self.clear_enrichment_for_video_locked(None);
        } else if st == YouTubeStatus::Browsing {
            pb.pending_seek = None;
            if pb.cast_playlist.take().is_some_and(|list| list.ordered()) {
                pb.up_next.clear();
            }
            pb.status = YouTubeStatus::Browsing;
            pb.viewer_url = None;
            pb.video_id = None;
            pb.title = None;
            pb.channel = None;
            pb.channel_id = None;
            pb.duration_secs = 0;
            pb.position_secs = 0;
            pb.thumb_url = None;
            pb.eos_countdown_secs = None;
            pb.audio_only = false;
            pb.captions_enabled = false;
            pb.caption_lang = None;
            pb.chapters.clear();
            pb.highlight_secs = None;
            pb.sponsor_segments.clear();
            self.clear_enrichment_for_video_locked(None);
        } else {
            pb.status = st;
        }
    }

    fn finish_eos_without_autoplay_locked(&self, pb: &mut YouTubePlaybackState) {
        let target = if self.last_results.lock().unwrap().is_empty() {
            YouTubeStatus::Idle
        } else {
            YouTubeStatus::Browsing
        };
        self.apply_eos_finished_status_locked(pb, target);
    }

    /// Open YouTube browsing state for the configured backend.
    pub fn open(&self, query: Option<&str>) -> YouTubePlaybackState {
        let mut pb = self.playback.lock().unwrap();
        self.open_locked(&mut pb, query)
    }

    pub fn open_if_stop_unmodified(
        &self,
        query: Option<&str>,
        expected_stop_rev: u64,
    ) -> Option<YouTubePlaybackState> {
        self.open_if_stop_unmodified_and_run(query, expected_stop_rev, || ())
            .map(|(state, _)| state)
    }

    #[cfg(test)]
    pub fn set_before_commit_lock_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_commit_lock_hook.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub fn set_in_commit_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.in_commit_hook.lock().unwrap() = Some(Box::new(hook));
    }

    pub async fn open_with_search_if_stop_unmodified_and_run<R>(
        &self,
        query: Option<&str>,
        expected_stop_rev: u64,
        on_commit: impl FnOnce() -> R,
    ) -> Option<(YouTubePlaybackState, Option<bool>, usize, R)> {
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return None;
        }
        let (search_ok, searched_results) =
            if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                match self.provider.search(q, DEFAULT_YOUTUBE_BROWSE_LIMIT).await {
                    Ok(results) => (Some(true), Some(self.filter_videos_for_policy(results))),
                    Err(error) => {
                        tracing::warn!(%error, "YouTube browse search failed");
                        (Some(false), None)
                    }
                }
            } else {
                (None, None)
            };
        #[cfg(test)]
        if let Some(hook) = self.before_commit_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return None;
        }
        let results_count = if let Some(results) = searched_results {
            let count = results.len();
            *self.last_results.lock().unwrap() = results;
            count
        } else if search_ok == Some(false) {
            0
        } else {
            self.last_results.lock().unwrap().len()
        };
        let state = self.open_locked(&mut pb, query);
        let side = on_commit();
        Some((state, search_ok, results_count, side))
    }

    pub fn open_if_stop_unmodified_and_run<R>(
        &self,
        query: Option<&str>,
        expected_stop_rev: u64,
        on_commit: impl FnOnce() -> R,
    ) -> Option<(YouTubePlaybackState, R)> {
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return None;
        }
        let state = self.open_locked(&mut pb, query);
        let side = on_commit();
        Some((state, side))
    }

    fn open_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        query: Option<&str>,
    ) -> YouTubePlaybackState {
        let viewer_url = match query.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => format!("{YOUTUBE_TV_URL}#/search?q={}", pct_encode(q)),
            None => YOUTUBE_TV_URL.to_string(),
        };
        pb.viewer_backend = self.viewer_backend;
        pb.viewer_url = Some(viewer_url);
        if pb.status == YouTubeStatus::Idle {
            pb.status = YouTubeStatus::Browsing;
        }
        self.launch_revision.fetch_add(1, Ordering::AcqRel);
        pb.clone()
    }

    pub fn launch_revision(&self) -> u64 {
        self.launch_revision.load(Ordering::Acquire)
    }

    pub fn stop_revision(&self) -> u64 {
        self.stop_revision.load(Ordering::Acquire)
    }

    pub fn external_stop_revision(&self) -> u64 {
        self.external_stop_revision.load(Ordering::Acquire)
    }

    pub fn stop_revisions(&self) -> (u64, u64) {
        let _pb = self.playback.lock().unwrap();
        (
            self.stop_revision.load(Ordering::Acquire),
            self.external_stop_revision.load(Ordering::Acquire),
        )
    }

    fn bump_stop_revision_locked(&self) -> u64 {
        let new_stop_rev = self.stop_revision.fetch_add(1, Ordering::AcqRel) + 1;
        if !is_in_touch_fifo_stop() {
            self.external_stop_revision.fetch_add(1, Ordering::AcqRel);
        }
        new_stop_rev
    }

    pub fn control_revision(&self) -> u64 {
        self.control_revision.load(Ordering::Acquire)
    }

    pub fn seek_revision(&self) -> u64 {
        self.seek_revision.load(Ordering::Acquire)
    }

    pub fn playback_control_snapshot(&self) -> (YouTubePlaybackState, u64, u64) {
        let pb = self.playback.lock().unwrap();
        (pb.clone(), self.control_revision(), self.seek_revision())
    }

    pub fn playback_control_with_revisions(&self) -> (YouTubePlaybackState, u64, u64, u64, u64) {
        let pb = self.playback.lock().unwrap();
        let mut snapshot = pb.clone();
        snapshot.up_next = self.next_candidates_locked(&pb);
        (
            snapshot,
            self.control_revision(),
            self.seek_revision(),
            self.launch_revision.load(Ordering::Acquire),
            self.stop_revision.load(Ordering::Acquire),
        )
    }

    pub fn playback_with_revisions(&self) -> (YouTubePlaybackState, u64, u64) {
        let pb = self.playback.lock().unwrap();
        (
            pb.clone(),
            self.launch_revision.load(Ordering::Acquire),
            self.stop_revision.load(Ordering::Acquire),
        )
    }

    pub fn playback_state(&self) -> YouTubePlaybackState {
        self.playback.lock().unwrap().clone()
    }

    pub fn link_state(&self) -> YouTubeLinkState {
        let mut link = self.device_link.lock().unwrap();
        link.expire(now_unix());
        link.state.clone()
    }

    /// Start OAuth when configured. Otherwise the viewer can use YouTube TV's native pairing.
    pub async fn start_pairing(&self) -> Result<YouTubeLinkState, String> {
        if self.device_flow_cfg.is_some() {
            self.start_device_link().await
        } else {
            Ok(self.link_state())
        }
    }

    /// Discard a pending sign-in and ignore any in-flight OAuth response for it.
    pub fn cancel_pairing(&self) -> YouTubeLinkState {
        let mut link = self.device_link.lock().unwrap();
        link.cancel();
        link.state.clone()
    }

    pub fn unlink(&self) -> YouTubeLinkState {
        let mut link = self.device_link.lock().unwrap();
        link.cancel();
        link.state = YouTubeLinkState::Unlinked;
        link.state.clone()
    }

    /// Initiate Google OAuth Device Flow / TV-code sign-in (`POST device_code_url`).
    pub async fn start_device_link(&self) -> Result<YouTubeLinkState, String> {
        let Some(cfg) = self.device_flow_cfg.as_ref() else {
            return Err("YouTube device-flow OAuth client is not configured".into());
        };
        cfg.validate()?;
        let generation = {
            let mut link = self.device_link.lock().unwrap();
            link.cancel();
            link.generation
        };
        let result = self.request_device_link(cfg).await;
        let mut link = self.device_link.lock().unwrap();
        if link.generation != generation {
            return Ok(link.state.clone());
        }
        let (device_code, state) = result?;
        link.device_code = Some(device_code);
        link.state = state;
        Ok(link.state.clone())
    }

    async fn request_device_link(
        &self,
        cfg: &YouTubeDeviceFlowConfig,
    ) -> Result<(String, YouTubeLinkState), String> {
        let body = form_encode(&[
            ("client_id", cfg.client_id.as_str()),
            ("scope", cfg.scope.as_str()),
        ]);
        let resp = self
            .http
            .post(&cfg.device_code_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| format!("device_code HTTP error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("device_code HTTP {}", resp.status()));
        }
        let v = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "device_code").await?;
        let device_code = v
            .get("device_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "device_code response missing device_code".to_string())?
            .to_string();
        let user_code = v
            .get("user_code")
            .and_then(Value::as_str)
            .filter(|code| {
                !code.trim().is_empty() && code.len() <= 32 && !code.chars().any(char::is_control)
            })
            .ok_or_else(|| "device_code response missing a valid user_code".to_string())?;
        let verification_url = device_verification_url(&v, user_code);
        let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(1800);
        let expires_at_unix = now_unix().saturating_add(expires_in);

        let state = YouTubeLinkState::PendingCode {
            user_code: user_code.into(),
            verification_url,
            expires_at_unix,
        };
        Ok((device_code, state))
    }

    /// Poll Google OAuth Device Flow token endpoint once (`POST token_url`).
    pub async fn poll_device_link(&self) -> Result<YouTubeLinkState, String> {
        let Some(cfg) = self.device_flow_cfg.as_ref() else {
            return Err("YouTube device-flow OAuth client is not configured".into());
        };
        let (device_code, generation) = {
            let mut link = self.device_link.lock().unwrap();
            link.expire(now_unix());
            let Some(device_code) = link.device_code.clone() else {
                return Ok(link.state.clone());
            };
            (device_code, link.generation)
        };

        let result = self.request_device_token(cfg, &device_code).await;
        let mut link = self.device_link.lock().unwrap();
        link.expire(now_unix());
        if link.generation != generation {
            return Ok(link.state.clone());
        }
        let (status, v) = result?;
        if let Some(err_code) = v.get("error").and_then(Value::as_str) {
            match err_code {
                "authorization_pending" | "slow_down" => return Ok(link.state.clone()),
                "expired_token" | "access_denied" => {
                    link.cancel();
                    return Err(format!("YouTube device link failed: {err_code}"));
                }
                other => return Err(format!("YouTube device token error: {other}")),
            }
        }
        if !status.is_success() {
            return Err(format!("device token poll HTTP {status}"));
        }
        // Verify token issuance without storing the token in link state.
        if !v
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return Err("device token response missing access_token".into());
        }
        let account_label = sanitize_text(
            v.get("account_label")
                .or_else(|| v.get("email"))
                .and_then(Value::as_str)
                .unwrap_or("YouTube Account"),
            64,
        );
        link.cancel();
        link.state = YouTubeLinkState::Linked { account_label };
        Ok(link.state.clone())
    }

    async fn request_device_token(
        &self,
        cfg: &YouTubeDeviceFlowConfig,
        device_code: &str,
    ) -> Result<(reqwest::StatusCode, Value), String> {
        let mut pairs = vec![
            ("client_id", cfg.client_id.as_str()),
            ("device_code", device_code),
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code",
            ),
        ];
        if let Some(ref secret) = cfg.client_secret {
            pairs.push(("client_secret", secret.as_str()));
        }
        let body = form_encode(&pairs);
        let resp = self
            .http
            .post(&cfg.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| format!("device token poll HTTP error: {e}"))?;

        let status = resp.status();
        let v = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "device token").await?;

        Ok((status, v))
    }

    /// Update whether the local YouTube viewer/player helper is ready.
    pub fn set_viewer_ready(&self, ready: bool) {
        self.viewer_ready.store(ready, Ordering::Release);
    }

    /// True when the local YouTube viewer/player helper is ready (defaults `true`).
    pub fn viewer_ready(&self) -> bool {
        self.viewer_ready.load(Ordering::Acquire)
    }

    fn apply_search_results_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        results: &[YouTubeVideo],
        category: Option<&str>,
    ) {
        *self.last_results.lock().unwrap() = results.to_vec();
        if let Some(category) = category {
            self.set_browse_category(category);
        }
        if pb.status == YouTubeStatus::Idle {
            pb.status = YouTubeStatus::Browsing;
        }
    }

    /// Search videos and cache results for subsequent playback by `video_id`.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        self.search_category(query, limit, None).await
    }

    pub async fn search_category(
        &self, query: &str, limit: usize, category: Option<&str>,
    ) -> Result<Vec<YouTubeVideo>, String> {
        let clamped = limit.clamp(1, 20);
        let raw_results = if category == Some("Latest played") {
            self.latest_played(clamped)
        } else {
            self.provider.search(query, clamped).await?
        };
        let results = self.filter_videos_for_policy(raw_results);
        let mut pb = self.playback.lock().unwrap();
        self.apply_search_results_locked(&mut pb, &results, category);
        Ok(results)
    }

    /// Search videos and commit results + browsing transition ONLY if `stop_revision` remains
    /// `expected_stop_rev` under `self.playback`.
    pub async fn search_category_if_stop_unmodified(
        &self,
        query: &str,
        limit: usize,
        category: Option<&str>,
        expected_stop_rev: u64,
    ) -> Result<Option<Vec<YouTubeVideo>>, String> {
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        let clamped = limit.clamp(1, 20);
        let raw_results = if category == Some("Latest played") {
            self.latest_played(clamped)
        } else {
            self.provider.search(query, clamped).await?
        };
        let results = self.filter_videos_for_policy(raw_results);
        #[cfg(test)]
        if let Some(hook) = self.before_commit_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        self.apply_search_results_locked(&mut pb, &results, category);
        Ok(Some(results))
    }

    async fn resolve_play_video(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        audio_only: bool,
    ) -> Result<(YouTubeVideo, Option<Vec<YouTubeVideo>>), String> {
        if self.viewer_backend == YouTubeViewerBackend::NativeGStreamer && !self.viewer_ready() {
            return Err(
                "YouTube native video player is offline; cannot start playback right now.".into(),
            );
        }
        if let Some(policy) = self.policy_store()
            && let Some(reason) = policy.blocked_reason(audio_only, false)
        {
            return Err(format!("YouTube playback blocked by Kids Mode ({reason})"));
        }
        let (video, results_opt) = if let Some(vid) = video_id.map(str::trim).filter(|s| !s.is_empty())
        {
            if !is_valid_youtube_video_id(vid) {
                return Err(format!("invalid YouTube video_id '{vid}'"));
            }
            let cached = self
                .last_results
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.video_id == vid)
                .cloned();
            if let Some(v) = cached {
                (v, None)
            } else if let Some(v) = self.provider.get_video(vid).await? {
                (v, None)
            } else {
                return Err(format!("YouTube video '{vid}' not found"));
            }
        } else if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let raw_results = self.provider.search(q, DEFAULT_YOUTUBE_BROWSE_LIMIT).await?;
            let results = self.filter_videos_for_policy(raw_results);
            let first = results.first().cloned().ok_or_else(|| {
                if self.is_kids_mode_active() {
                    "YouTube search returned no allowlisted videos in Kids Mode".to_string()
                } else {
                    format!("no YouTube results for '{q}'")
                }
            })?;
            (first, Some(results))
        } else {
            return Err("youtube.play requires video_id or query".into());
        };
        self.check_video_policy(video.channel_id.as_deref(), audio_only, false)?;
        Ok((video, results_opt))
    }

    /// Play a video by `video_id` or by searching `query` and picking the top result.
    pub async fn play(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
    ) -> Result<YouTubePlaybackState, String> {
        let (video, search_results) = self.resolve_play_video(video_id, query, false).await?;
        let mut pb = self.playback.lock().unwrap();
        if let Some(results) = search_results {
            *self.last_results.lock().unwrap() = results;
        }
        self.commit_video_playback_locked(&mut pb, video, 0, true)
    }

    /// Resolve a video and commit playback ONLY if `stop_revision` remains `expected_stop_rev`
    /// under `self.playback`, preventing a queued/in-flight touch `play` from committing after stop.
    pub async fn play_if_stop_unmodified(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        expected_stop_rev: u64,
    ) -> Result<Option<YouTubePlaybackState>, String> {
        Ok(self
            .play_if_stop_unmodified_and_run(video_id, query, expected_stop_rev, || ())
            .await?
            .map(|(state, _)| state))
    }

    /// Resolve a video and commit playback plus `on_commit` atomically under `self.playback` ONLY if
    /// `stop_revision` remains `expected_stop_rev`.
    pub async fn play_if_stop_unmodified_and_run<R>(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        expected_stop_rev: u64,
        on_commit: impl FnOnce() -> R,
    ) -> Result<Option<(YouTubePlaybackState, R)>, String> {
        self.play_if_stop_unmodified_with_audio_only_and_run(
            video_id,
            query,
            expected_stop_rev,
            false,
            on_commit,
        )
        .await
    }

    /// Resolve a video and commit playback (optionally in `audio_only` mode) plus `on_commit`
    /// atomically under `self.playback` ONLY if `stop_revision` remains `expected_stop_rev`.
    pub async fn play_if_stop_unmodified_with_audio_only_and_run<R>(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        expected_stop_rev: u64,
        audio_only: bool,
        on_commit: impl FnOnce() -> R,
    ) -> Result<Option<(YouTubePlaybackState, R)>, String> {
        self.play_if_current_and_run_with_audio_only(
            video_id,
            query,
            expected_stop_rev,
            audio_only,
            |commit| Some(commit()),
            on_commit,
        )
        .await
    }

    /// Resolve a video and commit playback plus `on_commit` atomically under `self.playback` ONLY if
    /// `stop_revision` remains `expected_stop_rev` and `with_guard` invokes its commit closure.
    pub async fn play_if_current_and_run<R>(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        expected_stop_rev: u64,
        with_guard: impl FnOnce(
            &mut dyn FnMut() -> (YouTubePlaybackState, R),
        ) -> Option<(YouTubePlaybackState, R)>,
        on_commit: impl FnOnce() -> R,
    ) -> Result<Option<(YouTubePlaybackState, R)>, String> {
        self.play_if_current_and_run_with_audio_only(
            video_id,
            query,
            expected_stop_rev,
            false,
            with_guard,
            on_commit,
        )
        .await
    }

    async fn play_if_current_and_run_with_audio_only<R>(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
        expected_stop_rev: u64,
        audio_only: bool,
        with_guard: impl FnOnce(
            &mut dyn FnMut() -> (YouTubePlaybackState, R),
        ) -> Option<(YouTubePlaybackState, R)>,
        on_commit: impl FnOnce() -> R,
    ) -> Result<Option<(YouTubePlaybackState, R)>, String> {
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        let (video, search_results) = self
            .resolve_play_video(video_id, query, audio_only)
            .await?;
        #[cfg(test)]
        if let Some(hook) = self.before_commit_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        self.check_video_policy(video.channel_id.as_deref(), audio_only, false)?;
        let mut commit_slot = Some((video, search_results, on_commit));
        let mut commit_now = || -> (YouTubePlaybackState, R) {
            let (video, search_results, on_commit) = commit_slot
                .take()
                .expect("play_if_current_and_run commit closure invoked once");
            if let Some(results) = search_results {
                *self.last_results.lock().unwrap() = results;
            }
            let state =
                self.commit_video_playback_validated_locked(&mut pb, video, 0, audio_only, true);
            #[cfg(test)]
            if let Some(hook) = self.in_commit_hook.lock().unwrap().take() {
                hook();
            }
            let side = on_commit();
            (state, side)
        };
        Ok(with_guard(&mut commit_now))
    }

    /// Resume a persisted local [`YouTubeHistoryEntry`] from its saved `position_secs` and
    /// `audio_only` mode, enforcing Kids Policy fail-closed under `self.playback`.
    pub fn play_history_entry_if_stop_unmodified_and_run<R>(
        &self,
        entry: &crate::youtube_policy::YouTubeHistoryEntry,
        expected_stop_rev: u64,
        on_commit: impl FnOnce() -> R,
    ) -> Result<Option<(YouTubePlaybackState, R)>, String> {
        let vid = entry.video_id.trim();
        if !is_valid_youtube_video_id(vid) {
            return Err(format!("invalid YouTube video_id '{vid}'"));
        }
        if self.viewer_backend == YouTubeViewerBackend::NativeGStreamer && !self.viewer_ready() {
            return Err(
                "YouTube native video player is offline; cannot start playback right now.".into(),
            );
        }
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        self.check_video_policy(entry.channel_id.as_deref(), entry.audio_only, false)?;
        let video = YouTubeVideo {
            category: String::new(),
            video_id: vid.to_string(),
            title: entry.title.clone(),
            channel: entry.channel.clone(),
            channel_id: entry.channel_id.clone(),
            duration_secs: entry.duration_secs,
            thumb_url: format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg"),
        };
        let state = self.commit_video_playback_validated_locked(
            &mut pb,
            video,
            entry.position_secs,
            entry.audio_only,
            true,
        );
        let side = on_commit();
        Ok(Some((state, side)))
    }

    /// Start playback immediately from a direct mobile Cast (`DIAL` / `Lounge`) `video_id`
    /// without failing if catalog search/oEmbed metadata is unavailable offline.
    pub async fn play_cast_video(
        &self,
        video_id: &str,
        position_secs: u64,
    ) -> Result<YouTubePlaybackState, String> {
        let (pb, _, _) = self
            .play_cast_video_with_revisions(video_id, position_secs)
            .await?;
        Ok(pb)
    }

    async fn resolve_cast_video_metadata(&self, vid: &str) -> Result<YouTubeVideo, String> {
        if !is_valid_youtube_video_id(vid) {
            return Err(format!("invalid YouTube video_id '{vid}'"));
        }
        if self.viewer_backend == YouTubeViewerBackend::NativeGStreamer && !self.viewer_ready() {
            return Err(
                "YouTube native video player is offline; cannot start playback right now.".into(),
            );
        }
        if let Some(policy) = self.policy_store()
            && let Some(reason) = policy.blocked_reason(false, false)
        {
            return Err(format!("YouTube Cast blocked by Kids Mode ({reason})"));
        }
        let cached = self
            .last_results
            .lock()
            .unwrap()
            .iter()
            .find(|v| v.video_id == vid)
            .cloned();
        let video = if let Some(v) = cached {
            v
        } else if let Ok(Some(v)) = self.provider.get_video(vid).await {
            v
        } else if self.is_kids_mode_active() {
            // Fail closed in Kids Mode: never synthesize an unverified "YouTube Cast" entry.
            return Err(
                "YouTube Cast blocked in Kids Mode: unable to verify channel allowlist".into(),
            );
        } else {
            YouTubeVideo::cast_placeholder(vid)
        };
        self.check_video_policy(video.channel_id.as_deref(), false, false)?;
        Ok(video)
    }

    pub async fn play_cast_video_with_revisions(
        &self,
        video_id: &str,
        position_secs: u64,
    ) -> Result<(YouTubePlaybackState, u64, u64), String> {
        let vid = video_id.trim();
        let video = self.resolve_cast_video_metadata(vid).await?;
        let mut pb = self.playback.lock().unwrap();
        self.commit_cast_locked(&mut pb, video, position_secs, None)
    }

    fn commit_cast_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        video: YouTubeVideo,
        position_secs: u64,
        playlist: Option<YouTubeCastPlaylist>,
    ) -> Result<(YouTubePlaybackState, u64, u64), String> {
        self.check_video_policy(video.channel_id.as_deref(), false, false)?;
        // A new sender launch is not a skip, even if it names the old queue's next item.
        if pb.cast_playlist.take().is_some_and(|list| list.ordered()) {
            pb.up_next.clear();
        }
        self.commit_video_playback_validated_locked(pb, video, position_secs, false, true);
        if let Some(list) = playlist.as_ref().filter(|list| list.ordered()) {
            pb.up_next = self.cast_tail_locked(pb, list);
        }
        pb.cast_playlist = playlist;
        Ok((pb.clone(), self.launch_revision(), self.stop_revision()))
    }

    /// Resolve metadata for `video_id` and commit playback ONLY if revisions remain
    /// `(expected_launch_revision, expected_stop_revision)` and `run_if_current` invokes the
    /// commit callback while holding any external state guard (e.g. `DialServer::state`),
    /// preventing a superseded DIAL/Lounge cast from committing after an intervening `stop()`,
    /// `DELETE`, or replacement.
    pub async fn play_cast_video_if_unmodified_with_revisions(
        &self,
        video_id: &str,
        position_secs: u64,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        run_if_current: impl FnOnce(&mut dyn FnMut()),
    ) -> Result<Option<(YouTubePlaybackState, u64, u64)>, String> {
        self.play_cast_playlist_if_unmodified_with_revisions(
            video_id, position_secs, None, expected_launch_revision, expected_stop_revision,
            run_if_current,
        ).await
    }

    /// Commit the sender's queue under the same playback/revision lock as the selected item.
    pub async fn play_cast_playlist_if_unmodified_with_revisions(
        &self,
        video_id: &str,
        position_secs: u64,
        playlist: Option<YouTubeCastPlaylist>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        run_if_current: impl FnOnce(&mut dyn FnMut()),
    ) -> Result<Option<(YouTubePlaybackState, u64, u64)>, String> {
        let vid = video_id.trim();
        let video = self.resolve_cast_video_metadata(vid).await?;
        let mut pb = self.playback.lock().unwrap();
        if self.launch_revision.load(Ordering::Acquire) != expected_launch_revision
            || self.stop_revision.load(Ordering::Acquire) != expected_stop_revision
        {
            return Ok(None);
        }
        self.check_video_policy(video.channel_id.as_deref(), false, false)?;
        let mut committed = None;
        let mut video_slot = Some((video, playlist));
        let mut commit = || {
            let Some((video, playlist)) = video_slot.take() else {
                return;
            };
            committed = Some(self.commit_cast_locked(&mut pb, video, position_secs, playlist));
        };
        run_if_current(&mut commit);
        committed.transpose()
    }

    fn commit_video_playback_internal(
        &self,
        video: YouTubeVideo,
        position_secs: u64,
        push_outgoing_to_history: bool,
    ) -> Result<YouTubePlaybackState, String> {
        self.commit_video_playback_with_revisions(video, position_secs, push_outgoing_to_history)
            .map(|(pb, _, _)| pb)
    }

    fn commit_video_playback_with_revisions(
        &self,
        video: YouTubeVideo,
        position_secs: u64,
        push_outgoing_to_history: bool,
    ) -> Result<(YouTubePlaybackState, u64, u64), String> {
        let mut pb = self.playback.lock().unwrap();
        let playback = self.commit_video_playback_locked(
            &mut pb,
            video,
            position_secs,
            push_outgoing_to_history,
        )?;
        let launch_rev = self.launch_revision.load(Ordering::Acquire);
        let stop_rev = self.stop_revision.load(Ordering::Acquire);
        Ok((playback, launch_rev, stop_rev))
    }

    fn commit_video_playback_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        video: YouTubeVideo,
        position_secs: u64,
        push_outgoing_to_history: bool,
    ) -> Result<YouTubePlaybackState, String> {
        self.check_video_policy(video.channel_id.as_deref(), false, false)?;
        Ok(self.commit_video_playback_validated_locked(
            pb,
            video,
            position_secs,
            false,
            push_outgoing_to_history,
        ))
    }

    fn commit_video_playback_validated_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        video: YouTubeVideo,
        position_secs: u64,
        audio_only: bool,
        push_outgoing_to_history: bool,
    ) -> YouTubePlaybackState {
        let video_id = video.video_id.trim().to_string();
        let thumb_url = sanitize_youtube_thumb_url(&video.thumb_url)
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));

        let viewer_url = match self.viewer_backend {
            YouTubeViewerBackend::NativeGStreamer | YouTubeViewerBackend::CatTube => {
                format!("{YOUTUBE_TV_URL}?v={video_id}")
            }
            YouTubeViewerBackend::MpvYtDlp => {
                format!("https://www.youtube.com/watch?v={video_id}")
            }
        };
        let clamped_pos = if video.duration_secs > 0 {
            position_secs.min(video.duration_secs)
        } else {
            position_secs
        };

        if push_outgoing_to_history
            && let Some(prev) = playback_state_to_video(pb)
            && prev.video_id != video_id
        {
            let mut hist = self.history.lock().unwrap();
            hist.push(prev);
            if hist.len() > MAX_YOUTUBE_HISTORY {
                let overflow = hist.len() - MAX_YOUTUBE_HISTORY;
                hist.drain(0..overflow);
            }
        }
        {
            let mut recent = self.recent_ids.lock().unwrap();
            recent.retain(|id| id != &video_id);
            recent.push(video_id.clone());
            if recent.len() > MAX_YOUTUBE_HISTORY {
                let overflow = recent.len() - MAX_YOUTUBE_HISTORY;
                recent.drain(0..overflow);
            }
        }

        let autoplay_next = pb.autoplay_next;
        let captions_enabled = pb.captions_enabled;
        let caption_lang = pb.caption_lang.clone();
        let cast_playlist = pb.cast_playlist.as_ref()
            .and_then(|list| list.select(&video_id, push_outgoing_to_history));
        let up_next = if let Some(list) = &cast_playlist {
            self.cast_tail_locked(pb, list)
        } else {
            let was_playlist = pb.cast_playlist.as_ref().is_some_and(YouTubeCastPlaylist::ordered);
            let existing = if was_playlist { &[][..] } else { pb.up_next.as_slice() };
            self.filter_up_next_candidates(existing, &video_id, true)
        };
        let recent_video = YouTubeVideo {
            video_id: video_id.clone(),
            thumb_url: thumb_url.clone(),
            ..video.clone()
        };

        self.clear_enrichment_for_video_locked(Some(&video_id));
        *pb = YouTubePlaybackState {
            status: YouTubeStatus::Playing,
            viewer_backend: self.viewer_backend,
            viewer_url: Some(viewer_url),
            video_id: Some(video_id),
            title: Some(video.title),
            channel: Some(video.channel),
            channel_id: video.channel_id,
            duration_secs: video.duration_secs,
            position_secs: clamped_pos,
            thumb_url: Some(thumb_url),
            autoplay_next,
            up_next,
            cast_playlist,
            eos_countdown_secs: None,
            audio_only,
            captions_enabled,
            caption_lang,
            chapters: Vec::new(),
            highlight_secs: None,
            sponsor_segments: Vec::new(),
            pending_seek: None,
        };
        {
            let mut latest = self.latest_played.lock().unwrap();
            latest.retain(|entry| entry.video_id != recent_video.video_id);
            if latest.len() == MAX_YOUTUBE_HISTORY {
                latest.remove(0);
            }
            latest.push(recent_video);
        }
        self.record_history_from_pb_locked(pb, true);
        self.launch_revision.fetch_add(1, Ordering::AcqRel);
        if clamped_pos > 0 {
            self.seek_revision.fetch_add(1, Ordering::AcqRel);
        }
        pb.clone()
    }

    fn cast_tail_locked(
        &self,
        pb: &YouTubePlaybackState,
        list: &YouTubeCastPlaylist,
    ) -> Vec<YouTubeVideo> {
        let results = self.last_results.lock().unwrap();
        let played = self.latest_played.lock().unwrap();
        list.entries.iter()
            .filter(|(idx, _)| *idx > list.index)
            .map(|(_, id)| {
                pb.up_next.iter().chain(results.iter()).chain(played.iter())
                    .find(|v| &v.video_id == id)
                    .cloned()
                    .unwrap_or_else(|| YouTubeVideo::cast_placeholder(id))
            })
            .filter(|v| self.is_video_allowed_by_policy(v))
            .take(MAX_UP_NEXT)
            .collect()
    }

    fn filter_up_next_candidates(
        &self,
        existing: &[YouTubeVideo],
        current_video_id: &str,
        allow_browse: bool,
    ) -> Vec<YouTubeVideo> {
        let recent = self.recent_ids.lock().unwrap();
        let policy = self.policy_store();
        let calm = policy.as_ref().is_some_and(|p| p.is_calm_browse());
        let kids = policy.filter(|p| p.is_kids_mode_active());
        let mut seen = HashSet::new();
        let mut eligible = |v: &&YouTubeVideo| {
            v.video_id != current_video_id
                && !recent.contains(&v.video_id)
                && !(calm && v.is_short())
                && kids.as_ref().is_none_or(|p| p.is_channel_allowed(v.channel_id.as_deref()))
                && seen.insert(v.video_id.clone())
        };
        let mut out: Vec<_> = existing.iter().filter(&mut eligible).cloned().collect();
        if allow_browse && out.is_empty() {
            out.extend(self.last_results.lock().unwrap().iter().filter(eligible).cloned());
        }
        out
    }

    pub fn set_eos_countdown(&self, secs: Option<u8>) {
        self.playback.lock().unwrap().eos_countdown_secs = secs;
    }

    fn eos_session_matches_locked(
        &self,
        pb: &YouTubePlaybackState,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
    ) -> bool {
        if let Some(rev) = expected_launch_revision
            && self.launch_revision.load(Ordering::Acquire) != rev
        {
            return false;
        }
        if let Some(rev) = expected_stop_revision
            && self.stop_revision.load(Ordering::Acquire) != rev
        {
            return false;
        }
        if let Some(expected) = expected_video_id
            && pb.video_id.as_deref() != Some(expected)
        {
            return false;
        }
        true
    }

    // Recency is a recommendation filter, not a ban on explicitly requeuing a video.
    // Recheck changing household rules on every projection, prewarm and advance.
    fn eligible_queue_locked(&self, pb: &YouTubePlaybackState) -> Vec<YouTubeVideo> {
        let policy = self.policy_store();
        let calm = policy.as_ref().is_some_and(|p| p.is_calm_browse());
        let kids = policy.filter(|p| p.is_kids_mode_active());
        pb.up_next.iter()
            .filter(|v| !(calm && v.is_short())
                && kids.as_ref().is_none_or(|p| p.is_channel_allowed(v.channel_id.as_deref())))
            .cloned()
            .collect()
    }

    fn next_candidates_locked(&self, pb: &YouTubePlaybackState) -> Vec<YouTubeVideo> {
        let Some(current) = pb.video_id.as_deref() else { return Vec::new() };
        if self
            .policy_store()
            .is_some_and(|p| p.blocked_reason(pb.audio_only, false).is_some())
        {
            return Vec::new();
        }
        let queued = self.eligible_queue_locked(pb);
        if !queued.is_empty() || pb.cast_playlist.as_ref().is_some_and(YouTubeCastPlaylist::ordered) {
            return queued;
        }
        self.filter_up_next_candidates(&[], current, true)
    }

    fn peek_next_video_locked(&self, pb: &YouTubePlaybackState) -> Option<YouTubeVideo> {
        self.next_candidates_locked(pb).into_iter().next()
    }

    /// Atomically verify session ownership and initialize EOS countdown or finish cleanly under
    /// `self.playback` lock so concurrent replay/stop cannot lose an update or clobber replacement.
    pub fn start_eos_countdown_if_active_with_on_finish(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
        secs: u8,
        on_finish: impl FnOnce(),
    ) -> EosCountdownTick {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
        ) {
            return EosCountdownTick::Superseded;
        }
        let available = self.peek_next_video_locked(&pb).is_some();
        log::info!(event = "yt_autoplay_countdown", enabled = pb.autoplay_next, available = available;
            "evaluated native YouTube autoplay");
        if pb.autoplay_next && available {
            pb.eos_countdown_secs = Some(secs);
            EosCountdownTick::Updated
        } else {
            self.finish_eos_without_autoplay_locked(&mut pb);
            on_finish();
            EosCountdownTick::FinishWithoutAutoplay
        }
    }

    pub fn start_eos_countdown_if_active(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
        secs: u8,
    ) -> EosCountdownTick {
        self.start_eos_countdown_if_active_with_on_finish(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            secs,
            || (),
        )
    }

    /// Atomically verify session ownership and active countdown before updating `eos_countdown_secs`,
    /// or transition out of playback under `self.playback` lock so `cancel_autoplay` cannot be overwritten.
    pub fn tick_eos_countdown_if_active_with_on_finish(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
        secs: u8,
        on_finish: impl FnOnce(),
    ) -> EosCountdownTick {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
        ) {
            return EosCountdownTick::Superseded;
        }
        if !pb.autoplay_next || pb.eos_countdown_secs.is_none() {
            self.finish_eos_without_autoplay_locked(&mut pb);
            on_finish();
            EosCountdownTick::FinishWithoutAutoplay
        } else {
            pb.eos_countdown_secs = Some(secs);
            EosCountdownTick::Updated
        }
    }

    pub fn tick_eos_countdown_if_active(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
        secs: u8,
    ) -> EosCountdownTick {
        self.tick_eos_countdown_if_active_with_on_finish(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            secs,
            || (),
        )
    }

    /// Atomically verify expected playback ownership, active autoplay countdown, and advance to the
    /// next video under `self.playback` lock so concurrent cancellation, same-video replay, or
    /// service replacement cannot race with `control("next")`.
    pub fn advance_eos_autoplay_if_active_with_on_finish(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
        on_finish: impl FnOnce(),
    ) -> EosAutoplayAdvance {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
        ) {
            return EosAutoplayAdvance::Superseded;
        }
        if !pb.autoplay_next || pb.eos_countdown_secs.is_none() {
            self.finish_eos_without_autoplay_locked(&mut pb);
            on_finish();
            return EosAutoplayAdvance::FinishWithoutAutoplay;
        }
        pb.eos_countdown_secs = None;
        let Ok(playback) = self.advance_next_locked(&mut pb, true) else {
            self.finish_eos_without_autoplay_locked(&mut pb);
            on_finish();
            return EosAutoplayAdvance::FinishWithoutAutoplay;
        };
        let launch_revision = self.launch_revision.load(Ordering::Acquire);
        let stop_revision = self.stop_revision.load(Ordering::Acquire);
        EosAutoplayAdvance::Advanced {
            playback,
            launch_revision,
            stop_revision,
        }
    }

    pub fn advance_eos_autoplay_if_active(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: Option<u64>,
        expected_stop_revision: Option<u64>,
    ) -> EosAutoplayAdvance {
        self.advance_eos_autoplay_if_active_with_on_finish(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            || (),
        )
    }

    /// Execute `f` while holding `self.playback`, passing current state and `(launch, stop)` revisions.
    pub fn with_playback_locked<R>(&self, f: impl FnOnce(&YouTubePlaybackState, u64, u64) -> R) -> R {
        self.with_playback_all_revisions_locked(|pb, l, s, _, _| f(pb, l, s))
    }

    /// Execute `f` while holding `self.playback`, passing current state and
    /// `(launch_rev, stop_rev, control_rev, seek_rev)`.
    pub fn with_playback_all_revisions_locked<R>(
        &self,
        f: impl FnOnce(&YouTubePlaybackState, u64, u64, u64, u64) -> R,
    ) -> R {
        let pb = self.playback.lock().unwrap();
        f(
            &pb,
            self.launch_revision.load(Ordering::Acquire),
            self.stop_revision.load(Ordering::Acquire),
            self.control_revision.load(Ordering::Acquire),
            self.seek_revision.load(Ordering::Acquire),
        )
    }

    #[doc(hidden)]
    pub fn is_playback_locked(&self) -> bool {
        self.playback.try_lock().is_err()
    }

    pub fn matches_playback_revisions(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
    ) -> bool {
        self.run_if_revisions(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            || (),
        )
        .is_some()
    }

    /// Execute `f` while holding `self.playback` if and only if session ownership still matches.
    pub fn run_if_revisions<R>(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            Some(expected_launch_revision),
            Some(expected_stop_revision),
        ) {
            return None;
        }
        Some(f())
    }

    pub fn clear_eos_countdown_if_revisions(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
    ) -> bool {
        self.clear_eos_countdown_and_run_if_revisions(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            || (),
        )
        .is_some()
    }

    /// Execute `f` while holding `self.playback` and clear `eos_countdown_secs` iff session
    /// ownership still matches `(expected_video_id, expected_launch_revision, expected_stop_revision)`.
    pub fn clear_eos_countdown_and_run_if_revisions<R>(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        self.clear_eos_countdown_and_run_with_state_if_revisions(
            expected_video_id,
            expected_launch_revision,
            expected_stop_revision,
            |_| f(),
        )
    }

    /// Execute `f(&pb)` while holding `self.playback` and clear `eos_countdown_secs` iff session
    /// ownership still matches `(expected_video_id, expected_launch_revision, expected_stop_revision)`.
    pub fn clear_eos_countdown_and_run_with_state_if_revisions<R>(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        f: impl FnOnce(&YouTubePlaybackState) -> R,
    ) -> Option<R> {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            Some(expected_launch_revision),
            Some(expected_stop_revision),
        ) {
            return None;
        }
        pb.eos_countdown_secs = None;
        Some(f(&pb))
    }

    pub fn clear_eos_countdown_for_video_and_revisions(&self, video_id: &str) -> Option<(u64, u64)> {
        let mut pb = self.playback.lock().unwrap();
        if pb.video_id.as_deref() != Some(video_id) {
            return None;
        }
        pb.eos_countdown_secs = None;
        Some((
            self.launch_revision.load(Ordering::Acquire),
            self.stop_revision.load(Ordering::Acquire),
        ))
    }

    /// Deterministically seed browse results and optional active playback state for headless QA
    /// simulation without spawning external player binaries or touching live Innertube endpoints.
    pub fn seed_qa_state(
        &self,
        videos: Vec<YouTubeVideo>,
        active: Option<(YouTubeVideo, u64)>,
        up_next: Vec<YouTubeVideo>,
    ) -> YouTubePlaybackState {
        *self.last_results.lock().unwrap() = videos;
        if let Some((video, position_secs)) = active {
            let mut pb = match self.commit_video_playback_internal(video, position_secs, false) {
                Ok(pb) => pb,
                Err(_) => self.playback.lock().unwrap().clone(),
            };
            if !up_next.is_empty() {
                self.set_up_next(up_next);
                pb = self.playback.lock().unwrap().clone();
            }
            pb
        } else {
            let mut pb = self.playback.lock().unwrap();
            let autoplay_next = pb.autoplay_next;
            let filtered_up_next: Vec<YouTubeVideo> = up_next
                .into_iter()
                .filter(|v| self.is_video_allowed_by_policy(v))
                .collect();
            *pb = YouTubePlaybackState {
                status: YouTubeStatus::Browsing,
                viewer_backend: self.viewer_backend,
                viewer_url: Some(YOUTUBE_TV_URL.to_string()),
                autoplay_next,
                up_next: filtered_up_next,
                ..YouTubePlaybackState::default()
            };
            self.clear_enrichment_for_video_locked(None);
            self.launch_revision.fetch_add(1, Ordering::AcqRel);
            self.bump_stop_revision_locked();
            self.control_revision.fetch_add(1, Ordering::AcqRel);
            pb.clone()
        }
    }

    fn set_up_next_locked(&self, pb: &mut YouTubePlaybackState, videos: Vec<YouTubeVideo>) {
        let current = pb.video_id.clone().unwrap_or_default();
        let mut seen = HashSet::new();
        if !current.is_empty() {
            seen.insert(current);
        }
        pb.up_next = videos
            .into_iter()
            .filter(|v| self.is_video_allowed_by_policy(v) && seen.insert(v.video_id.clone()))
            .collect();
    }

    pub fn set_up_next(&self, videos: Vec<YouTubeVideo>) {
        let mut pb = self.playback.lock().unwrap();
        self.set_up_next_locked(&mut pb, videos);
    }

    pub fn set_up_next_if_revisions(
        &self,
        expected_video_id: Option<&str>,
        expected_launch_revision: u64,
        expected_stop_revision: u64,
        videos: Vec<YouTubeVideo>,
    ) -> bool {
        let mut pb = self.playback.lock().unwrap();
        if !self.eos_session_matches_locked(
            &pb,
            expected_video_id,
            Some(expected_launch_revision),
            Some(expected_stop_revision),
        ) {
            return false;
        }
        // A refresh is advisory. Never replace a sender's ordered list or erase the
        // remaining queue on a timeout, empty result, or policy change during fetch.
        let source = if pb.cast_playlist.as_ref().is_some_and(YouTubeCastPlaylist::ordered) {
            for queued in &mut pb.up_next {
                if let Some(row) = videos.iter().find(|row| row.video_id == queued.video_id) {
                    if queued.channel == "YouTube Cast" || row.channel_id.is_some() {
                        *queued = row.clone();
                    }
                }
            }
            "cast"
        } else {
            let current = pb.video_id.as_deref().unwrap_or_default();
            let fresh = self.filter_up_next_candidates(&videos, current, false);
            if !fresh.is_empty() {
                pb.up_next = fresh;
                "related"
            } else {
                let retained = self.eligible_queue_locked(&pb);
                if retained.is_empty() {
                    pb.up_next = self.filter_up_next_candidates(&[], current, true);
                    if pb.up_next.is_empty() { "empty" } else { "browse" }
                } else {
                    pb.up_next = retained;
                    "retained"
                }
            }
        };
        log::info!(event = "yt_up_next_ready", source = source, count = pb.up_next.len();
            "updated native YouTube queue");
        true
    }

    pub fn peek_next_video(&self) -> Option<YouTubeVideo> {
        let pb = self.playback.lock().unwrap();
        self.peek_next_video_locked(&pb)
    }

    pub fn prewarm_next_video_id(&self, current: &str, revisions: Option<(u64, u64)>) -> Option<String> {
        let pb = self.playback.lock().unwrap();
        if !pb.autoplay_next || !self.eos_session_matches_locked(
            &pb, Some(current), revisions.map(|r| r.0), revisions.map(|r| r.1),
        ) {
            return None;
        }
        self.peek_next_video_locked(&pb)
            .map(|v| v.video_id)
            .filter(|id| id != current)
    }

    fn advance_next_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        autoplay: bool,
    ) -> Result<YouTubePlaybackState, String> {
        let next = self.peek_next_video_locked(pb);
        log::info!(event = "yt_next_selection", autoplay = autoplay, available = next.is_some(),
            cast = pb.cast_playlist.as_ref().is_some_and(YouTubeCastPlaylist::ordered);
            "selected native YouTube successor");
        let video = next.ok_or_else(|| "no next YouTube video available".to_string())?;
        let audio_only = pb.audio_only;
        self.check_video_policy(video.channel_id.as_deref(), audio_only, false)?;
        Ok(self.commit_video_playback_validated_locked(pb, video, 0, audio_only, true))
    }

    pub fn has_previous_video(&self) -> bool {
        !self.history.lock().unwrap().is_empty()
    }

    /// Fetch raw JPEG bytes for a validated 11-char YouTube video thumbnail with a strict byte
    /// cap and non-redirect HTTP policy.
    pub async fn fetch_thumbnail_bytes(
        &self,
        video_id: &str,
        max_bytes: usize,
        timeout: std::time::Duration,
    ) -> Option<Vec<u8>> {
        if !is_valid_youtube_video_id(video_id) {
            return None;
        }
        let url = format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg");
        let resp = self
            .http
            .get(&url)
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        read_bounded_bytes(resp, max_bytes, "youtube thumbnail")
            .await
            .ok()
    }

    /// Fetch Up-Next / related video suggestions via Innertube `/youtubei/v1/next`.
    /// Return only fresh, playable suggestions. Fallback selection belongs to the revision-checked
    /// commit so a failed fetch cannot overwrite a queued video with unrelated browse results.
    pub async fn fetch_up_next(&self, video_id: &str) -> Vec<YouTubeVideo> {
        let vid = video_id.trim();
        let mut excluded: HashSet<String> = self.recent_ids.lock().unwrap().iter().cloned().collect();
        for h in self.history.lock().unwrap().iter() {
            excluded.insert(h.video_id.clone());
        }
        if !vid.is_empty() {
            excluded.insert(vid.to_string());
        }

        if is_valid_youtube_video_id(vid) {
            let clean_base = self.innertube_base_url.trim_end_matches('/');
            let allow_loopback = reqwest::Url::parse(clean_base)
                .ok()
                .and_then(|u| u.host_str().map(is_loopback_host))
                .unwrap_or(false);
            let url = format!("{clean_base}/youtubei/v1/next?prettyPrint=false");
            let visitor = self.current_visitor_data();
            let mut client_obj = serde_json::json!({
                "clientName": "WEB",
                "clientVersion": YOUTUBE_WEB_CLIENT_VERSION,
                "hl": "en",
                "gl": "US"
            });
            if let Some(ref vd) = visitor
                && let Some(map) = client_obj.as_object_mut()
            {
                map.insert("visitorData".to_string(), Value::from(vd.as_str()));
            }
            let body = serde_json::json!({
                "context": { "client": client_obj },
                "videoId": vid
            });
            let mut headers = vec![
                ("X-YouTube-Client-Name", YOUTUBE_WEB_CLIENT_ID),
                ("X-YouTube-Client-Version", YOUTUBE_WEB_CLIENT_VERSION),
            ];
            if let Some(ref vd) = visitor {
                headers.push(("X-Goog-Visitor-Id", vd.as_str()));
            }
            if let Ok(resp) = post_json_with_safe_redirects(
                &self.http,
                &url,
                &body,
                "Mozilla/5.0",
                &headers,
                allow_loopback,
                "youtube innertube next",
            )
            .await
                && resp.status().is_success()
                && let Ok(val) =
                    read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube next").await
            {
                self.record_visitor_data_if_needed(
                    val.pointer("/responseContext/visitorData")
                        .and_then(Value::as_str),
                );
                let active_dur = {
                    let pb = self.playback.lock().unwrap();
                    if pb.video_id.as_deref() == Some(vid) {
                        pb.duration_secs
                    } else {
                        0
                    }
                };
                let (next_chapters, next_highlight) =
                    crate::youtube_enrichment::extract_next_chapters_and_highlight(
                        &val,
                        active_dur,
                    );
                if !next_chapters.is_empty() || next_highlight.is_some() {
                    let mut pb = self.playback.lock().unwrap();
                    if pb.video_id.as_deref() == Some(vid) {
                        let mut enr = self.enrichment.lock().unwrap();
                        if !next_chapters.is_empty()
                            && (pb.chapters.is_empty() || enr.chapters_are_auto)
                        {
                            pb.chapters = next_chapters;
                            enr.chapters_are_auto = false;
                        }
                        if pb.highlight_secs.is_none()
                            && let Some(hl) = next_highlight
                        {
                            pb.highlight_secs = Some(hl);
                        }
                    }
                }
                let filtered = self.rank_up_next(&val, excluded);
                if !filtered.is_empty() {
                    return filtered;
                }
            }
        }

        log::warn!(
            event = "yt_up_next_fallback";
            "youtube innertube up-next returned no playable suggestions"
        );
        Vec::new()
    }

    fn rank_up_next(&self, val: &Value, mut excluded: HashSet<String>) -> Vec<YouTubeVideo> {
        let overlay = val.pointer("/playerOverlays/playerOverlayRenderer/autoplay/playerOverlayAutoplayRenderer");
        let target = ["twoColumnWatchNextResults", "singleColumnWatchNextResults"]
            .into_iter()
            .find_map(|layout| val.get("contents")?.get(layout)?
                .pointer("/autoplay/autoplay/sets/0/autoplayVideo/watchEndpoint/videoId"))
            .or_else(|| overlay?.get("videoId"))
            .or_else(|| overlay?.pointer("/navigationEndpoint/watchEndpoint/videoId"))
            .and_then(Value::as_str)
            .filter(|id| is_valid_youtube_video_id(id));
        // WHY: the autoplay endpoint is an ID, not a playable row. Promote only a parsed,
        // allowed video, retaining its title, channel, duration and thumbnail.
        let mut rows = Vec::new();
        collect_innertube_videos_depth(val, 64, 0, &mut excluded, &mut rows);
        if let Some(video) = overlay.and_then(parse_innertube_video_renderer)
            && excluded.insert(video.video_id.clone())
        {
            rows.push(video);
        }
        let mut rows = self.filter_videos_for_policy(rows);
        let selected = target.and_then(|id| rows.iter().position(|v| v.video_id == id));
        if let Some(index) = selected {
            rows[..=index].rotate_right(1);
        }
        rows.truncate(MAX_UP_NEXT);
        log::info!(event = "yt_up_next_ranked", has_target = target.is_some(),
            selected = selected.is_some(), count = rows.len(); "ranked native YouTube suggestions");
        rows
    }

    /// Clean-room unauthenticated `WEB_REMIX` studio track search (with bounded album browse
    /// enrichment) for canonical studio music tracks with clean titles, artists, and durations.
    pub async fn fetch_web_remix_studio_tracks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::music::MusicTrack>, String> {
        let visitor = self.current_visitor_data();
        let (tracks, fresh_visitor) = query_web_remix_studio_tracks(
            &self.http,
            &self.innertube_base_url,
            visitor.as_deref(),
            MusicSearch::General(query),
            limit,
        )
        .await?;
        self.record_visitor_data_if_needed(fresh_visitor.as_deref());
        Ok(tracks)
    }

    /// Resolve direct CDN streams (`video_url`, `audio_url`, `muxed_url`) for `video_id`
    /// via Innertube `/youtubei/v1/player` (`VISIONOS` -> `IOS_PRODUCER` -> `ANDROID_KIDS`),
    /// parallel-probing candidate URLs for 200/206 before accepting, with single-flight
    /// coalescing, `BOT_WALL` exponential backoff, sandboxed `yt-dlp` fallback, and 600 s caching.
    pub async fn resolve_media_streams(
        &self,
        video_id: &str,
    ) -> Result<ResolvedYouTubeStreams, String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let ytdlp_bin = (clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL).then_some("yt-dlp");
        let audio_only = self.playback.lock().unwrap().audio_only;
        self.resolve_media_streams_with_policy_flags(video_id, ytdlp_bin, None, audio_only, false)
            .await
    }

    /// Resolve a WebM/Opus or Ogg/Opus audio stream URL (plus verified `channel_id` and `title`)
    /// for offline pinned-music caching (`PinnedAudioCache`).
    ///
    /// Primary Apple InnerTube clients (`VISIONOS` / `IOS_PRODUCER`) return AAC/M4A streams, so
    /// when `opus_audio_url` is absent this explicitly queries `ANDROID_KIDS` (and sandboxed
    /// `yt-dlp` outside Kids Mode) for an Opus stream before falling back to `audio_url`.
    pub async fn resolve_pinned_opus_stream(
        &self,
        video_id: &str,
    ) -> Result<ResolvedPinnedAudioStream, String> {
        let vid = video_id.trim();
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let ytdlp_bin = (clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL).then_some("yt-dlp");
        let allow_loopback = reqwest::Url::parse(clean_base)
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false);
        let policy = youtube_ssrf_policy(allow_loopback);
        let should_probe_url = |u: &str| {
            clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL
                || (allow_loopback
                    && reqwest::Url::parse(u)
                        .ok()
                        .and_then(|p| p.host_str().map(is_loopback_host))
                        .unwrap_or(false))
        };

        let streams = self
            .resolve_media_streams_with_policy_flags(vid, ytdlp_bin, None, true, true)
            .await?;

        if let Some(opus_url) = streams.opus_audio_url.clone().filter(|u| !u.trim().is_empty()) {
            let ok = if should_probe_url(&opus_url) {
                probe_stream_url(
                    &self.http,
                    &opus_url,
                    streams.user_agent.as_deref(),
                    policy,
                    streams.client_name.as_deref().unwrap_or("unknown"),
                    "audio_only",
                )
                .await
                .is_ok()
            } else {
                validate_ssrf_url_with_dns(&opus_url, policy).await.is_ok()
            };
            if ok {
                return Ok(ResolvedPinnedAudioStream {
                    audio_url: opus_url,
                    title: streams.title,
                    channel_id: streams.channel_id,
                    user_agent: streams.user_agent,
                });
            }
        }

        // Apple clients (VISIONOS / IOS_PRODUCER) typically serve only M4A/AAC adaptive audio;
        // query ANDROID_KIDS for a direct WebM/Opus adaptive stream.
        if let Some(android_profile) = self
            .effective_player_profiles()
            .into_iter()
            .find(|p| p.client_name.eq_ignore_ascii_case("ANDROID_KIDS"))
        {
            let player_url = format!("{clean_base}/youtubei/v1/player?prettyPrint=false");
            if let Ok(android_streams) = self
                .fetch_innertube_player_streams(
                    &player_url,
                    vid,
                    &android_profile,
                    allow_loopback,
                    policy,
                )
                .await
            {
                let channel_id = android_streams.channel_id.or(streams.channel_id.clone());
                let title = android_streams.title.or(streams.title.clone());
                if let Some(yt_policy) = self.policy_store()
                    && yt_policy.is_kids_mode_active()
                    && !yt_policy.is_channel_allowed(channel_id.as_deref())
                {
                    return Err(
                        "YouTube stream blocked by Kids Mode: channel is not allowlisted".into(),
                    );
                }
                if let Some(opus_url) = android_streams
                    .opus_audio_url
                    .filter(|u| !u.trim().is_empty())
                {
                    let ok = if should_probe_url(&opus_url) {
                        probe_stream_url(
                            &self.http,
                            &opus_url,
                            android_streams.user_agent.as_deref(),
                            policy,
                            android_profile.client_name,
                            "audio_only",
                        )
                        .await
                        .is_ok()
                    } else {
                        validate_ssrf_url_with_dns(&opus_url, policy).await.is_ok()
                    };
                    if ok {
                        return Ok(ResolvedPinnedAudioStream {
                            audio_url: opus_url,
                            title,
                            channel_id,
                            user_agent: android_streams.user_agent,
                        });
                    }
                }
            }
        }

        if !self.is_kids_mode_active()
            && let Some(bin) = ytdlp_bin
            && let Ok(opus_url) = resolve_opus_with_yt_dlp_cmd(vid, policy, bin, None).await
        {
            return Ok(ResolvedPinnedAudioStream {
                audio_url: opus_url,
                title: streams.title,
                channel_id: streams.channel_id,
                user_agent: Some("Mozilla/5.0".to_string()),
            });
        }

        let audio_url = streams
            .audio_url
            .or(streams.muxed_url)
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| "no playable audio stream available".to_string())?;
        Ok(ResolvedPinnedAudioStream {
            audio_url,
            title: streams.title,
            channel_id: streams.channel_id,
            user_agent: streams.user_agent,
        })
    }

    fn cached_streams_if_fresh(&self, vid: &str) -> Option<ResolvedYouTubeStreams> {
        let mut cache = self.stream_cache.lock().unwrap();
        if cache.len() > 64 {
            cache.retain(|_, (ts, _)| ts.elapsed() < YOUTUBE_STREAM_CACHE_TTL);
        }
        cache
            .get(vid)
            .filter(|(cached_at, _)| cached_at.elapsed() < YOUTUBE_STREAM_CACHE_TTL)
            .map(|(_, streams)| streams.clone())
    }

    fn emit_stream_resolve_telemetry(streams: &ResolvedYouTubeStreams, cache_hit: bool) {
        tracing::info!(
            event = "yt_stream_resolve",
            client = streams.client_name.as_deref().unwrap_or("unknown"),
            has_audio = streams.audio_url.is_some(),
            has_video = streams.video_url.is_some(),
            loudness_gain_milli = streams.loudness_gain_milli,
            cache_hit = cache_hit,
            "resolved youtube streams"
        );
    }

    #[cfg(test)]
    async fn resolve_media_streams_inner(
        &self,
        video_id: &str,
        ytdlp_bin: Option<&str>,
        qjs_override: Option<&Path>,
    ) -> Result<ResolvedYouTubeStreams, String> {
        let audio_only = self.playback.lock().unwrap().audio_only;
        self.resolve_media_streams_with_policy_flags(
            video_id,
            ytdlp_bin,
            qjs_override,
            audio_only,
            false,
        )
        .await
    }

    async fn resolve_media_streams_with_policy_flags(
        &self,
        video_id: &str,
        ytdlp_bin: Option<&str>,
        qjs_override: Option<&Path>,
        is_audio_only: bool,
        is_music: bool,
    ) -> Result<ResolvedYouTubeStreams, String> {
        let vid = video_id.trim();
        if !is_valid_youtube_video_id(vid) {
            return Err(format!("invalid YouTube video_id '{vid}'"));
        }

        if let Some(policy) = self.policy_store()
            && let Some(reason) = policy.blocked_reason(is_audio_only, is_music)
        {
            return Err(format!("YouTube stream blocked by Kids Mode ({reason})"));
        }

        let kids_active = self.is_kids_mode_active();
        if let Some(streams) = self.cached_streams_if_fresh(vid)
            && (is_audio_only || streams.video_url.is_some() || streams.muxed_url.is_some())
        {
            if let Some(policy) = self.policy_store()
                && policy.is_kids_mode_active()
            {
                if !policy.is_channel_allowed(streams.channel_id.as_deref()) {
                    return Err(
                        "YouTube stream blocked by Kids Mode: channel is not allowlisted".into(),
                    );
                }
                if streams.client_name.as_deref() == Some("ANDROID_KIDS") {
                    Self::emit_stream_resolve_telemetry(&streams, true);
                    return Ok(streams);
                }
            } else {
                Self::emit_stream_resolve_telemetry(&streams, true);
                return Ok(streams);
            }
        }

        struct InFlightSlot<'a> {
            map: &'a Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
            vid: String,
            lock: Arc<tokio::sync::Mutex<()>>,
        }
        impl Drop for InFlightSlot<'_> {
            fn drop(&mut self) {
                let mut map = self.map.lock().unwrap();
                if let Some(existing) = map.get(&self.vid)
                    && Arc::ptr_eq(existing, &self.lock)
                    && Arc::strong_count(existing) == 2
                {
                    map.remove(&self.vid);
                }
            }
        }

        let flight_lock = {
            let mut map = self.in_flight_resolves.lock().unwrap();
            if map.len() > 64 {
                map.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            Arc::clone(
                map.entry(vid.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let slot = InFlightSlot {
            map: &self.in_flight_resolves,
            vid: vid.to_string(),
            lock: flight_lock,
        };
        let _flight_guard = slot.lock.lock().await;

        if let Some(streams) = self.cached_streams_if_fresh(vid)
            && (is_audio_only || streams.video_url.is_some() || streams.muxed_url.is_some())
        {
            if let Some(policy) = self.policy_store()
                && policy.is_kids_mode_active()
            {
                if !policy.is_channel_allowed(streams.channel_id.as_deref()) {
                    return Err(
                        "YouTube stream blocked by Kids Mode: channel is not allowlisted".into(),
                    );
                }
                if streams.client_name.as_deref() == Some("ANDROID_KIDS") {
                    Self::emit_stream_resolve_telemetry(&streams, true);
                    return Ok(streams);
                }
            } else {
                Self::emit_stream_resolve_telemetry(&streams, true);
                return Ok(streams);
            }
        }

        if self.is_bot_wall_active() {
            return Err("YouTube bot-wall backoff active; retry later".into());
        }

        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let allow_loopback = reqwest::Url::parse(clean_base)
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false);
        let policy = youtube_ssrf_policy(allow_loopback);
        let url = format!("{clean_base}/youtubei/v1/player?prettyPrint=false");

        let should_probe_url = |u: &str| {
            clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL
                || (allow_loopback
                    && reqwest::Url::parse(u)
                        .ok()
                        .and_then(|p| p.host_str().map(is_loopback_host))
                        .unwrap_or(false))
        };

        let profiles = self.ordered_player_profiles_for_video(vid);
        let mut errors = Vec::new();
        let mut fallback_muxed: Option<ResolvedYouTubeStreams> = None;
        let mut saw_bot_wall = false;
        for profile in &profiles {
            match self
                .fetch_innertube_player_streams(&url, vid, profile, allow_loopback, policy)
                .await
            {
                Ok(streams)
                    if (is_audio_only && streams.audio_url.is_some())
                        || (streams.video_url.is_some() && streams.audio_url.is_some())
                        || streams.muxed_url.is_some() =>
                {
                    if let Some(yt_policy) = self.policy_store()
                        && yt_policy.is_kids_mode_active()
                    {
                        if let Some(reason) = yt_policy.blocked_reason(is_audio_only, is_music) {
                            return Err(format!("YouTube stream blocked by Kids Mode ({reason})"));
                        }
                        if !yt_policy.is_channel_allowed(streams.channel_id.as_deref()) {
                            return Err(
                                "YouTube stream blocked by Kids Mode: channel is not allowlisted"
                                    .into(),
                            );
                        }
                    }
                    let probe = async |url: &str, stream_kind: &str| {
                        if should_probe_url(url) {
                            probe_stream_url(
                                &self.http,
                                url,
                                streams.user_agent.as_deref(),
                                policy,
                                profile.client_name,
                                stream_kind,
                            )
                            .await
                        } else {
                            validate_ssrf_url_with_dns(url, policy).await.map(|_| ())
                        }
                    };
                    if is_audio_only && let Some(a_url) = streams.audio_url.as_deref() {
                        if let Err(pe) = probe(a_url, "audio_only").await {
                            errors.push(format!("{}: {pe}", profile.client_name));
                            if fallback_muxed.is_none()
                                && let Some(mux) = streams.muxed_url.as_deref()
                                && probe(mux, "muxed").await.is_ok()
                            {
                                fallback_muxed = Some(ResolvedYouTubeStreams {
                                    video_url: None,
                                    audio_url: None,
                                    ..streams
                                });
                            }
                            continue;
                        }
                        let audio_only_streams = ResolvedYouTubeStreams {
                            video_url: None,
                            muxed_url: None,
                            ..streams
                        };
                        self.reset_bot_wall();
                        self.stream_cache
                            .lock()
                            .unwrap()
                            .insert(vid.to_string(), (Instant::now(), audio_only_streams.clone()));
                        Self::emit_stream_resolve_telemetry(&audio_only_streams, false);
                        return Ok(audio_only_streams);
                    }
                    let has_split = streams.video_url.is_some() && streams.audio_url.is_some();
                    if has_split {
                        let v_url = streams.video_url.as_deref().unwrap_or("");
                        let a_url = streams.audio_url.as_deref().unwrap_or("");
                        let (v_res, a_res) =
                            tokio::join!(probe(v_url, "split_video"), probe(a_url, "split_audio"));
                        let split_err = v_res.err().or_else(|| a_res.err());
                        if let Some(pe) = split_err {
                            errors.push(format!("{}: {pe}", profile.client_name));
                            if fallback_muxed.is_none()
                                && let Some(mux) = streams.muxed_url.as_deref()
                                && probe(mux, "muxed").await.is_ok()
                            {
                                fallback_muxed = Some(ResolvedYouTubeStreams {
                                    video_url: None,
                                    audio_url: None,
                                    ..streams
                                });
                            }
                            continue;
                        }
                        self.reset_bot_wall();
                        self.stream_cache
                            .lock()
                            .unwrap()
                            .insert(vid.to_string(), (Instant::now(), streams.clone()));
                        Self::emit_stream_resolve_telemetry(&streams, false);
                        return Ok(streams);
                    } else if let Some(mux) = streams.muxed_url.as_deref() {
                        if let Err(pe) = probe(mux, "muxed").await {
                            errors.push(format!("{}: {pe}", profile.client_name));
                            continue;
                        }
                        if fallback_muxed.is_none() {
                            fallback_muxed = Some(ResolvedYouTubeStreams {
                                video_url: None,
                                audio_url: None,
                                ..streams
                            });
                        }
                    }
                }
                Ok(_) => errors.push(format!(
                    "{}: playability OK but no direct MP4/AAC stream URLs",
                    profile.client_name
                )),
                Err(e) => {
                    if e.is_bot_wall() {
                        saw_bot_wall = true;
                    }
                    errors.push(format!("{}: {}", profile.client_name, e.message()));
                }
            }
        }

        if let Some(streams) = fallback_muxed {
            self.check_video_policy(streams.channel_id.as_deref(), is_audio_only, is_music)?;
            self.reset_bot_wall();
            self.stream_cache
                .lock()
                .unwrap()
                .insert(vid.to_string(), (Instant::now(), streams.clone()));
            Self::emit_stream_resolve_telemetry(&streams, false);
            return Ok(streams);
        }

        // Fail closed in Kids Mode: `yt-dlp -g` does not carry verified `channel_id` metadata.
        if !kids_active
            && !self.is_kids_mode_active()
            && let Some(bin) = ytdlp_bin
        {
            tracing::warn!(
                event = "yt_stream_fallback_ytdlp",
                attempts = errors.len(),
                saw_bot_wall = saw_bot_wall,
                "all InnerTube clients failed; falling back to yt-dlp"
            );
            match resolve_with_yt_dlp_cmd(vid, policy, bin, qjs_override).await {
                Ok(streams)
                    if (streams.video_url.is_some() && streams.audio_url.is_some())
                        || streams.muxed_url.is_some() =>
                {
                    self.check_video_policy(
                        streams.channel_id.as_deref(),
                        is_audio_only,
                        is_music,
                    )?;
                    self.reset_bot_wall();
                    self.stream_cache
                        .lock()
                        .unwrap()
                        .insert(vid.to_string(), (Instant::now(), streams.clone()));
                    Self::emit_stream_resolve_telemetry(&streams, false);
                    return Ok(streams);
                }
                Ok(_) => errors.push("yt-dlp: no usable stream URLs returned".to_string()),
                Err(e) => errors.push(format!("yt-dlp: {e}")),
            }
        }

        if saw_bot_wall {
            self.record_bot_wall_hit();
        }

        Err(format!(
            "failed to resolve YouTube media streams for '{vid}': {}",
            errors.join("; ")
        ))
    }

    async fn fetch_innertube_player_streams(
        &self,
        player_url: &str,
        video_id: &str,
        profile: &EffectiveInnertubeProfile,
        allow_loopback: bool,
        policy: SsrfPolicy,
    ) -> Result<ResolvedYouTubeStreams, InnertubePlayerError> {
        let visitor = self.current_visitor_data();
        let mut client_obj = serde_json::json!({
            "clientName": profile.client_name,
            "clientVersion": profile.client_version,
            "deviceMake": profile.device_make,
            "deviceModel": profile.device_model,
            "osName": profile.os_name,
            "osVersion": profile.os_version,
            "hl": "en",
            "gl": "US"
        });
        if let Some(sdk) = profile.android_sdk_version
            && let Some(map) = client_obj.as_object_mut()
        {
            map.insert("androidSdkVersion".to_string(), Value::from(sdk));
        }
        if let Some(ref vd) = visitor
            && let Some(map) = client_obj.as_object_mut()
        {
            map.insert("visitorData".to_string(), Value::from(vd.as_str()));
        }
        let body = serde_json::json!({
            "context": { "client": client_obj },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let mut headers = vec![
            ("X-YouTube-Client-Name", profile.client_id),
            ("X-YouTube-Client-Version", profile.client_version.as_str()),
        ];
        if let Some(ref vd) = visitor {
            headers.push(("X-Goog-Visitor-Id", vd.as_str()));
        }
        let resp = post_json_with_safe_redirects(
            &self.http,
            player_url,
            &body,
            &profile.user_agent,
            &headers,
            allow_loopback,
            "youtube innertube player",
        )
        .await
        .map_err(InnertubePlayerError::Other)?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(InnertubePlayerError::BotWall("HTTP 429 Too Many Requests".into()));
        }
        if !resp.status().is_success() {
            return Err(InnertubePlayerError::Other(format!("HTTP {}", resp.status())));
        }
        let payload =
            read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube player")
                .await
                .map_err(InnertubePlayerError::Other)?;
        self.record_visitor_data_if_needed(
            payload
                .pointer("/responseContext/visitorData")
                .and_then(Value::as_str),
        );
        let (streams, translatable) = parse_innertube_player_streams_with_caption_meta(
            &payload,
            profile.client_name,
            &profile.user_agent,
            policy,
        )?;
        if !translatable.is_empty() {
            let mut enr = self.enrichment.lock().unwrap();
            if enr.caption_translatable.len() > 128 {
                enr.caption_translatable.clear();
            }
            enr.caption_translatable.extend(translatable);
        }
        Ok(streams)
    }

    /// Control active YouTube playback (`pause`, `resume`, `seek`, `seek_delta`, `browse`, `stop`,
    /// `next`, `previous`, `toggle_autoplay`, `autoplay_on`, `autoplay_off`, `cancel_autoplay`).
    pub fn control(
        &self,
        action: &str,
        position_secs: Option<i64>,
    ) -> Result<YouTubePlaybackState, String> {
        self.control_with_revisions(action, position_secs)
            .map(|(pb, _, _)| pb)
    }

    /// Control active YouTube playback and return `(state, launch_revision, stop_revision)` captured
    /// atomically under the playback lock so callers can launch `YouTubePlayer` with revision fencing.
    pub fn control_with_revisions(
        &self,
        action: &str,
        position_secs: Option<i64>,
    ) -> Result<(YouTubePlaybackState, u64, u64), String> {
        self.control_with_all_revisions(action, position_secs)
            .map(|(pb, launch_rev, stop_rev, _, _)| (pb, launch_rev, stop_rev))
    }

    /// Control active YouTube playback and return `(state, launch_rev, stop_rev, control_rev, seek_rev)`
    /// captured atomically under `self.playback`.
    pub fn control_with_all_revisions(
        &self,
        action: &str,
        position_secs: Option<i64>,
    ) -> Result<(YouTubePlaybackState, u64, u64, u64, u64), String> {
        let normalized = action.trim().to_ascii_lowercase();
        let mut pb = self.playback.lock().unwrap();
        match normalized.as_str() {
            "next" => {
                self.advance_next_locked(&mut pb, false)?;
            }
            "previous" => {
                let prev_video = {
                    let mut hist = self.history.lock().unwrap();
                    hist.pop()
                }
                .ok_or_else(|| "no previous YouTube video in history".to_string())?;
                if let Err(err) = self.check_video_policy(prev_video.channel_id.as_deref(), false, false)
                {
                    self.history.lock().unwrap().push(prev_video);
                    return Err(err);
                }
                if let Some(current) = playback_state_to_video(&pb)
                    && current.video_id != prev_video.video_id
                {
                    self.recent_ids
                        .lock()
                        .unwrap()
                        .retain(|id| id != &current.video_id);
                    pb.up_next.retain(|v| v.video_id != current.video_id);
                    pb.up_next.insert(0, current);
                }
                self.commit_video_playback_locked(&mut pb, prev_video, 0, false)?;
            }
            "pause" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to pause".into());
                }
                pb.status = YouTubeStatus::Paused;
                self.record_history_from_pb_locked(&pb, true);
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "resume" | "play" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to resume".into());
                }
                self.check_video_policy(pb.channel_id.as_deref(), pb.audio_only, false)?;
                if normalized == "play" { pb.pending_seek = None; }
                pb.status = YouTubeStatus::Playing;
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "seek" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to seek".into());
                }
                let target = position_secs.ok_or_else(|| {
                    "youtube.control seek requires position_secs".to_string()
                })?;
                let next_pos = if target < 0 {
                    pb.position_secs.saturating_sub(target.unsigned_abs())
                } else {
                    target as u64
                };
                pb.position_secs = if pb.duration_secs > 0 {
                    next_pos.min(pb.duration_secs)
                } else {
                    next_pos
                };
                pb.pending_seek = Some((pb.position_secs, Instant::now() + Duration::from_secs(3)));
                self.seek_revision.fetch_add(1, Ordering::AcqRel);
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "seek_delta" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to seek".into());
                }
                let delta = position_secs.ok_or_else(|| {
                    "youtube.control seek_delta requires position_secs".to_string()
                })?;
                let next_pos = if delta < 0 {
                    pb.position_secs.saturating_sub(delta.unsigned_abs())
                } else {
                    pb.position_secs.saturating_add(delta as u64)
                };
                pb.position_secs = if pb.duration_secs > 0 {
                    next_pos.min(pb.duration_secs)
                } else {
                    next_pos
                };
                pb.pending_seek = Some((pb.position_secs, Instant::now() + Duration::from_secs(3)));
                self.seek_revision.fetch_add(1, Ordering::AcqRel);
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "toggle_autoplay" => {
                pb.autoplay_next = !pb.autoplay_next;
                if !pb.autoplay_next {
                    pb.eos_countdown_secs = None;
                }
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "autoplay_on" => {
                pb.autoplay_next = true;
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "autoplay_off" => {
                pb.autoplay_next = false;
                pb.eos_countdown_secs = None;
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "cancel_autoplay" => {
                pb.eos_countdown_secs = None;
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "browse" => {
                let autoplay_next = pb.autoplay_next;
                let has_results = !self.last_results.lock().unwrap().is_empty();
                *pb = YouTubePlaybackState {
                    status: if has_results {
                        YouTubeStatus::Browsing
                    } else {
                        YouTubeStatus::Idle
                    },
                    viewer_backend: self.viewer_backend,
                    autoplay_next,
                    ..YouTubePlaybackState::default()
                };
                self.clear_enrichment_for_video_locked(None);
                self.bump_stop_revision_locked();
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "stop" => {
                self.record_history_from_pb_locked(&pb, true);
                let autoplay_next = pb.autoplay_next;
                *pb = YouTubePlaybackState {
                    viewer_backend: self.viewer_backend,
                    autoplay_next,
                    ..YouTubePlaybackState::default()
                };
                self.clear_enrichment_for_video_locked(None);
                self.bump_stop_revision_locked();
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            other => {
                return Err(format!(
                    "unsupported youtube.control action '{other}' (expected pause, resume, seek, seek_delta, browse, stop, next, previous, toggle_autoplay, autoplay_on, autoplay_off, cancel_autoplay)"
                ));
            }
        }
        let launch_rev = self.launch_revision.load(Ordering::Acquire);
        let stop_rev = self.stop_revision.load(Ordering::Acquire);
        let control_rev = self.control_revision.load(Ordering::Acquire);
        let seek_rev = self.seek_revision.load(Ordering::Acquire);
        Ok((pb.clone(), launch_rev, stop_rev, control_rev, seek_rev))
    }

    /// Stop any active YouTube playback (used by single-mixer speaker handoff & `media.stop`).
    /// Returns `true` if a video was playing or paused.
    pub fn stop(&self) -> bool {
        self.stop_with_revision().0
    }

    /// Stop any active YouTube playback and return `(was_active, new_stop_revision)`
    /// captured atomically under `self.playback`.
    pub fn stop_with_revision(&self) -> (bool, u64) {
        #[cfg(test)]
        if let Some(hook) = self.before_stop_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        let new_stop_rev = self.bump_stop_revision_locked();
        self.control_revision.fetch_add(1, Ordering::AcqRel);
        let was_active = matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        if pb.status != YouTubeStatus::Idle {
            self.record_history_from_pb_locked(&pb, true);
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                autoplay_next,
                ..YouTubePlaybackState::default()
            };
            self.clear_enrichment_for_video_locked(None);
        }
        (was_active, new_stop_rev)
    }

    /// Atomically transition playback to `Idle` and bump `stop_revision` ONLY if `run_if_current`
    /// invokes the commit callback while holding `self.playback`.
    pub fn stop_if_current(
        &self,
        run_if_current: impl FnOnce(&mut dyn FnMut()),
    ) -> Option<YouTubePlaybackState> {
        self.stop_if_revisions_and_current(None, |_, commit| run_if_current(commit))
    }

    #[cfg(test)]
    pub fn set_before_stop_lock_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_stop_lock_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Atomically transition playback to `Idle` and bump `stop_revision` ONLY when `expected_revs`
    /// still matches and `run(revs_match, &mut commit)` invokes `commit()` while holding `self.playback`.
    pub fn stop_if_revisions_and_current(
        &self,
        expected_revs: Option<(u64, u64)>,
        run: impl FnOnce(bool, &mut dyn FnMut()),
    ) -> Option<YouTubePlaybackState> {
        #[cfg(test)]
        if let Some(hook) = self.before_stop_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        let revs_match = expected_revs.is_none_or(|(exp_l, exp_s)| {
            self.launch_revision.load(Ordering::Acquire) == exp_l
                && self.stop_revision.load(Ordering::Acquire) == exp_s
        });
        let mut stopped = None;
        let mut commit = || {
            if !revs_match || stopped.is_some() {
                return;
            }
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                autoplay_next,
                ..YouTubePlaybackState::default()
            };
            self.clear_enrichment_for_video_locked(None);
            self.bump_stop_revision_locked();
            self.control_revision.fetch_add(1, Ordering::AcqRel);
            stopped = Some(pb.clone());
        };
        run(revs_match, &mut commit);
        stopped
    }

    fn stop_with_try_commit_for_revisions(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        allow_pb: impl FnOnce(&YouTubePlaybackState) -> bool,
        try_commit: impl FnOnce(&mut dyn FnMut() -> u64),
    ) -> Option<u64> {
        let mut pb = self.playback.lock().unwrap();
        if self.launch_revision.load(Ordering::Acquire) != expected_launch_rev
            || self.stop_revision.load(Ordering::Acquire) != expected_stop_rev
            || !allow_pb(&pb)
        {
            return None;
        }
        let mut committed = None;
        let mut commit = || -> u64 {
            if let Some(rev) = committed {
                return rev;
            }
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                autoplay_next,
                ..YouTubePlaybackState::default()
            };
            self.clear_enrichment_for_video_locked(None);
            let new_stop_rev = self.bump_stop_revision_locked();
            self.control_revision.fetch_add(1, Ordering::AcqRel);
            committed = Some(new_stop_rev);
            new_stop_rev
        };
        try_commit(&mut commit);
        committed
    }

    /// Atomically transition playback to `Idle` and bump `stop_revision` ONLY when
    /// `(launch_revision, stop_revision)` still matches, service is active (`Playing`/`Paused`),
    /// and `try_commit` invokes its commit callback while holding `self.playback`.
    pub fn stop_if_active_for_revisions(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        try_commit: impl FnOnce(&mut dyn FnMut() -> u64),
    ) -> Option<u64> {
        self.stop_with_try_commit_for_revisions(
            expected_launch_rev,
            expected_stop_rev,
            |pb| matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused),
            try_commit,
        )
    }

    /// Atomically transition playback to `Idle` ONLY when `(launch_revision, stop_revision)` still
    /// matches, service is neither `Idle` nor in an EOS countdown, and `try_commit` invokes its
    /// commit callback while holding `self.playback`.
    pub fn stop_if_revisions_when_inactive(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        try_commit: impl FnOnce(&mut dyn FnMut() -> u64),
    ) -> Option<u64> {
        self.stop_with_try_commit_for_revisions(
            expected_launch_rev,
            expected_stop_rev,
            |pb| pb.status != YouTubeStatus::Idle && pb.eos_countdown_secs.is_none(),
            try_commit,
        )
    }

    /// Generate a fresh YouTube Lounge `screenId` together with its `screenIdSecret`
    /// (`GET /api/lounge/pairing/generate_screen_id?enable_screen_id_secret_generation=true`).
    /// Accepts both the current JSON `{screenId, screenIdSecret}` response and legacy plain-text IDs.
    pub async fn lounge_generate_screen_id_with_secret(
        &self,
    ) -> Result<(String, Option<String>), String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let url = format!(
            "{clean_base}/api/lounge/pairing/generate_screen_id?enable_screen_id_secret_generation=true"
        );
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .send()
            .await
            .map_err(|e| format!("lounge generate_screen_id error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("lounge generate_screen_id HTTP {}", resp.status()));
        }
        let body = read_bounded_text(resp, 4096, "lounge generate_screen_id").await?;
        let trimmed = body.trim();
        if trimmed.starts_with('{') {
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|_| "invalid lounge generate_screen_id JSON".to_string())?;
            let screen_id = val
                .get("screenId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_lounge_token(s))
                .ok_or_else(|| "invalid lounge screenId returned".to_string())?
                .to_string();
            let secret = match val.get("screenIdSecret") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let s = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| is_valid_lounge_screen_id_secret(s))
                        .ok_or_else(|| "invalid lounge screenIdSecret returned".to_string())?;
                    Some(s.to_string())
                }
            };
            return Ok((screen_id, secret));
        }
        if !is_valid_lounge_token(trimmed) {
            return Err("invalid lounge screen_id returned".into());
        }
        Ok((trimmed.to_string(), None))
    }

    /// Generate a fresh YouTube Lounge `screenId`.
    pub async fn lounge_generate_screen_id(&self) -> Result<String, String> {
        self.lounge_generate_screen_id_with_secret()
            .await
            .map(|(screen_id, _)| screen_id)
    }

    /// Fetch or refresh a `loungeToken` for `screen_id`.
    pub async fn lounge_get_lounge_token(
        &self,
        screen_id: &str,
    ) -> Result<(String, Option<u64>), String> {
        let sid = screen_id.trim();
        if !is_valid_lounge_token(sid) {
            return Err("invalid lounge screen_id".into());
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let url = format!("{clean_base}/api/lounge/pairing/get_lounge_token_batch");
        let body = form_encode(&[("screen_ids", sid)]);
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("lounge get_lounge_token error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("lounge get_lounge_token HTTP {}", resp.status()));
        }
        let val = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "lounge get_lounge_token").await?;
        let screens = val
            .get("screens")
            .and_then(Value::as_array)
            .ok_or_else(|| "lounge token response missing screens array".to_string())?;
        let entry = screens
            .iter()
            .find(|s| s.get("screenId").and_then(Value::as_str) == Some(sid))
            .or_else(|| screens.first())
            .ok_or_else(|| "lounge token response empty".to_string())?;
        let token = entry
            .get("loungeToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| is_valid_lounge_token(t))
            .ok_or_else(|| "lounge token response missing loungeToken".to_string())?
            .to_string();
        let expiration = entry.get("expiration").and_then(Value::as_u64);
        Ok((token, expiration))
    }

    /// Snapshot of non-secret YouTube Lounge receiver metadata (never includes `lounge_token`).
    pub fn lounge_public_status(&self) -> YouTubeLoungePublicStatus {
        self.lounge_status.lock().unwrap().clone()
    }

    /// Update non-secret YouTube Lounge receiver metadata published to UI and Companion API.
    pub fn set_lounge_public_status(&self, mut status: YouTubeLoungePublicStatus) {
        status.dial_name = status
            .dial_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        status.screen_id = status
            .screen_id
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_lounge_token(s));
        status.pairing_code = status
            .pairing_code
            .as_deref()
            .and_then(format_lounge_pairing_code);
        status.health = Some(if status.connected {
            status.last_error_status = None;
            status.failure_streak = 0;
            "connected".to_string()
        } else {
            match status.health.as_deref() {
                Some("unavailable") => "unavailable".to_string(),
                _ if status.failure_streak >= 2 => "unavailable".to_string(),
                _ => "connecting".to_string(),
            }
        });
        *self.lounge_status.lock().unwrap() = status;
    }

    /// Request a 12-digit `"Link with TV code"` (`XXX XXX XXX XXX`) for this Lounge screen
    /// via `POST /api/lounge/pairing/get_pairing_code?ctx=pair`.
    pub async fn lounge_get_pairing_code(
        &self,
        screen_id: &str,
        lounge_token: &str,
        screen_name: &str,
    ) -> Result<String, String> {
        self.lounge_get_pairing_code_with_secret(screen_id, lounge_token, screen_name, None)
            .await
    }

    /// Request a 12-digit `"Link with TV code"` including the URL-encoded `screenIdSecret`
    /// required by YouTube Lounge since mid-December 2026.
    pub async fn lounge_get_pairing_code_with_secret(
        &self,
        screen_id: &str,
        lounge_token: &str,
        screen_name: &str,
        screen_id_secret: Option<&str>,
    ) -> Result<String, String> {
        let sid = screen_id.trim();
        let tok = lounge_token.trim();
        if !is_valid_lounge_token(sid) || !is_valid_lounge_token(tok) {
            return Err("invalid lounge screen_id or lounge_token".into());
        }
        let secret = screen_id_secret.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sec) = secret
            && !is_valid_lounge_screen_id_secret(sec)
        {
            return Err("invalid lounge screen_id_secret".into());
        }
        let clean_name = {
            let s = sanitize_text(screen_name.trim(), 64);
            if s.is_empty() {
                "Quack".to_string()
            } else {
                s
            }
        };
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let url = format!("{clean_base}/api/lounge/pairing/get_pairing_code?ctx=pair");
        let mut pairs = vec![
            ("access_type", "permanent"),
            ("app", "lb-v4"),
            ("lounge_token", tok),
            ("screen_id", sid),
            ("screen_name", &clean_name),
        ];
        if let Some(sec) = secret {
            pairs.push(("screenIdSecret", sec));
            pairs.push(("enforce_screen_id_secret_validation", "true"));
        }
        let body = form_encode(&pairs);
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("lounge get_pairing_code error: {}", e.without_url()))?;
        let status = resp.status();
        if !status.is_success() {
            if response_is_invalid_screen_id_secret(resp, "lounge get_pairing_code err").await {
                return Err(format!(
                    "lounge get_pairing_code HTTP {status} (screen_id_secret_invalid)"
                ));
            }
            return Err(format!("lounge get_pairing_code HTTP {status}"));
        }
        let text = read_bounded_text(resp, 4096, "lounge get_pairing_code").await?;
        format_lounge_pairing_code(&text)
            .ok_or_else(|| "invalid lounge pairing_code returned".to_string())
    }

    /// Resolve a mobile DIAL `pairingCode` via `/api/lounge/pairing/get_screen`.
    pub async fn lounge_get_screen_by_pairing_code(
        &self,
        pairing_code: &str,
    ) -> Result<Option<String>, String> {
        let code: String = pairing_code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if code.is_empty() {
            return Ok(None);
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let url = format!("{clean_base}/api/lounge/pairing/get_screen");
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body(form_encode(&[("pairing_code", &code)]))
            .send()
            .await
            .map_err(|e| format!("lounge get_screen error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let val = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "lounge get_screen").await?;
        Ok(val
            .pointer("/screen/screenId")
            .or_else(|| val.get("screenId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_lounge_token(s))
            .map(ToString::to_string))
    }

    /// Open a YouTube Lounge BrowserChannel bind session (`POST /api/lounge/bc/bind`).
    pub async fn lounge_bind_open(
        &self,
        screen_id: &str,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
    ) -> Result<(YouTubeLoungeBindSession, Vec<YouTubeLoungeCommand>), String> {
        self.lounge_bind_open_with_secret(screen_id, lounge_token, device_id, screen_name, None)
            .await
    }

    /// Open a YouTube Lounge BrowserChannel bind session (`POST /api/lounge/bc/bind`), attaching
    /// URL-encoded `screenIdSecret` when available.
    pub async fn lounge_bind_open_with_secret(
        &self,
        screen_id: &str,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        screen_id_secret: Option<&str>,
    ) -> Result<(YouTubeLoungeBindSession, Vec<YouTubeLoungeCommand>), String> {
        let secret = screen_id_secret.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sec) = secret
            && !is_valid_lounge_screen_id_secret(sec)
        {
            return Err("invalid lounge screen_id_secret".into());
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let mut pairs = vec![
            ("device", "LOUNGE_SCREEN"),
            ("id", device_id),
            ("name", screen_name),
            ("mdx-version", "3"),
            ("loungeIdToken", lounge_token),
            ("VER", "8"),
            ("v", "2"),
            ("RID", "1"),
            ("CVER", "1"),
            ("capabilities", "que,mus,dsp"),
            ("t", "1"),
        ];
        if let Some(sec) = secret {
            pairs.push(("screenIdSecret", sec));
            pairs.push(("enforce_screen_id_secret_validation", "true"));
        }
        let query = form_encode(&pairs);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body("count=0")
            .send()
            .await
            .map_err(|e| format!("lounge bc/bind open error: {}", e.without_url()))?;
        let status = resp.status();
        if !status.is_success() {
            if response_is_invalid_screen_id_secret(resp, "lounge bc/bind open err").await {
                return Err(format!(
                    "lounge bc/bind open HTTP {status} (screen_id_secret_invalid)"
                ));
            }
            return Err(format!("lounge bc/bind open HTTP {status}"));
        }
        let _ = screen_id;
        let text = read_bounded_text(resp, MAX_YOUTUBE_JSON_BYTES, "lounge bc/bind open").await?;
        let (max_aid, cmds) = parse_lounge_payload(&text);
        let mut sid = None;
        let mut gsessionid = None;
        for cmd in &cmds {
            match cmd {
                YouTubeLoungeCommand::SessionInit { sid: s } => sid = Some(s.clone()),
                YouTubeLoungeCommand::GSessionId { gsessionid: g } => {
                    gsessionid = Some(g.clone())
                }
                _ => {}
            }
        }
        let sid = sid.ok_or_else(|| "lounge bc/bind open missing SID".to_string())?;
        let gsessionid = gsessionid.unwrap_or_default();
        Ok((
            YouTubeLoungeBindSession {
                sid,
                gsessionid,
                next_aid: max_aid,
                rid: 2,
                ofs: 0,
            },
            cmds,
        ))
    }

    /// Open a persistent chunked `GET /api/lounge/bc/bind` (`TYPE=xmlhttp`) BrowserChannel
    /// stream so incoming mobile commands can be read immediately via [`YouTubeLoungeStream::next_event`].
    ///
    /// WHY: YouTube's Lounge BrowserChannel keeps `GET /api/lounge/bc/bind` open indefinitely and
    /// flushes chunked `<len>\n<json>` frames as mobile commands arrive; waiting for EOF blocks
    /// until timeout and discards every command sent during the window.
    pub async fn lounge_bind_stream_open(
        &self,
        session: &YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        connect_timeout: Duration,
    ) -> Result<LoungeStreamOpen, String> {
        self.lounge_bind_stream_open_with_secret(
            session,
            lounge_token,
            device_id,
            screen_name,
            None,
            connect_timeout,
        )
        .await
    }

    /// Open a persistent chunked `GET /api/lounge/bc/bind` BrowserChannel stream with URL-encoded
    /// `screenIdSecret` when available.
    pub async fn lounge_bind_stream_open_with_secret(
        &self,
        session: &YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        screen_id_secret: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<LoungeStreamOpen, String> {
        let secret = screen_id_secret.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sec) = secret
            && !is_valid_lounge_screen_id_secret(sec)
        {
            return Err("invalid lounge screen_id_secret".into());
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let aid_str = session.next_aid.to_string();
        let mut pairs = vec![
            ("device", "LOUNGE_SCREEN"),
            ("id", device_id),
            ("name", screen_name),
            ("mdx-version", "3"),
            ("loungeIdToken", lounge_token),
            ("VER", "8"),
            ("v", "2"),
            ("RID", "rpc"),
            ("SID", &session.sid),
            ("CI", "0"),
            ("AID", &aid_str),
            ("gsessionid", &session.gsessionid),
            ("TYPE", "xmlhttp"),
            ("t", "1"),
        ];
        if let Some(sec) = secret {
            pairs.push(("screenIdSecret", sec));
            pairs.push(("enforce_screen_id_secret_validation", "true"));
        }
        let query = form_encode(&pairs);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let resp = tokio::time::timeout(
            connect_timeout,
            self.lounge_stream_http
                .get(&url)
                .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
                .send(),
        )
        .await
        .map_err(|_| "lounge bc/bind stream connect timeout".to_string())?
        .map_err(|e| format!("lounge bc/bind stream error: {}", e.without_url()))?;
        let status = resp.status();
        if status.as_u16() == 403 {
            let body_timeout = connect_timeout.min(LOUNGE_ERROR_BODY_TIMEOUT);
            if response_is_invalid_screen_id_secret_with_timeout(
                resp,
                "lounge bc/bind stream err",
                body_timeout,
            )
            .await
            {
                return Ok(LoungeStreamOpen::InvalidScreenIdSecret);
            }
            return Ok(LoungeStreamOpen::SessionExpired(403));
        }
        if matches!(status.as_u16(), 400 | 401 | 404 | 410) {
            return Ok(LoungeStreamOpen::SessionExpired(status.as_u16()));
        }
        if !status.is_success() {
            return Err(format!("lounge bc/bind stream HTTP {status}"));
        }
        Ok(LoungeStreamOpen::Connected(YouTubeLoungeStream {
            resp,
            utf8_pending: Vec::new(),
            text_buf: String::new(),
            eof: false,
        }))
    }

    /// Perform one bounded BrowserChannel long-poll (`GET /api/lounge/bc/bind`), returning
    /// immediately as soon as a complete frame batch arrives or the stream closes.
    pub async fn lounge_bind_poll(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        poll_timeout: Duration,
    ) -> Result<Vec<YouTubeLoungeCommand>, String> {
        let mut stream = match self
            .lounge_bind_stream_open(session, lounge_token, device_id, screen_name, poll_timeout)
            .await?
        {
            LoungeStreamOpen::Connected(s) => s,
            LoungeStreamOpen::InvalidScreenIdSecret => {
                return Err(
                    "lounge bc/bind poll HTTP 403 Forbidden (screen_id_secret_invalid)".to_string(),
                );
            }
            LoungeStreamOpen::SessionExpired(code) => {
                return Err(format!("lounge bc/bind poll HTTP {code}"));
            }
        };
        match stream.next_event(session, poll_timeout).await? {
            LoungeStreamEvent::Commands(cmds) => Ok(cmds),
            LoungeStreamEvent::Ended(_) => Ok(Vec::new()),
        }
    }

    /// Post `nowPlaying` + `onStateChange` acknowledgment back to the mobile YouTube Lounge session.
    pub async fn lounge_post_now_playing(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        state: &YouTubePlaybackState,
    ) -> Result<(), String> {
        self.lounge_post_now_playing_with_list(
            session,
            lounge_token,
            device_id,
            screen_name,
            state,
            None,
        )
        .await
    }

    /// Post `nowPlaying` + `onStateChange` acknowledgment back to the mobile YouTube Lounge
    /// session, preserving the active `listId` and incrementing BrowserChannel `ofs` monotonically.
    pub async fn lounge_post_now_playing_with_list(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        state: &YouTubePlaybackState,
        list_id: Option<&str>,
    ) -> Result<(), String> {
        self.lounge_post_now_playing_state(
            session,
            lounge_token,
            device_id,
            screen_name,
            state,
            list_id,
            false,
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Post `nowPlaying` + `onStateChange` back to the mobile YouTube Lounge session.
    /// When `buffering` is true while `state.status == Playing`, reports Lounge state `3`
    /// (Buffering) so the mobile scrubber waits instead of racing ahead during initial load.
    /// Commits `session.rid` and `session.ofs` ONLY after HTTP 2xx success.
    #[allow(clippy::too_many_arguments)]
    pub async fn lounge_post_now_playing_state(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        state: &YouTubePlaybackState,
        list_id: Option<&str>,
        buffering: bool,
    ) -> Result<(), LoungePostError> {
        self.lounge_post_now_playing_state_with_secret(
            session,
            lounge_token,
            device_id,
            screen_name,
            None,
            state,
            list_id,
            buffering,
        )
        .await
    }

    /// Post `nowPlaying` + `onStateChange` back to the mobile YouTube Lounge session with
    /// URL-encoded `screenIdSecret` when available.
    #[allow(clippy::too_many_arguments)]
    pub async fn lounge_post_now_playing_state_with_secret(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        screen_id_secret: Option<&str>,
        state: &YouTubePlaybackState,
        list_id: Option<&str>,
        buffering: bool,
    ) -> Result<(), LoungePostError> {
        let secret = screen_id_secret.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sec) = secret
            && !is_valid_lounge_screen_id_secret(sec)
        {
            return Err(LoungePostError::Transport(
                "invalid lounge screen_id_secret".into(),
            ));
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let next_rid = session.rid;
        let rid_str = next_rid.to_string();
        let mut pairs = vec![
            ("device", "LOUNGE_SCREEN"),
            ("id", device_id),
            ("name", screen_name),
            ("mdx-version", "3"),
            ("loungeIdToken", lounge_token),
            ("VER", "8"),
            ("v", "2"),
            ("RID", &rid_str),
            ("SID", &session.sid),
            ("gsessionid", &session.gsessionid),
            ("CVER", "1"),
            ("t", "1"),
        ];
        if let Some(sec) = secret {
            pairs.push(("screenIdSecret", sec));
            pairs.push(("enforce_screen_id_secret_validation", "true"));
        }
        let query = form_encode(&pairs);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let mut draft = session.clone();
        let body = build_lounge_now_playing_form(&mut draft, state, list_id, buffering);
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body(body)
            .send()
            .await
            .map_err(|e| LoungePostError::Transport(format!("lounge post state error: {}", e.without_url())))?;
        let status = resp.status();
        if !status.is_success() {
            if response_is_invalid_screen_id_secret(resp, "lounge post state err").await {
                return Err(LoungePostError::InvalidScreenIdSecret);
            }
            return Err(LoungePostError::HttpStatus(status.as_u16()));
        }
        session.rid = next_rid.saturating_add(1);
        session.ofs = draft.ofs;
        Ok(())
    }

    /// Post `onVolumeChanged` back to the mobile YouTube Lounge session so hardware volume
    /// buttons on the casting phone stay enabled and synced with the device speaker.
    /// Commits `session.rid` and `session.ofs` ONLY after HTTP 2xx success.
    pub async fn lounge_post_volume(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        volume: u8,
        muted: bool,
    ) -> Result<(), LoungePostError> {
        self.lounge_post_volume_with_secret(
            session,
            lounge_token,
            device_id,
            screen_name,
            None,
            volume,
            muted,
        )
        .await
    }

    /// Post `onVolumeChanged` back to the mobile YouTube Lounge session with URL-encoded
    /// `screenIdSecret` when available.
    #[allow(clippy::too_many_arguments)]
    pub async fn lounge_post_volume_with_secret(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        screen_id_secret: Option<&str>,
        volume: u8,
        muted: bool,
    ) -> Result<(), LoungePostError> {
        let secret = screen_id_secret.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sec) = secret
            && !is_valid_lounge_screen_id_secret(sec)
        {
            return Err(LoungePostError::Transport(
                "invalid lounge screen_id_secret".into(),
            ));
        }
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let next_rid = session.rid;
        let rid_str = next_rid.to_string();
        let mut pairs = vec![
            ("device", "LOUNGE_SCREEN"),
            ("id", device_id),
            ("name", screen_name),
            ("mdx-version", "3"),
            ("loungeIdToken", lounge_token),
            ("VER", "8"),
            ("v", "2"),
            ("RID", &rid_str),
            ("SID", &session.sid),
            ("gsessionid", &session.gsessionid),
            ("CVER", "1"),
            ("t", "1"),
        ];
        if let Some(sec) = secret {
            pairs.push(("screenIdSecret", sec));
            pairs.push(("enforce_screen_id_secret_validation", "true"));
        }
        let query = form_encode(&pairs);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let mut draft = session.clone();
        let body = build_lounge_volume_form(&mut draft, volume, muted);
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .body(body)
            .send()
            .await
            .map_err(|e| LoungePostError::Transport(format!("lounge post volume error: {}", e.without_url())))?;
        let status = resp.status();
        if !status.is_success() {
            if response_is_invalid_screen_id_secret(resp, "lounge post volume err").await {
                return Err(LoungePostError::InvalidScreenIdSecret);
            }
            return Err(LoungePostError::HttpStatus(status.as_u16()));
        }
        session.rid = next_rid.saturating_add(1);
        session.ofs = draft.ofs;
        Ok(())
    }
}

#[async_trait]
impl crate::music::YouTubeAudioStreamResolver for YouTubeService {
    async fn resolve_audio_stream(
        &self,
        video_id: &str,
    ) -> Result<crate::music::ResolvedAudioStream, String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let ytdlp_bin = (clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL).then_some("yt-dlp");
        let streams = self
            .resolve_media_streams_with_policy_flags(video_id, ytdlp_bin, None, true, true)
            .await?;
        let audio_url = streams
            .audio_url
            .or(streams.muxed_url)
            .ok_or_else(|| format!("no audio stream resolved for YouTube video '{video_id}'"))?;
        Ok(crate::music::ResolvedAudioStream {
            audio_url,
            mime: None,
            duration_secs: streams.duration_secs,
            user_agent: streams.user_agent,
            loudness_gain_milli: streams.loudness_gain_milli,
        })
    }

    async fn resolve_radio_mix(
        &self,
        video_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::music::MusicTrack>, String> {
        let vid = video_id.trim();
        if !is_valid_youtube_video_id(vid) {
            return Err(format!("invalid YouTube video_id '{vid}'"));
        }
        if limit == 0 || self.is_bot_wall_active() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 25);
        let base = web_remix_base_url(&self.innertube_base_url);
        let allow_loopback = reqwest::Url::parse(&base)
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false);
        let url = format!("{base}/youtubei/v1/next?prettyPrint=false");
        let visitor = self.current_visitor_data();
        let mut client_obj = serde_json::json!({
            "clientName": "WEB_REMIX",
            "clientVersion": YOUTUBE_WEB_REMIX_CLIENT_VERSION,
            "hl": "en",
            "gl": "US"
        });
        if let Some(ref vd) = visitor
            && let Some(map) = client_obj.as_object_mut()
        {
            map.insert("visitorData".to_string(), Value::from(vd.as_str()));
        }
        let body = serde_json::json!({
            "context": { "client": client_obj },
            "videoId": vid,
            "playlistId": format!("RDAMVM{vid}"),
            "isAudioOnly": true,
            "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
            "enablePersistentPlaylistPanel": true
        });
        let mut headers = vec![
            ("X-YouTube-Client-Name", YOUTUBE_WEB_REMIX_CLIENT_ID),
            ("X-YouTube-Client-Version", YOUTUBE_WEB_REMIX_CLIENT_VERSION),
            ("Origin", DEFAULT_YOUTUBE_MUSIC_INNERTUBE_BASE_URL),
            ("Referer", "https://music.youtube.com/"),
        ];
        if let Some(ref vd) = visitor {
            headers.push(("X-Goog-Visitor-Id", vd.as_str()));
        }
        let resp = tokio::time::timeout(
            YOUTUBE_WEB_REMIX_TIMEOUT,
            post_json_with_safe_redirects(
                &self.http,
                &url,
                &body,
                "Mozilla/5.0",
                &headers,
                allow_loopback,
                "youtube rdamvm radio next",
            ),
        )
        .await
        .map_err(|_| "youtube radio mix timed out".to_string())??;
        if !resp.status().is_success() {
            return Err(format!("youtube radio mix HTTP {}", resp.status()));
        }
        let val = tokio::time::timeout(
            YOUTUBE_WEB_REMIX_TIMEOUT,
            read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube rdamvm radio next"),
        )
        .await
        .map_err(|_| "youtube radio mix decode timed out".to_string())??;
        self.record_visitor_data_if_needed(
            val.pointer("/responseContext/visitorData")
                .and_then(Value::as_str),
        );
        let mut seen = HashSet::new();
        seen.insert(vid.to_string());
        let mut out = Vec::with_capacity(limit);
        collect_rdamvm_radio_tracks_depth(&val, limit, 0, &mut seen, &mut out);
        if let Some(policy) = self.policy_store()
            && policy.is_kids_mode_active()
        {
            out.retain(|t| policy.is_channel_allowed(t.channel_id.as_deref()));
        }
        tracing::info!(
            event = "yt_radio_mix",
            track_count = out.len() as u64,
            "resolved youtube radio mix"
        );
        Ok(out)
    }
}

pub(crate) struct InnertubePlayerProfile {
    pub(crate) client_name: &'static str,
    pub(crate) client_id: &'static str,
    pub(crate) client_version: &'static str,
    pub(crate) device_make: &'static str,
    pub(crate) device_model: &'static str,
    pub(crate) os_name: &'static str,
    pub(crate) os_version: &'static str,
    pub(crate) android_sdk_version: Option<u32>,
    pub(crate) user_agent: &'static str,
}

const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[
    InnertubePlayerProfile {
        client_name: "VISIONOS",
        client_id: "101",
        client_version: YOUTUBE_VISIONOS_CLIENT_VERSION,
        device_make: "Apple",
        device_model: "RealityDevice17,1",
        os_name: "visionOS",
        os_version: "26.5.23O471",
        android_sdk_version: None,
        user_agent: YOUTUBE_VISIONOS_UA,
    },
    InnertubePlayerProfile {
        client_name: "IOS_PRODUCER",
        client_id: "92",
        client_version: YOUTUBE_IOS_PRODUCER_CLIENT_VERSION,
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        android_sdk_version: None,
        user_agent: YOUTUBE_IOS_PRODUCER_UA,
    },
    InnertubePlayerProfile {
        client_name: "ANDROID_KIDS",
        client_id: "18",
        client_version: YOUTUBE_ANDROID_KIDS_CLIENT_VERSION,
        device_make: "Google",
        device_model: "Pixel 8",
        os_name: "Android",
        os_version: "14",
        android_sdk_version: Some(34),
        user_agent: YOUTUBE_ANDROID_KIDS_UA,
    },
];

/// Caption-only InnerTube profile retained strictly for subtitle fallback when primary
/// streaming profiles omit `captionTracks`. Never included in `INNERTUBE_PLAYER_PROFILES`.
pub(crate) const ANDROID_VR_CAPTION_PROFILE: InnertubePlayerProfile = InnertubePlayerProfile {
    client_name: "ANDROID_VR",
    client_id: "28",
    client_version: YOUTUBE_ANDROID_VR_CLIENT_VERSION,
    device_make: "Oculus",
    device_model: "Quest 3",
    os_name: "Android",
    os_version: "12L",
    android_sdk_version: Some(32),
    user_agent: YOUTUBE_ANDROID_VR_UA,
};

#[derive(Debug)]
enum InnertubePlayerError {
    BotWall(String),
    Other(String),
}

impl InnertubePlayerError {
    fn message(&self) -> &str {
        match self {
            Self::BotWall(msg) | Self::Other(msg) => msg.as_str(),
        }
    }

    fn is_bot_wall(&self) -> bool {
        matches!(self, Self::BotWall(_))
    }
}

fn is_bot_wall_playability(status: &str, reason: &str) -> bool {
    let st = status.trim().to_ascii_uppercase();
    let rs = reason.trim().to_ascii_lowercase();
    rs.contains("not a bot")
        || rs.contains("unusual traffic")
        || rs.contains("automated")
        || (st == "LOGIN_REQUIRED" && rs.contains("confirm"))
}

pub(crate) fn compute_loudness_gain_milli(loudness_db: Option<f64>) -> u16 {
    match loudness_db {
        Some(db) if db.is_finite() && db > 0.0 => {
            let linear = 10_f64.powf(-(db.min(20.0)) / 20.0);
            ((linear * 1000.0).round() as u16).clamp(100, DEFAULT_UNITY_LOUDNESS_GAIN_MILLI)
        }
        _ => DEFAULT_UNITY_LOUDNESS_GAIN_MILLI,
    }
}

#[cfg(test)]
fn parse_innertube_player_streams(
    val: &Value,
    client_name: &str,
    user_agent: &str,
    policy: SsrfPolicy,
) -> Result<ResolvedYouTubeStreams, InnertubePlayerError> {
    parse_innertube_player_streams_with_caption_meta(val, client_name, user_agent, policy)
        .map(|(streams, _)| streams)
}

fn parse_innertube_player_streams_with_caption_meta(
    val: &Value,
    client_name: &str,
    user_agent: &str,
    policy: SsrfPolicy,
) -> Result<(ResolvedYouTubeStreams, HashMap<String, bool>), InnertubePlayerError> {
    let status = val
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status != "OK" {
        let reason = val
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or(status);
        let msg = format!("playabilityStatus={status} ({reason})");
        if is_bot_wall_playability(status, reason) {
            return Err(InnertubePlayerError::BotWall(msg));
        }
        return Err(InnertubePlayerError::Other(msg));
    }

    let title = val
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 160))
        .filter(|s| !s.is_empty());
    let channel_id = val
        .pointer("/videoDetails/channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| crate::youtube_policy::is_valid_channel_id(id))
        .map(ToString::to_string);
    let duration_secs = val
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        });
    let parse_f64 = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    };
    let loudness_db = val
        .pointer("/playerConfig/audioConfig/perceptualLoudnessDb")
        .and_then(parse_f64)
        .or_else(|| {
            val.pointer("/playerConfig/audioConfig/loudnessDb")
                .and_then(parse_f64)
        });
    let loudness_gain_milli = compute_loudness_gain_milli(loudness_db);

    let mut best_video: Option<(i32, u64, String)> = None;
    let mut best_audio: Option<((u8, u8, i32), u64, String)> = None;
    let mut best_opus_audio: Option<((u8, u8), u64, String)> = None;
    if let Some(adaptive) = val
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
    {
        for fmt in adaptive {
            let Some(raw_url) = fmt.get("url").and_then(Value::as_str) else {
                continue;
            };
            if validate_ssrf_url(raw_url, policy).is_err() {
                continue;
            }
            let mime = fmt
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let bitrate = fmt.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
            if mime.starts_with("video/") {
                let height = fmt.get("height").and_then(Value::as_u64).unwrap_or(0);
                let fps = fmt.get("fps").and_then(Value::as_u64).unwrap_or(30);
                let is_h264 = mime.contains("avc1");
                // ThinkSmart View Venus hardware decoder handles H.264 up to 720p30.
                let tier_score = match (is_h264, height <= 720, fps <= 30) {
                    (true, true, true) => 40_000 + height as i32 * 10,
                    (true, true, false) => 30_000 + height as i32 * 10,
                    (true, false, _) => 20_000 - height as i32,
                    (false, true, _) => 10_000 + height as i32 * 10,
                    (false, false, _) => 1_000,
                };
                if best_video
                    .as_ref()
                    .is_none_or(|(s, br, _)| (tier_score, bitrate) > (*s, *br))
                {
                    best_video = Some((tier_score, bitrate, raw_url.to_string()));
                }
            } else if mime.starts_with("audio/") {
                let xtags = fmt
                    .get("xtags")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_drc = fmt.get("isDrc").and_then(Value::as_bool).unwrap_or(false)
                    || xtags.contains("drc=1");
                let audio_track = fmt.get("audioTrack");
                let is_default = audio_track
                    .and_then(|t| t.get("audioIsDefault"))
                    .and_then(Value::as_bool);
                let display_name = audio_track
                    .and_then(|t| t.get("displayName"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_dubbed = display_name.contains("dubbed")
                    || xtags.contains("acont=dubbed")
                    || xtags.contains("dubbed");
                let is_original = !is_dubbed
                    && (display_name.contains("original") || xtags.contains("acont=original"));
                let track_rank: u8 = if is_dubbed {
                    0
                } else if is_original {
                    3
                } else if audio_track.is_none() || is_default == Some(true) {
                    2
                } else {
                    1
                };
                let non_drc_rank: u8 = if is_drc { 0 } else { 1 };
                let is_aac = mime.contains("audio/mp4") || mime.contains("mp4a");
                let codec_score = if is_aac { 20_000 } else { 10_000 };
                let score = (track_rank, non_drc_rank, codec_score);
                if best_audio
                    .as_ref()
                    .is_none_or(|(s, br, _)| (score, bitrate) > (*s, *br))
                {
                    best_audio = Some((score, bitrate, raw_url.to_string()));
                }
                let is_opus_container = mime.contains("opus")
                    || mime.contains("audio/webm")
                    || mime.contains("audio/ogg");
                if is_opus_container {
                    let opus_score = (track_rank, non_drc_rank);
                    if best_opus_audio
                        .as_ref()
                        .is_none_or(|(s, br, _)| (opus_score, bitrate) > (*s, *br))
                    {
                        best_opus_audio = Some((opus_score, bitrate, raw_url.to_string()));
                    }
                }
            }
        }
    }

    let mut best_muxed: Option<(i32, u64, String)> = None;
    if let Some(formats) = val.pointer("/streamingData/formats").and_then(Value::as_array) {
        for fmt in formats {
            let Some(raw_url) = fmt.get("url").and_then(Value::as_str) else {
                continue;
            };
            if validate_ssrf_url(raw_url, policy).is_err() {
                continue;
            }
            let mime = fmt
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let height = fmt.get("height").and_then(Value::as_u64).unwrap_or(0);
            let bitrate = fmt.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
            let is_mp4 = mime.contains("video/mp4");
            let score = if is_mp4 && height <= 720 {
                20_000 + height as i32 * 10
            } else if height <= 720 {
                10_000 + height as i32 * 10
            } else {
                5_000
            };
            if best_muxed
                .as_ref()
                .is_none_or(|(s, br, _)| (score, bitrate) > (*s, *br))
            {
                best_muxed = Some((score, bitrate, raw_url.to_string()));
            }
        }
    }

    let hls_fallback = if best_video.is_none() && best_audio.is_none() && best_muxed.is_none() {
        val.pointer("/streamingData/hlsManifestUrl")
            .and_then(Value::as_str)
            .filter(|u| validate_ssrf_url(u, policy).is_ok())
            .map(ToString::to_string)
    } else {
        None
    };

    let short_description = crate::youtube_enrichment::extract_player_short_description(val);
    let (caption_tracks, translatable) =
        crate::youtube_enrichment::extract_player_caption_tracks(val, policy);

    Ok((
        ResolvedYouTubeStreams {
            video_url: best_video.map(|(_, _, u)| u),
            audio_url: best_audio.map(|(_, _, u)| u),
            opus_audio_url: best_opus_audio.map(|(_, _, u)| u),
            muxed_url: best_muxed.map(|(_, _, u)| u).or(hls_fallback),
            duration_secs,
            title,
            channel_id,
            user_agent: Some(user_agent.to_string()),
            client_name: Some(client_name.to_string()),
            loudness_gain_milli,
            short_description,
            caption_tracks,
        },
        translatable,
    ))
}

fn web_remix_base_url(innertube_base_url: &str) -> String {
    let clean = innertube_base_url.trim().trim_end_matches('/');
    if clean.is_empty() || clean == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL {
        DEFAULT_YOUTUBE_MUSIC_INNERTUBE_BASE_URL.to_string()
    } else {
        clean.to_string()
    }
}

fn is_valid_browse_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= 96
        && !has_forbidden_control_chars(s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn extract_browse_page_type(run: &Value) -> Option<&str> {
    run.pointer(
        "/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
    )
    .and_then(Value::as_str)
}

fn extract_browse_id(obj: &Value) -> Option<&str> {
    obj.pointer("/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .filter(|id| is_valid_browse_id(id))
}

fn is_music_subtitle_noise(seg: &str) -> bool {
    let lower = seg.trim().to_lowercase();
    matches!(
        lower.as_str(),
        "" | "•"
            | "·"
            | "|"
            | "&"
            | ","
            | "song"
            | "video"
            | "album"
            | "single"
            | "ep"
            | "artist"
            | "שיר"
            | "סרטון"
            | "אלבום"
            | "песня"
            | "видео"
            | "альбом"
    ) || lower.ends_with(" plays")
        || lower.ends_with(" views")
        || lower.ends_with(" subscribers")
        || lower.ends_with(" monthly audience")
        || (lower.len() == 4 && lower.bytes().all(|b| b.is_ascii_digit()))
}

struct ParsedWebRemixSubtitle {
    artist: Option<String>,
    artist_channel_id: Option<String>,
    single_artist_page: bool,
    album: Option<String>,
    duration_secs: Option<u64>,
    album_browse_id: Option<String>,
    is_song_label: bool,
}

fn is_song_label(text: &str) -> bool {
    text.eq_ignore_ascii_case("song") || matches!(text.to_lowercase().as_str(), "שיר" | "песня")
}

fn parse_web_remix_subtitle(val: Option<&Value>) -> ParsedWebRemixSubtitle {
    let mut out = ParsedWebRemixSubtitle {
        artist: None,
        artist_channel_id: None,
        single_artist_page: false,
        album: None,
        duration_secs: None,
        album_browse_id: None,
        is_song_label: false,
    };
    let Some(val) = val else {
        return out;
    };
    let mut artists: Vec<String> = Vec::new();
    let mut artist_run_count: usize = 0;
    let mut saw_extra_channel_browse = false;
    let mut fallback_segments: Vec<String> = Vec::new();
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        for run in runs {
            let text = run.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() || matches!(text, "•" | "·" | "|" | "&" | ",") {
                continue;
            }
            if is_song_label(text) && extract_browse_id(run).is_none() {
                out.is_song_label = true;
                continue;
            }
            if let Some(secs) = parse_duration_hms_or_ms(text) {
                out.duration_secs = Some(secs);
                continue;
            }
            match extract_browse_page_type(run) {
                Some("MUSIC_PAGE_TYPE_ARTIST") | Some("MUSIC_PAGE_TYPE_USER_CHANNEL") => {
                    let clean = sanitize_text(text, 96);
                    artist_run_count += 1;
                    // A loose channel link, a user upload, or a second billed
                    // artist cannot prove equivalence of two artist spellings.
                    out.single_artist_page = artist_run_count == 1
                        && !saw_extra_channel_browse
                        && out.artist_channel_id.is_none()
                        && !clean.is_empty()
                        && extract_browse_page_type(run) == Some("MUSIC_PAGE_TYPE_ARTIST")
                        && extract_browse_id(run).is_some_and(|id| {
                            id.starts_with("UC") && crate::youtube_policy::is_valid_channel_id(id)
                        });
                    if !clean.is_empty()
                        && !artists
                            .iter()
                            .any(|existing| existing.to_lowercase() == clean.to_lowercase())
                    {
                        artists.push(clean);
                    }
                    if out.artist_channel_id.is_none()
                        && let Some(bid) = extract_browse_id(run)
                        && crate::youtube_policy::is_valid_channel_id(bid)
                    {
                        out.artist_channel_id = Some(bid.to_string());
                    }
                    continue;
                }
                Some("MUSIC_PAGE_TYPE_ALBUM") => {
                    let clean = sanitize_text(text, 128);
                    if !clean.is_empty() && out.album.is_none() {
                        out.album = Some(clean);
                    }
                    if out.album_browse_id.is_none() {
                        out.album_browse_id = extract_browse_id(run).map(ToString::to_string);
                    }
                    continue;
                }
                _ => {
                    if let Some(bid) = extract_browse_id(run) {
                        if bid.starts_with("UC") {
                            saw_extra_channel_browse = true;
                            out.single_artist_page = false;
                        }
                        if out.album_browse_id.is_none() && bid.starts_with("MPREb_") {
                            out.album_browse_id = Some(bid.to_string());
                        } else if out.artist_channel_id.is_none()
                            && bid.starts_with("UC")
                            && crate::youtube_policy::is_valid_channel_id(bid)
                        {
                            out.artist_channel_id = Some(bid.to_string());
                        }
                    }
                }
            }
            if !is_music_subtitle_noise(text) {
                fallback_segments.push(text.to_string());
            }
        }
        if !artists.is_empty() {
            if artists.len() > 1 {
                out.single_artist_page = false;
            }
            let joined = if artists.len() == 1 {
                artists.remove(0)
            } else {
                sanitize_text(&artists.join(" & "), 160)
            };
            if !joined.is_empty() {
                out.artist = Some(joined);
            }
        }
    } else {
        let joined = extract_innertube_text(Some(val));
        for part in joined.split(['•', '·', '|']) {
            let text = part.trim();
            if text.is_empty() {
                continue;
            }
            if is_song_label(text) {
                out.is_song_label = true;
                continue;
            }
            if let Some(secs) = parse_duration_hms_or_ms(text) {
                out.duration_secs = Some(secs);
                continue;
            }
            if !is_music_subtitle_noise(text) {
                fallback_segments.push(text.to_string());
            }
        }
    }
    for seg in fallback_segments {
        if out.artist.is_none() {
            let clean = sanitize_text(&seg, 96);
            if !clean.is_empty() {
                out.artist = Some(clean);
            }
        } else if out.album.is_none() {
            let clean = sanitize_text(&seg, 128);
            if !clean.is_empty() {
                out.album = Some(clean);
            }
        }
    }
    out
}

fn pick_music_renderer_thumbnail(obj: &Value) -> Option<String> {
    let thumbs = obj
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .or_else(|| obj.pointer("/thumbnail/croppedSquareThumbnailRenderer/thumbnail/thumbnails"))
        .or_else(|| obj.pointer("/thumbnail/thumbnails"))
        .and_then(Value::as_array)?;
    pick_innertube_thumbnail_from_array(thumbs)
}

fn extract_watch_endpoint_video_and_type(obj: &Value) -> Option<(String, Option<String>)> {
    let watch = obj
        .pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint")
        .or_else(|| obj.pointer("/onTap/watchEndpoint"))
        .or_else(|| obj.pointer("/navigationEndpoint/watchEndpoint"));
    if let Some(w) = watch
        && let Some(vid) = w
            .get("videoId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| is_valid_youtube_video_id(v))
    {
        let mv_type = w
            .pointer("/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        return Some((vid.to_string(), mv_type));
    }
    let playlist_id = obj
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| is_valid_youtube_video_id(v));
    if let Some(runs) = obj
        .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .or_else(|| obj.pointer("/title/runs"))
        .and_then(Value::as_array)
    {
        for run in runs {
            if let Some(w) = run.pointer("/navigationEndpoint/watchEndpoint")
                && let Some(vid) = w
                    .get("videoId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| is_valid_youtube_video_id(v))
                    .filter(|v| playlist_id.is_none_or(|id| id == *v))
            {
                let mv_type = w
                    .pointer(
                        "/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType",
                    )
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                return Some((vid.to_string(), mv_type));
            }
        }
    }
    playlist_id.map(|id| (id.to_owned(), None))
}

fn studio_recording(mv_type: Option<&str>, labeled_song: bool) -> bool {
    // Explicit video metadata wins over translated or misleading text labels.
    mv_type.map_or(labeled_song, |kind| kind == "MUSIC_VIDEO_TYPE_ATV")
}

#[derive(Debug, Clone)]
struct WebRemixCandidate {
    track: crate::music::MusicTrack,
    is_atv: bool,
    single_artist_page: bool,
    from_album_browse: bool,
    order: usize,
}

#[derive(Debug, Clone)]
struct WebRemixAlbumHint {
    browse_id: String,
    title: String,
    artist: String,
    from_song_link: bool,
    source_video_id: Option<String>,
}

fn parse_web_remix_list_item(
    obj: &Value,
    default_artist: Option<&str>,
    default_album: Option<&str>,
    default_cover: Option<&str>,
    from_album_browse: bool,
    order: usize,
    album_hints: &mut Vec<WebRemixAlbumHint>,
) -> Option<WebRemixCandidate> {
    let title_val = obj.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text");
    let title = sanitize_text(extract_innertube_text(title_val).trim(), 160);
    if title.is_empty() {
        return None;
    }
    let subtitle_val =
        obj.pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text");
    let parsed_sub = parse_web_remix_subtitle(subtitle_val);

    // Album search row without a direct videoId: record as an album browse candidate.
    let Some((video_id, mv_type)) = extract_watch_endpoint_video_and_type(obj) else {
        if let Some(bid) = extract_browse_id(obj)
            && (bid.starts_with("MPREb_")
                || extract_browse_page_type(obj) == Some("MUSIC_PAGE_TYPE_ALBUM"))
        {
            album_hints.push(WebRemixAlbumHint {
                browse_id: bid.to_string(),
                title,
                artist: parsed_sub.artist.unwrap_or_default(),
                from_song_link: false,
                source_video_id: None,
            });
        }
        return None;
    };

    let fixed_dur = obj
        .pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text")
        .map(|v| extract_innertube_text(Some(v)))
        .and_then(|s| parse_duration_hms_or_ms(&s));
    let length_dur = obj
        .get("lengthText")
        .map(|v| extract_innertube_text(Some(v)))
        .and_then(|s| parse_duration_hms_or_ms(&s));
    let duration_secs = fixed_dur.or(parsed_sub.duration_secs).or(length_dur);

    let artist = parsed_sub
        .artist
        .or_else(|| default_artist.map(|s| sanitize_text(s.trim(), 96)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "YouTube Music".to_string());
    let album = parsed_sub
        .album
        .or_else(|| default_album.map(|s| sanitize_text(s.trim(), 128)))
        .filter(|s| !s.is_empty());
    if let Some(ref bid) = parsed_sub.album_browse_id {
        album_hints.push(WebRemixAlbumHint {
            browse_id: bid.clone(),
            title: album.clone().unwrap_or_else(|| title.clone()),
            artist: artist.clone(),
            from_song_link: true,
            source_video_id: Some(video_id.clone()),
        });
    }
    let cover_url = pick_music_renderer_thumbnail(obj)
        .or_else(|| default_cover.map(ToString::to_string))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    let is_atv = studio_recording(
        mv_type.as_deref(),
        from_album_browse || parsed_sub.is_song_label,
    );

    Some(WebRemixCandidate {
        track: crate::music::MusicTrack {
            track_id: video_id.clone(),
            provider_id: "youtube_music".into(),
            provider_kind: crate::music::MusicProviderKind::YouTubeMusic,
            title,
            artist,
            channel_id: parsed_sub.artist_channel_id,
            album,
            duration_ms: duration_secs
                .filter(|&s| s > 0)
                .map(|s| s.saturating_mul(1000)),
            cover_url: Some(cover_url),
            play_uri: format!("https://music.youtube.com/watch?v={video_id}"),
        },
        is_atv,
        single_artist_page: parsed_sub.single_artist_page,
        from_album_browse,
        order,
    })
}

fn parse_web_remix_card_shelf(
    obj: &Value,
    order: usize,
    album_hints: &mut Vec<WebRemixAlbumHint>,
) -> Option<WebRemixCandidate> {
    let title = sanitize_text(extract_innertube_text(obj.get("title")).trim(), 160);
    if title.is_empty() {
        return None;
    }
    let parsed_sub = parse_web_remix_subtitle(obj.get("subtitle"));
    let Some((video_id, mv_type)) = extract_watch_endpoint_video_and_type(obj) else {
        if let Some(runs) = obj.pointer("/title/runs").and_then(Value::as_array) {
            for run in runs {
                if let Some(bid) = extract_browse_id(run)
                    && (bid.starts_with("MPREb_")
                        || extract_browse_page_type(run) == Some("MUSIC_PAGE_TYPE_ALBUM"))
                {
                    album_hints.push(WebRemixAlbumHint {
                        browse_id: bid.to_string(),
                        title: title.clone(),
                        artist: parsed_sub.artist.clone().unwrap_or_default(),
                        from_song_link: false,
                        source_video_id: None,
                    });
                }
            }
        }
        return None;
    };
    let artist = parsed_sub
        .artist
        .unwrap_or_else(|| "YouTube Music".to_string());
    if let Some(ref bid) = parsed_sub.album_browse_id {
        album_hints.push(WebRemixAlbumHint {
            browse_id: bid.clone(),
            title: parsed_sub.album.clone().unwrap_or_else(|| title.clone()),
            artist: artist.clone(),
            from_song_link: true,
            source_video_id: Some(video_id.clone()),
        });
    }
    let cover_url = pick_music_renderer_thumbnail(obj)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    let is_atv = studio_recording(mv_type.as_deref(), parsed_sub.is_song_label);
    Some(WebRemixCandidate {
        track: crate::music::MusicTrack {
            track_id: video_id.clone(),
            provider_id: "youtube_music".into(),
            provider_kind: crate::music::MusicProviderKind::YouTubeMusic,
            title,
            artist,
            channel_id: parsed_sub.artist_channel_id,
            album: parsed_sub.album,
            duration_ms: parsed_sub
                .duration_secs
                .filter(|&s| s > 0)
                .map(|s| s.saturating_mul(1000)),
            cover_url: Some(cover_url),
            play_uri: format!("https://music.youtube.com/watch?v={video_id}"),
        },
        is_atv,
        single_artist_page: parsed_sub.single_artist_page,
        from_album_browse: false,
        order,
    })
}

fn collect_web_remix_search_candidates_depth(
    val: &Value,
    depth: usize,
    candidates: &mut Vec<WebRemixCandidate>,
    album_hints: &mut Vec<WebRemixAlbumHint>,
) {
    if depth >= MAX_INNERTUBE_JSON_DEPTH || candidates.len() >= 48 {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(card) = map.get("musicCardShelfRenderer") {
                let order = candidates.len();
                if let Some(c) = parse_web_remix_card_shelf(card, order, album_hints) {
                    candidates.push(c);
                }
            }
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                let order = candidates.len();
                if let Some(c) = parse_web_remix_list_item(
                    item,
                    None,
                    None,
                    None,
                    false,
                    order,
                    album_hints,
                ) {
                    candidates.push(c);
                }
                return;
            }
            for v in map.values() {
                if candidates.len() >= 48 {
                    break;
                }
                collect_web_remix_search_candidates_depth(v, depth + 1, candidates, album_hints);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                if candidates.len() >= 48 {
                    break;
                }
                collect_web_remix_search_candidates_depth(v, depth + 1, candidates, album_hints);
            }
        }
        _ => {}
    }
}

fn extract_web_remix_album_header(
    val: &Value,
    depth: usize,
) -> Option<(String, Option<String>, Option<String>)> {
    if depth >= MAX_INNERTUBE_JSON_DEPTH {
        return None;
    }
    match val {
        Value::Object(map) => {
            if let Some(hdr) = map
                .get("musicResponsiveHeaderRenderer")
                .or_else(|| map.get("musicDetailHeaderRenderer"))
            {
                let album_title =
                    sanitize_text(extract_innertube_text(hdr.get("title")).trim(), 128);
                if !album_title.is_empty() {
                    let artist = hdr
                        .get("straplineTextOne")
                        .and_then(|v| {
                            let s = sanitize_text(extract_innertube_text(Some(v)).trim(), 96);
                            (!s.is_empty()).then_some(s)
                        })
                        .or_else(|| parse_web_remix_subtitle(hdr.get("subtitle")).artist);
                    let cover = pick_music_renderer_thumbnail(hdr);
                    return Some((album_title, artist, cover));
                }
            }
            for v in map.values() {
                if let Some(found) = extract_web_remix_album_header(v, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = extract_web_remix_album_header(v, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_web_remix_album_tracks_depth(
    val: &Value,
    depth: usize,
    album_title: Option<&str>,
    album_artist: Option<&str>,
    album_cover: Option<&str>,
    out: &mut Vec<WebRemixCandidate>,
) {
    if depth >= MAX_INNERTUBE_JSON_DEPTH || out.len() >= 32 {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                let mut ignored_hints = Vec::new();
                let order = out.len();
                if let Some(c) = parse_web_remix_list_item(
                    item,
                    album_artist,
                    album_title,
                    album_cover,
                    true,
                    order,
                    &mut ignored_hints,
                ) {
                    out.push(c);
                }
                return;
            }
            for v in map.values() {
                if out.len() >= 32 {
                    break;
                }
                collect_web_remix_album_tracks_depth(
                    v,
                    depth + 1,
                    album_title,
                    album_artist,
                    album_cover,
                    out,
                );
            }
        }
        Value::Array(arr) => {
            for v in arr {
                if out.len() >= 32 {
                    break;
                }
                collect_web_remix_album_tracks_depth(
                    v,
                    depth + 1,
                    album_title,
                    album_artist,
                    album_cover,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn tokenize_music_query(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|s| s.chars().count() >= 2)
        .collect()
}

fn is_non_studio_variant_title(title_lower: &str, query_lower: &str) -> bool {
    const MARKERS: &[&str] = &[
        "karaoke",
        "nightcore",
        "8d audio",
        "sped up",
        "slowed",
        "reaction",
        "lyric video",
        "official music video",
        "official video",
        "(live)",
        "[live]",
        "live at ",
        "live from ",
        "cover",
    ];
    MARKERS
        .iter()
        .any(|m| title_lower.contains(m) && !query_lower.contains(m))
}

fn web_remix_candidate_rank_key(
    cand: &WebRemixCandidate,
    songs_only: bool,
    query_lower: &str,
    query_tokens: &[String],
) -> (u8, i32, std::cmp::Reverse<usize>) {
    // Songs-index responses contain only direct ATV studio tracks already ranked
    // by YouTube Music's own popularity/relevance order. Preserve that order so
    // exact-substring obscure covers never displace canonical Rank #0 recordings.
    if songs_only {
        return (4, 0, std::cmp::Reverse(cand.order));
    }
    let title_lower = cand.track.title.to_lowercase();
    let variant = is_non_studio_variant_title(&title_lower, query_lower);
    if !cand.from_album_browse {
        let tier = if variant {
            1
        } else if cand.is_atv {
            4
        } else {
            2
        };
        return (tier, i32::from(cand.is_atv), std::cmp::Reverse(cand.order));
    }
    let artist_lower = cand.track.artist.to_lowercase();
    let album_lower = cand
        .track
        .album
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let hay = format!("{title_lower} {artist_lower} {album_lower}");
    let overlap = query_tokens
        .iter()
        .filter(|tok| hay.contains(tok.as_str()))
        .count() as i32;
    let tier = if variant {
        1
    } else if cand.is_atv && overlap > 0 {
        // Fallback album-browse studio tracks can rescue OMV-only or live-only
        // direct results, but never outrank direct ATV search hits (tier 4).
        3
    } else {
        0
    };
    (tier, overlap, std::cmp::Reverse(cand.order))
}

pub(crate) enum MusicSearch<'a> {
    General(&'a str),
    Songs(&'a str),
}

// WEB_REMIX localizes performer credits. Request the spelling the user
// supplied instead of guessing whether two names are transliterations.
fn music_metadata_language(query: &str) -> &'static str {
    let credit = crate::music::requested_pair(query).map_or(query, |(_, _, artist)| artist);
    match crate::classify_transcript_script(&crate::music::requested_artist_name(credit).join(" ")) {
        crate::TranscriptClass::He => "he",
        crate::TranscriptClass::Ru => "ru",
        _ => "en",
    }
}

/// Some official recordings use Latin credits even in a localized response.
/// Borrow a localized spelling only within this result set, for a unique
/// artist page. The title, edition, track and policy identifiers never change.
fn localize_song_credit(rows: &mut [WebRemixCandidate], credit: &str) -> usize {
    use crate::TranscriptClass::{En, He, Ru};
    let key = crate::music::requested_artist_name(credit);
    let requested = crate::classify_transcript_script(&key.join(" "));
    if !matches!(requested, En | He | Ru) {
        return 0;
    }
    let mut matches = rows.iter().filter(|row| {
        row.single_artist_page
            && crate::music::unqualified_artist_name(&row.track.artist).as_ref() == Some(&key)
    });
    let Some(first) = matches.next() else {
        return 0;
    };
    let Some(channel) = first.track.channel_id.clone() else {
        return 0;
    };
    if matches.any(|row| row.track.channel_id.as_ref() != Some(&channel)) {
        return 0;
    }
    let label = first.track.artist.clone();
    let mut relabelled = 0;
    for row in rows {
        if row.single_artist_page
            && row.track.channel_id.as_ref() == Some(&channel)
            && let Some(name) = crate::music::unqualified_artist_name(&row.track.artist)
            && let script @ (En | He | Ru) = crate::classify_transcript_script(&name.join(" "))
            && script != requested
        {
            row.track.artist.clone_from(&label);
            relabelled += 1;
        }
    }
    relabelled
}

fn localize_separatorless_song_credit(rows: &mut [WebRemixCandidate], original: &str) {
    use crate::TranscriptClass::{En, He, Ru};

    // A literal title can cover the entire query. Never turn it into a weaker
    // result by inventing a title/artist boundary before strict selection.
    let tracks = rows.iter().map(|row| row.track.clone()).collect();
    if crate::music::select_catalog_recording_quiet(original, tracks).is_some() {
        return;
    }
    let query = crate::music::song_query_words(original);
    if query.len() < 3 {
        return;
    }

    // A sibling recording (even a live version) can prove only the spelling.
    // Different scripts ensure the witness and the target are separate rows.
    let artists: Vec<_> = rows
        .iter()
        .filter(|row| row.single_artist_page)
        .filter_map(|row| {
            let page = row.track.channel_id.as_deref()?;
            let name = crate::music::unqualified_artist_name(&row.track.artist)?;
            let script = crate::classify_transcript_script(&name.join(" "));
            matches!(script, En | He | Ru).then_some((&row.track, page, name, script))
        })
        .collect();
    let mut inferred = None;
    for (track, page, _, script) in &artists {
        let (clean, _) = crate::lyrics::clean_youtube_track_metadata(&track.title, &track.artist);
        let title = crate::music::title_words(&clean);
        if title.is_empty() || title.len() >= query.len() {
            continue;
        }
        for credit in [
            query.strip_prefix(&title[..]),
            query.strip_suffix(&title[..]),
        ]
        .into_iter()
        .flatten()
        {
            if !artists.iter().any(|(_, other_page, name, other_script)| {
                page == other_page && script != other_script && name.as_slice() == credit
            }) {
                continue;
            }
            let pair = (credit, *page);
            if inferred.is_some_and(|other| other != pair) {
                return;
            }
            inferred = Some(pair);
        }
    }
    if let Some((credit, _)) = inferred {
        // Check uniqueness across the entire response, including pages without a title hit.
        let relabelled_count = localize_song_credit(rows, &credit.join(" "));
        if relabelled_count > 0 {
            log::info!(event = "music_artist_page_localized", mode = "separatorless",
                relabelled_count = relabelled_count; "Localized a verified song credit");
        }
    }
}

pub(crate) async fn query_web_remix_studio_tracks(
    client: &reqwest::Client,
    innertube_base_url: &str,
    visitor_data: Option<&str>,
    query: MusicSearch<'_>,
    limit: usize,
) -> Result<(Vec<crate::music::MusicTrack>, Option<String>), String> {
    let (original, songs_only) = match query {
        MusicSearch::General(text) => (text.trim(), false),
        MusicSearch::Songs(text) => (text.trim(), true),
    };
    let requested = crate::music::requested_pair(original);
    let terms = requested
        .filter(|_| songs_only)
        .map(|(title, _, artist)| format!("{title} {artist}"));
    let q = terms.as_deref().unwrap_or(original);
    if q.is_empty() {
        return Ok((Vec::new(), None));
    }
    let limit = limit.clamp(1, 20);
    let base = web_remix_base_url(innertube_base_url);
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err("YouTube WEB_REMIX base_url must start with http:// or https://".into());
    }
    let allow_loopback = reqwest::Url::parse(&base)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    let deadline = Instant::now() + YOUTUBE_WEB_REMIX_TIMEOUT;

    let mut client_obj = serde_json::json!({
        "clientName": "WEB_REMIX",
        "clientVersion": YOUTUBE_WEB_REMIX_CLIENT_VERSION,
        "hl": music_metadata_language(original),
        "gl": "US"
    });
    if let Some(vd) = visitor_data.filter(|v| is_valid_visitor_data(v))
        && let Some(map) = client_obj.as_object_mut()
    {
        map.insert("visitorData".to_string(), Value::from(vd));
    }
    let context = serde_json::json!({ "client": client_obj });
    let mut headers = vec![
        ("X-YouTube-Client-Name", YOUTUBE_WEB_REMIX_CLIENT_ID),
        ("X-YouTube-Client-Version", YOUTUBE_WEB_REMIX_CLIENT_VERSION),
        ("Origin", DEFAULT_YOUTUBE_MUSIC_INNERTUBE_BASE_URL),
        ("Referer", "https://music.youtube.com/"),
    ];
    if let Some(vd) = visitor_data.filter(|v| is_valid_visitor_data(v)) {
        headers.push(("X-Goog-Visitor-Id", vd));
    }

    let search_url = format!("{base}/youtubei/v1/search?prettyPrint=false");
    let mut search_body = serde_json::json!({
        "context": context,
        "query": q
    });
    if songs_only {
        // WEB_REMIX search filter for songs. A changed or ignored filter
        // must still pass the response type and recording checks below.
        search_body["params"] = Value::from("EgWKAQIIAWoMEA4QChADEAQQCRAF");
    }
    let resp = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        post_json_with_safe_redirects(
            client,
            &search_url,
            &search_body,
            "Mozilla/5.0",
            &headers,
            allow_loopback,
            "youtube web_remix search",
        ),
    )
    .await
    .map_err(|_| "youtube web_remix search timed out".to_string())??;
    if !resp.status().is_success() {
        return Err(format!("youtube web_remix search HTTP {}", resp.status()));
    }
    let val = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube web_remix search"),
    )
    .await
    .map_err(|_| "youtube web_remix search decode timed out".to_string())??;
    let extracted_visitor = val
        .pointer("/responseContext/visitorData")
        .and_then(Value::as_str)
        .filter(|v| is_valid_visitor_data(v))
        .map(ToString::to_string);

    let mut candidates = Vec::new();
    let mut album_hints = Vec::new();
    collect_web_remix_search_candidates_depth(&val, 0, &mut candidates, &mut album_hints);
    if songs_only {
        candidates.retain(|item| item.is_atv);
        album_hints.clear(); // One search only. No further album fetch.
    }
    if candidates.is_empty() && album_hints.is_empty() {
        return Ok((Vec::new(), extracted_visitor));
    }

    let query_lower = q.to_lowercase();
    let query_tokens = tokenize_music_query(q);

    // Skip fallback `/youtubei/v1/browse` when a direct studio (`is_atv`) song
    // already satisfies catalog selection and either already has duration or
    // only unrelated album-shelf cards exist (live WEB_REMIX general Song rows
    // omit duration/album). Keep `from_song_link` enrichment when the matched
    // direct song links to its own album without duration.
    let direct_atv_match = if album_hints.is_empty() {
        None
    } else {
        let mut direct_atv: Vec<WebRemixCandidate> = candidates
            .iter()
            .filter(|cand| {
                cand.is_atv
                    && !cand.track.artist.is_empty()
                    && cand.track.artist != "YouTube Music"
            })
            .cloned()
            .collect();
        if direct_atv.is_empty() {
            None
        } else {
            if let Some((_, _, artist)) = requested {
                localize_song_credit(&mut direct_atv, artist);
            }
            let direct_tracks: Vec<crate::music::MusicTrack> =
                direct_atv.into_iter().map(|c| c.track).collect();
            crate::music::select_catalog_recording_quiet(original, direct_tracks)
        }
    };
    let matched_song_id = direct_atv_match
        .as_ref()
        .filter(|hit| hit.duration_ms.is_none())
        .map(|hit| hit.track_id.as_str());
    let skip_album_browse = direct_atv_match.as_ref().is_some_and(|hit| {
        hit.duration_ms.is_some()
            || !album_hints.iter().any(|hint| {
                hint.from_song_link
                    && hint.source_video_id.as_deref() == Some(hit.track_id.as_str())
            })
    });

    // Choose the best matching album browseId only as fallback (or to enrich a
    // matched direct song via its own `from_song_link` album).
    let best_album_id = (!skip_album_browse)
        .then(|| {
            album_hints
                .iter()
                .filter(|hint| {
                    matched_song_id.is_none_or(|vid| {
                        hint.from_song_link && hint.source_video_id.as_deref() == Some(vid)
                    })
                })
                .filter_map(|hint| {
                    let hay = format!("{} {}", hint.title.to_lowercase(), hint.artist.to_lowercase());
                    let overlap = query_tokens
                        .iter()
                        .filter(|tok| hay.contains(tok.as_str()))
                        .count() as i32;
                    let score = overlap * 100 + if hint.from_song_link { 60 } else { 30 };
                    (overlap > 0 || hint.from_song_link).then_some((score, hint.browse_id.as_str()))
                })
                .max_by_key(|(score, _)| *score)
                .map(|(_, bid)| bid.to_string())
        })
        .flatten();

    let remaining = deadline.saturating_duration_since(Instant::now());
    if let Some(browse_id) = best_album_id
        && remaining >= Duration::from_millis(500)
    {
        let browse_url = format!("{base}/youtubei/v1/browse?prettyPrint=false");
        let browse_body = serde_json::json!({
            "context": context,
            "browseId": browse_id
        });
        if let Ok(Ok(b_resp)) = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            post_json_with_safe_redirects(
                client,
                &browse_url,
                &browse_body,
                "Mozilla/5.0",
                &headers,
                allow_loopback,
                "youtube web_remix album browse",
            ),
        )
        .await
            && b_resp.status().is_success()
            && let Ok(Ok(b_val)) = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                read_bounded_json(
                    b_resp,
                    MAX_INNERTUBE_JSON_BYTES,
                    "youtube web_remix album browse",
                ),
            )
            .await
        {
            let (album_title, album_artist, album_cover) =
                match extract_web_remix_album_header(&b_val, 0) {
                    Some((t, a, c)) => (Some(t), a, c),
                    None => (None, None, None),
                };
            let mut album_tracks = Vec::new();
            collect_web_remix_album_tracks_depth(
                &b_val,
                0,
                album_title.as_deref(),
                album_artist.as_deref(),
                album_cover.as_deref(),
                &mut album_tracks,
            );
            let base_order = candidates.len();
            for (idx, mut tr) in album_tracks.into_iter().enumerate() {
                tr.order = base_order + idx;
                candidates.push(tr);
            }
        }
    }

    if let Some((_, _, artist)) = requested {
        localize_song_credit(&mut candidates, artist);
    } else if songs_only {
        localize_separatorless_song_credit(&mut candidates, original);
    }

    // Deduplicate by video_id: preserve earliest direct search rank while
    // enriching album/duration metadata when the same track also appears in
    // fallback album browse.
    let mut best_by_id: HashMap<String, WebRemixCandidate> = HashMap::new();
    for cand in candidates {
        let vid = cand.track.track_id.clone();
        match best_by_id.get_mut(&vid) {
            Some(prev) => {
                prev.order = prev.order.min(cand.order);
                prev.from_album_browse &= cand.from_album_browse;
                prev.is_atv |= cand.is_atv;
                if prev.track.album.is_none() && cand.track.album.is_some() {
                    prev.track.album = cand.track.album;
                }
                if prev.track.duration_ms.is_none() && cand.track.duration_ms.is_some() {
                    prev.track.duration_ms = cand.track.duration_ms;
                }
                if cand.from_album_browse && cand.track.cover_url.is_some() {
                    prev.track.cover_url = cand.track.cover_url;
                }
                if prev.track.channel_id.is_none() && cand.track.channel_id.is_some() {
                    prev.track.channel_id = cand.track.channel_id;
                }
                if (prev.track.artist.is_empty() || prev.track.artist == "YouTube Music")
                    && !cand.track.artist.is_empty()
                    && cand.track.artist != "YouTube Music"
                {
                    prev.track.artist = cand.track.artist;
                }
            }
            None => {
                best_by_id.insert(vid, cand);
            }
        }
    }

    let mut ranked: Vec<((u8, i32, std::cmp::Reverse<usize>), crate::music::MusicTrack)> = best_by_id
        .into_values()
        .map(|cand| {
            let key = web_remix_candidate_rank_key(&cand, songs_only, &query_lower, &query_tokens);
            (key, cand.track)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    let tracks = ranked
        .into_iter()
        .take(limit)
        .map(|(_, t)| t)
        .collect();
    Ok((tracks, extracted_visitor))
}

fn parse_playlist_panel_video_renderer(obj: &Value) -> Option<crate::music::MusicTrack> {
    let video_id = obj.get("videoId")?.as_str()?.trim().to_string();
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    if is_live_video_renderer(obj) {
        return None;
    }
    let title = sanitize_text(extract_innertube_text(obj.get("title")).trim(), 160);
    if title.is_empty() {
        return None;
    }
    let raw_dur = obj
        .get("lengthText")
        .map(|v| extract_innertube_text(Some(v)))
        .or_else(|| extract_overlay_duration_text(obj))
        .unwrap_or_default();
    if raw_dur.trim().eq_ignore_ascii_case("LIVE") {
        return None;
    }
    let duration_secs = parse_duration_hms_or_ms(&raw_dur);
    let parsed_byline = parse_web_remix_subtitle(
        obj.get("longBylineText")
            .or_else(|| obj.get("shortBylineText")),
    );
    let artist = parsed_byline
        .artist
        .or_else(|| {
            let fallback = sanitize_text(
                extract_innertube_text(obj.get("shortBylineText")).trim(),
                96,
            );
            (!fallback.is_empty()).then_some(fallback)
        })
        .unwrap_or_else(|| "YouTube Music".to_string());
    let cover_url = pick_innertube_thumbnail(obj)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    Some(crate::music::MusicTrack {
        track_id: video_id.clone(),
        provider_id: "youtube_music".into(),
        provider_kind: crate::music::MusicProviderKind::YouTubeMusic,
        title,
        artist,
        channel_id: parsed_byline.artist_channel_id,
        album: parsed_byline.album,
        duration_ms: duration_secs
            .filter(|&s| s > 0)
            .map(|s| s.saturating_mul(1000)),
        cover_url: Some(cover_url),
        play_uri: format!("https://music.youtube.com/watch?v={video_id}"),
    })
}

fn collect_rdamvm_radio_tracks_depth(
    val: &Value,
    limit: usize,
    depth: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<crate::music::MusicTrack>,
) {
    if out.len() >= limit || depth >= MAX_INNERTUBE_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("playlistPanelVideoRenderer") {
                if let Some(track) = parse_playlist_panel_video_renderer(renderer)
                    && seen.insert(track.track_id.clone())
                {
                    out.push(track);
                }
                return;
            }
            for v in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_rdamvm_radio_tracks_depth(v, limit, depth + 1, seen, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                if out.len() >= limit {
                    break;
                }
                collect_rdamvm_radio_tracks_depth(v, limit, depth + 1, seen, out);
            }
        }
        _ => {}
    }
}

fn playback_state_to_video(pb: &YouTubePlaybackState) -> Option<YouTubeVideo> {
    let vid = pb.video_id.as_ref()?.trim();
    if vid.is_empty() {
        return None;
    }
    Some(YouTubeVideo {
        category: String::new(),
        video_id: vid.to_string(),
        title: pb
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "YouTube Video".to_string()),
        channel: pb
            .channel
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "YouTube".to_string()),
        channel_id: pb.channel_id.clone(),
        duration_secs: pb.duration_secs,
        thumb_url: pb
            .thumb_url
            .clone()
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg")),
    })
}

fn binary_in_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(name).is_file())
}

async fn probe_stream_url(
    http: &reqwest::Client,
    initial_url: &str,
    user_agent: Option<&str>,
    policy: SsrfPolicy,
    client: &str,
    stream_kind: &str,
) -> Result<(), String> {
    let reject = |http_status: u16, reason: String| {
        log::warn!(
            event = "yt_stream_probe_rejected",
            client = client,
            stream_kind = stream_kind,
            http_status = http_status;
            "Rejected YouTube stream probe"
        );
        reason
    };
    let mut current_url = validate_ssrf_url_with_dns(initial_url, policy)
        .await
        .map_err(|e| reject(0, format!("probe blocked URL: {e}")))?;
    let ua = user_agent.filter(|s| !s.is_empty()).unwrap_or("Mozilla/5.0");

    for hop in 0..=MAX_YOUTUBE_REDIRECTS {
        // Match FFmpeg's opening range. A CDN may allow one byte but reject playback.
        // Inspect only the headers and drop the response without reading the stream.
        let resp = http
            .get(current_url.clone())
            .timeout(YOUTUBE_STREAM_PROBE_TIMEOUT)
            .header(reqwest::header::USER_AGENT, ua)
            .header(reqwest::header::RANGE, "bytes=0-")
            .send()
            .await
            .map_err(|e| reject(0, format!("probe error: {}", e.without_url())))?;

        let status = resp.status();
        if status.is_redirection() {
            let redirect_error = |reason| reject(status.as_u16(), reason);
            if hop >= MAX_YOUTUBE_REDIRECTS {
                return Err(redirect_error(format!(
                    "probe exceeded {MAX_YOUTUBE_REDIRECTS} redirects"
                )));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| redirect_error("probe redirect missing Location header".into()))?;
            let next_url = current_url
                .join(loc)
                .map_err(|_| redirect_error("probe invalid redirect Location".into()))?;
            drop(resp);
            validate_parsed_ssrf_url_with_dns(&next_url, policy)
                .await
                .map_err(|e| redirect_error(format!("probe blocked redirect target: {e}")))?;
            current_url = next_url;
            continue;
        }

        if status == reqwest::StatusCode::OK || status == reqwest::StatusCode::PARTIAL_CONTENT {
            return Ok(());
        }
        return Err(reject(
            status.as_u16(),
            format!("stream probe HTTP {status}"),
        ));
    }
    Err(reject(0, "probe exceeded redirect budget".into()))
}

#[allow(dead_code)]
async fn resolve_with_yt_dlp(
    video_id: &str,
    policy: SsrfPolicy,
) -> Result<ResolvedYouTubeStreams, String> {
    resolve_with_yt_dlp_cmd(video_id, policy, "yt-dlp", None).await
}

async fn resolve_with_yt_dlp_cmd(
    video_id: &str,
    policy: SsrfPolicy,
    yt_dlp_bin: &str,
    qjs_override: Option<&Path>,
) -> Result<ResolvedYouTubeStreams, String> {
    let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut cmd = tokio::process::Command::new(yt_dlp_bin);
    crate::security::apply_allowlisted_tokio_subprocess_env(
        &mut cmd,
        crate::security::MINIMAL_SUBPROCESS_ENV_KEYS,
        &[],
    );
    cmd.args(["--no-config", "--no-playlist", "--no-warnings", "-g"]);
    let qjs_path = qjs_override.unwrap_or_else(|| Path::new("/usr/bin/qjs"));
    if qjs_path.is_file() {
        cmd.args([
            "--js-runtimes",
            &format!("quickjs:{}", qjs_path.display()),
        ]);
    } else if binary_in_path("quickjs") || binary_in_path("qjs") {
        cmd.args(["--js-runtimes", "quickjs"]);
    }
    cmd.args(["-f", YT_DLP_FORMAT, &watch_url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .map_err(|_| "yt-dlp timed out after 20s".to_string())?
        .map_err(|e| format!("yt-dlp spawn failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let snippet: String = stderr.trim().chars().take(160).collect();
        return Err(format!("exit {}: {snippet}", output.status));
    }
    if output.stdout.len() > 64 * 1024 {
        return Err("yt-dlp -g output exceeded 64 KiB cap".into());
    }
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut urls = Vec::new();
    for line in stdout_str.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if validate_ssrf_url_with_dns(trimmed, policy).await.is_ok() {
            urls.push(trimmed.to_string());
        }
    }

    let (video_url, audio_url, muxed_url) = match urls.as_slice() {
        [v, a, ..] => (Some(v.clone()), Some(a.clone()), None),
        [m] => (None, None, Some(m.clone())),
        [] => return Err("yt-dlp returned no valid HTTPS stream URLs".into()),
    };

    Ok(ResolvedYouTubeStreams {
        video_url,
        audio_url,
        opus_audio_url: None,
        muxed_url,
        duration_secs: None,
        title: None,
        channel_id: None,
        user_agent: Some("Mozilla/5.0".to_string()),
        client_name: Some("YT_DLP".to_string()),
        loudness_gain_milli: DEFAULT_UNITY_LOUDNESS_GAIN_MILLI,
        short_description: None,
        caption_tracks: Vec::new(),
    })
}

async fn resolve_opus_with_yt_dlp_cmd(
    video_id: &str,
    policy: SsrfPolicy,
    ytdlp_bin: &str,
    qjs_override: Option<&Path>,
) -> Result<String, String> {
    let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut cmd = tokio::process::Command::new(ytdlp_bin);
    crate::security::apply_allowlisted_tokio_subprocess_env(
        &mut cmd,
        crate::security::MINIMAL_SUBPROCESS_ENV_KEYS,
        &[],
    );
    cmd.args(["--no-config", "--no-playlist", "--no-warnings", "-g"]);
    let qjs_path = qjs_override.unwrap_or_else(|| Path::new("/usr/bin/qjs"));
    if qjs_path.is_file() {
        cmd.args([
            "--js-runtimes",
            &format!("quickjs:{}", qjs_path.display()),
        ]);
    } else if binary_in_path("quickjs") || binary_in_path("qjs") {
        cmd.args(["--js-runtimes", "quickjs"]);
    }
    cmd.args([
        "-f",
        "bestaudio[acodec=opus]/bestaudio[ext=webm]/bestaudio[ext=ogg]",
        &watch_url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .map_err(|_| "yt-dlp timed out after 20s".to_string())?
        .map_err(|e| format!("yt-dlp spawn failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let snippet: String = stderr.trim().chars().take(160).collect();
        return Err(format!("exit {}: {snippet}", output.status));
    }
    if output.stdout.len() > 64 * 1024 {
        return Err("yt-dlp -g output exceeded 64 KiB cap".into());
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && validate_ssrf_url_with_dns(trimmed, policy).await.is_ok() {
            return Ok(trimmed.to_string());
        }
    }
    Err("yt-dlp returned no valid HTTPS Opus audio URL".into())
}

/// Persisted YouTube Lounge screen registration state (`<state_dir>/youtube-lounge.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeLoungeScreenCredentials {
    pub screen_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_id_secret: Option<String>,
    /// True once registered through `enable_screen_id_secret_generation=true` so legacy
    /// secretless files migrate once without causing refresh loops against secretless servers.
    #[serde(default)]
    pub secret_negotiated: bool,
    pub lounge_token: String,
    pub pairing_code: Option<String>,
    pub expiration_unix_ms: Option<u64>,
    #[serde(default)]
    pub pairing_code_fetched_unix_ms: Option<u64>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Public, non-secret YouTube Lounge screen status exposed to UI, Companion API, and diagnostics.
/// By design, this struct never contains `lounge_token` or `screen_id_secret`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeLoungePublicStatus {
    pub dial_name: Option<String>,
    pub screen_id: Option<String>,
    pub pairing_code: Option<String>,
    pub connected: bool,
    /// `"connected"` | `"connecting"` | `"unavailable"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub failure_streak: u32,
}

/// Normalize a raw 12-digit (or 9-digit) YouTube Lounge TV pairing code into `XXX XXX XXX XXX`.
pub fn format_lounge_pairing_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_whitespace() || c == '-')
    {
        return None;
    }
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    match digits.len() {
        12 => Some(format!(
            "{} {} {} {}",
            &digits[0..3],
            &digits[3..6],
            &digits[6..9],
            &digits[9..12]
        )),
        9 => Some(format!(
            "{} {} {}",
            &digits[0..3],
            &digits[3..6],
            &digits[6..9]
        )),
        _ => None,
    }
}

/// Active BrowserChannel session state for YouTube Lounge long-polling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeLoungeBindSession {
    pub sid: String,
    pub gsessionid: String,
    pub next_aid: i64,
    pub rid: u64,
    #[serde(default)]
    pub ofs: u64,
}

/// Result of opening a persistent `GET /api/lounge/bc/bind` BrowserChannel stream.
pub enum LoungeStreamOpen {
    /// Connected to the chunked response stream.
    Connected(YouTubeLoungeStream),
    /// Server explicitly rejected `screenIdSecret` with HTTP 403; caller should rotate screen identity under cooldown.
    InvalidScreenIdSecret,
    /// Server rejected the session/token (`400`/`401`/`403`/`404`/`410`); caller must re-open `SID`.
    SessionExpired(u16),
}

/// Terminal condition of a single `GET /api/lounge/bc/bind` chunked BrowserChannel stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoungeStreamEnd {
    /// Server closed the chunked stream cleanly (re-bind using the same `SID` + updated `AID`).
    Eof,
    /// No chunk arrived within `idle_timeout` (re-bind using the same `SID` + updated `AID`).
    IdleTimeout,
}

/// Next incremental event yielded by [`YouTubeLoungeStream::next_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoungeStreamEvent {
    Commands(Vec<YouTubeLoungeCommand>),
    Ended(LoungeStreamEnd),
}

/// Persistent chunked `GET /api/lounge/bc/bind` reader that decodes complete BrowserChannel
/// frames as chunks arrive without waiting for EOF.
pub struct YouTubeLoungeStream {
    resp: reqwest::Response,
    utf8_pending: Vec<u8>,
    text_buf: String,
    eof: bool,
}

impl YouTubeLoungeStream {
    /// Read the next decoded batch of Lounge commands or stream end, updating `session.next_aid`
    /// and `session.gsessionid` in place.
    pub async fn next_event(
        &mut self,
        session: &mut YouTubeLoungeBindSession,
        idle_timeout: Duration,
    ) -> Result<LoungeStreamEvent, String> {
        loop {
            if !self.text_buf.is_empty() {
                let (max_aid, cmds) = drain_lounge_frames(&mut self.text_buf);
                apply_lounge_session_updates(session, max_aid, &cmds);
                if !cmds.is_empty() {
                    return Ok(LoungeStreamEvent::Commands(cmds));
                }
            }
            if self.eof {
                return Ok(LoungeStreamEvent::Ended(LoungeStreamEnd::Eof));
            }
            let chunk_opt = match tokio::time::timeout(idle_timeout, self.resp.chunk()).await {
                Ok(Ok(opt)) => opt,
                Ok(Err(e)) => {
                    return Err(format!(
                        "lounge bc/bind stream read error: {}",
                        e.without_url()
                    ));
                }
                Err(_) => return Ok(LoungeStreamEvent::Ended(LoungeStreamEnd::IdleTimeout)),
            };
            match chunk_opt {
                Some(chunk) => {
                    if self
                        .utf8_pending
                        .len()
                        .saturating_add(self.text_buf.len())
                        .saturating_add(chunk.len())
                        > MAX_YOUTUBE_JSON_BYTES
                    {
                        return Err(
                            "lounge bc/bind stream frame exceeded max buffer size".to_string()
                        );
                    }
                    append_utf8_streaming(&mut self.utf8_pending, &mut self.text_buf, &chunk);
                }
                None => {
                    self.eof = true;
                    if !self.utf8_pending.is_empty() {
                        self.text_buf
                            .push_str(&String::from_utf8_lossy(&self.utf8_pending));
                        self.utf8_pending.clear();
                    }
                }
            }
        }
    }
}

/// Structured failure returned by YouTube Lounge POST ack calls so callers can distinguish
/// expired BrowserChannel sessions (`400`/`401`/`403`/`410`) from transient transport/5xx errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoungePostError {
    InvalidScreenIdSecret,
    HttpStatus(u16),
    Transport(String),
}

impl LoungePostError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::InvalidScreenIdSecret => Some(403),
            Self::HttpStatus(code) => Some(*code),
            Self::Transport(_) => None,
        }
    }

    pub fn is_session_expired(&self) -> bool {
        matches!(
            self,
            Self::InvalidScreenIdSecret | Self::HttpStatus(400 | 401 | 403 | 410)
        )
    }

    pub fn is_invalid_screen_id_secret(&self) -> bool {
        matches!(self, Self::InvalidScreenIdSecret)
    }
}

impl std::fmt::Display for LoungePostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidScreenIdSecret => {
                f.write_str("lounge post HTTP 403 (screen_id_secret_invalid)")
            }
            Self::HttpStatus(code) => write!(f, "lounge post HTTP {code}"),
            Self::Transport(msg) => f.write_str(msg),
        }
    }
}

const LOUNGE_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);

async fn response_is_invalid_screen_id_secret(resp: reqwest::Response, label: &str) -> bool {
    response_is_invalid_screen_id_secret_with_timeout(resp, label, LOUNGE_ERROR_BODY_TIMEOUT).await
}

async fn response_is_invalid_screen_id_secret_with_timeout(
    resp: reqwest::Response,
    label: &str,
    body_timeout: Duration,
) -> bool {
    if resp.status().as_u16() != 403 {
        return false;
    }
    tokio::time::timeout(body_timeout, read_bounded_text(resp, 4096, label))
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|b| b.to_ascii_lowercase().contains("screen id secret"))
}

/// Decoded remote-control command arriving from a paired mobile YouTube app over Lounge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YouTubeLoungeCommand {
    SessionInit { sid: String },
    GSessionId { gsessionid: String },
    SetPlaylist {
        video_id: String,
        current_time_secs: u64,
        playlist: YouTubeCastPlaylist,
    },
    Play,
    Pause,
    SeekTo { position_secs: u64 },
    StopVideo,
    Next,
    Previous,
    GetNowPlaying,
    SetVolume {
        volume: Option<u8>,
        delta: Option<i8>,
        muted: Option<bool>,
    },
    GetVolume,
    Noop,
}

impl YouTubeLoungeCommand {
    /// Zero-PII static event name for structured diagnostics logging.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::SessionInit { .. } => "session_init",
            Self::GSessionId { .. } => "gsessionid",
            Self::SetPlaylist { .. } => "set_playlist",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::SeekTo { .. } => "seek_to",
            Self::StopVideo => "stop_video",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::GetNowPlaying => "get_now_playing",
            Self::SetVolume { .. } => "set_volume",
            Self::GetVolume => "get_volume",
            Self::Noop => "noop",
        }
    }
}

fn apply_lounge_session_updates(
    session: &mut YouTubeLoungeBindSession,
    max_aid: i64,
    cmds: &[YouTubeLoungeCommand],
) {
    if max_aid > session.next_aid {
        session.next_aid = max_aid;
    }
    for cmd in cmds {
        if let YouTubeLoungeCommand::GSessionId { gsessionid } = cmd
            && !gsessionid.is_empty()
        {
            session.gsessionid = gsessionid.clone();
        }
    }
}

fn append_utf8_streaming(pending: &mut Vec<u8>, out: &mut String, chunk: &[u8]) {
    if pending.is_empty() {
        match std::str::from_utf8(chunk) {
            Ok(s) => {
                out.push_str(s);
                return;
            }
            Err(err) if err.error_len().is_none() => {
                let valid = err.valid_up_to();
                if valid > 0 {
                    out.push_str(std::str::from_utf8(&chunk[..valid]).unwrap_or_default());
                }
                pending.extend_from_slice(&chunk[valid..]);
                return;
            }
            Err(_) => {}
        }
    }
    pending.extend_from_slice(chunk);
    loop {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                out.push_str(s);
                pending.clear();
                break;
            }
            Err(err) => {
                let valid = err.valid_up_to();
                if valid > 0 {
                    out.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        pending.drain(..valid + bad_len);
                    }
                    None => {
                        if valid > 0 {
                            pending.drain(..valid);
                        }
                        break;
                    }
                }
            }
        }
    }
}

fn build_lounge_now_playing_form(
    session: &mut YouTubeLoungeBindSession,
    state: &YouTubePlaybackState,
    list_id: Option<&str>,
    buffering: bool,
) -> String {
    let ofs_str = session.ofs.to_string();
    let active_video = state
        .video_id
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .filter(|_| matches!(state.status, YouTubeStatus::Playing | YouTubeStatus::Paused));
    let mut pairs: Vec<(&str, String)> = Vec::with_capacity(16);
    if let Some(vid) = active_video {
        let state_code = match state.status {
            YouTubeStatus::Playing if buffering => "3",
            YouTubeStatus::Playing => "1",
            YouTubeStatus::Paused => "2",
            YouTubeStatus::Idle | YouTubeStatus::Browsing => "0",
        };
        let pos_str = state.position_secs.to_string();
        let dur_str = state.duration_secs.to_string();
        pairs.push(("count", "2".to_string()));
        pairs.push(("ofs", ofs_str));
        pairs.push(("req0__sc", "nowPlaying".to_string()));
        pairs.push(("req0_videoId", vid.to_string()));
        pairs.push(("req0_currentTime", pos_str.clone()));
        pairs.push(("req0_duration", dur_str.clone()));
        pairs.push(("req0_state", state_code.to_string()));
        let playlist = state.cast_playlist.as_ref();
        pairs.push(("req0_currentIndex", playlist.map_or(0, |list| list.index).to_string()));
        let list_id = playlist.and_then(|list| list.list_id.as_deref()).or(list_id);
        if let Some(lid) = list_id.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("req0_listId", lid.to_string()));
        }
        pairs.push(("req1__sc", "onStateChange".to_string()));
        pairs.push(("req1_currentTime", pos_str));
        pairs.push(("req1_duration", dur_str.clone()));
        pairs.push(("req1_state", state_code.to_string()));
        pairs.push(("req1_seekableStartTime", "0".to_string()));
        pairs.push(("req1_seekableEndTime", dur_str.clone()));
        pairs.push(("req1_loadedTime", dur_str));
    } else {
        pairs.push(("count", "2".to_string()));
        pairs.push(("ofs", ofs_str));
        pairs.push(("req0__sc", "nowPlaying".to_string()));
        pairs.push(("req1__sc", "onStateChange".to_string()));
        pairs.push(("req1_currentTime", "0".to_string()));
        pairs.push(("req1_duration", "0".to_string()));
        pairs.push(("req1_state", "0".to_string()));
    }
    session.ofs = session.ofs.saturating_add(2);
    let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    form_encode(&refs)
}

fn build_lounge_volume_form(
    session: &mut YouTubeLoungeBindSession,
    volume: u8,
    muted: bool,
) -> String {
    let ofs_str = session.ofs.to_string();
    let vol_str = volume.min(100).to_string();
    let muted_str = if muted { "true" } else { "false" };
    session.ofs = session.ofs.saturating_add(1);
    form_encode(&[
        ("count", "1"),
        ("ofs", &ofs_str),
        ("req0__sc", "onVolumeChanged"),
        ("req0_volume", &vol_str),
        ("req0_muted", muted_str),
    ])
}

fn is_valid_lounge_token(s: &str) -> bool {
    // WHY: YouTube Lounge screenIdSecret-enabled 64-char screenIds return ~183-char
    // URL-safe loungeTokens; allow up to 512 ASCII token characters while rejecting control/HTML input.
    !s.is_empty()
        && s.len() <= 512
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

pub fn is_valid_lounge_screen_id_secret(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

/// Incrementally drain all complete YouTube BrowserChannel frames (`<len>\n<json>` or standalone
/// JSON arrays) from `buf`, leaving any partial trailing frame intact for subsequent chunks.
pub fn drain_lounge_frames(buf: &mut String) -> (i64, Vec<YouTubeLoungeCommand>) {
    let mut cmds = Vec::new();
    let mut next_aid = 0i64;
    let mut idx = 0usize;
    let bytes = buf.as_bytes();

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b'[' {
            let remaining = &buf[idx..];
            let mut de = serde_json::Deserializer::from_str(remaining).into_iter::<Value>();
            match de.next() {
                Some(Ok(val)) => {
                    next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                    let consumed = de.byte_offset();
                    if consumed == 0 {
                        break;
                    }
                    idx += consumed;
                    continue;
                }
                Some(Err(err)) if err.is_eof() => {
                    // Wait for subsequent chunk to finish this JSON array.
                    break;
                }
                _ => {
                    if let Some(nl_rel) = buf[idx..].find('\n') {
                        idx += nl_rel + 1;
                        continue;
                    }
                    break;
                }
            }
        }
        if bytes[idx].is_ascii_digit() {
            let Some(nl_rel) = buf[idx..].find('\n') else {
                // Length prefix header may still be split across chunks.
                if bytes.len() - idx > 16 {
                    idx = bytes.len();
                }
                break;
            };
            let len_str = buf[idx..idx + nl_rel].trim();
            let payload_start = idx + nl_rel + 1;
            if let Ok(frame_len) = len_str.parse::<usize>()
                && frame_len > 0
                && frame_len <= MAX_YOUTUBE_JSON_BYTES
            {
                if bytes.len() - payload_start < frame_len {
                    // Full frame payload has not arrived yet; keep from `idx`.
                    break;
                }
                if let Some(slice) = buf.get(payload_start..payload_start + frame_len)
                    && let Ok(val) = serde_json::from_str::<Value>(slice.trim())
                {
                    next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                    idx = payload_start + frame_len;
                    continue;
                }
                // UTF-16/char length framing can be shorter than UTF-8 byte length when frames
                // contain non-ASCII text; parse one JSON value from `payload_start` instead.
                let mut de =
                    serde_json::Deserializer::from_str(&buf[payload_start..]).into_iter::<Value>();
                match de.next() {
                    Some(Ok(val)) => {
                        next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                        idx = payload_start + de.byte_offset().max(1);
                        continue;
                    }
                    Some(Err(err)) if err.is_eof() => {
                        break;
                    }
                    _ => {}
                }
            }
            idx = payload_start;
            continue;
        }
        if let Some(nl_rel) = buf[idx..].find('\n') {
            idx += nl_rel + 1;
        } else {
            break;
        }
    }

    if idx > 0 {
        buf.drain(..idx);
    }
    (next_aid, cmds)
}

/// Parse YouTube BrowserChannel chunked frames (`<len>\n<json>` or standalone JSON arrays)
/// into `(next_aid, decoded_commands)`.
pub fn parse_lounge_payload(raw: &str) -> (i64, Vec<YouTubeLoungeCommand>) {
    let mut buf = raw.to_string();
    drain_lounge_frames(&mut buf)
}

fn collect_lounge_array(
    val: &Value,
    mut max_aid: i64,
    out: &mut Vec<YouTubeLoungeCommand>,
) -> i64 {
    let Some(outer) = val.as_array() else {
        return max_aid;
    };
    for entry in outer {
        let Some(pair) = entry.as_array() else {
            continue;
        };
        if pair.len() < 2 {
            continue;
        }
        if let Some(aid) = pair[0].as_i64() {
            max_aid = max_aid.max(aid);
        }
        if let Some(cmd_arr) = pair[1].as_array()
            && let Some(cmd) = parse_lounge_command_array(cmd_arr)
        {
            out.push(cmd);
        }
    }
    max_aid
}

fn parse_lounge_command_array(cmd_arr: &[Value]) -> Option<YouTubeLoungeCommand> {
    let name = cmd_arr.first()?.as_str()?.trim();
    let payload = cmd_arr.get(1);
    match name {
        "c" => payload
            .and_then(Value::as_str)
            .filter(|s| is_valid_lounge_token(s))
            .map(|s| YouTubeLoungeCommand::SessionInit {
                sid: s.to_string(),
            }),
        "S" => payload
            .and_then(Value::as_str)
            .filter(|s| is_valid_lounge_token(s))
            .map(|s| YouTubeLoungeCommand::GSessionId {
                gsessionid: s.to_string(),
            }),
        "setPlaylist" | "setVideo" => {
            let obj = payload?.as_object()?;
            let current_index = obj
                .get("currentIndex")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                })
                .unwrap_or(0) as usize;
            // Resolve the sender's index before bounding retained state. Enumerate before
            // filtering so malformed rows cannot shift that index.
            let rows = obj.get("videoIds").and_then(Value::as_str).unwrap_or("")
                .split(',').map(str::trim).enumerate()
                .filter(|(_, id)| is_valid_youtube_video_id(id));
            let explicit = obj
                .get("videoId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| is_valid_youtube_video_id(v));
            let indexed = rows.clone().find(|(index, _)| *index == current_index);
            let (index, vid) = if let Some(id) = explicit {
                let index = indexed.filter(|(_, item)| *item == id)
                    .or_else(|| rows.clone().find(|(_, item)| *item == id))
                    .map_or(current_index, |(index, _)| index);
                (index, id)
            } else {
                indexed.or_else(|| rows.clone().next())?
            };
            let start = index.saturating_sub(MAX_YOUTUBE_HISTORY);
            let entries = rows.skip_while(|(pos, _)| *pos < start)
                .take(MAX_CAST_PLAYLIST)
                .map(|(pos, id)| (pos, id.to_owned()))
                .collect();
            let current_time_secs = obj
                .get("currentTime")
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                })
                .map(|t| t.max(0.0).floor() as u64)
                .unwrap_or(0);
            let list_id = obj
                .get("listId")
                .and_then(Value::as_str)
                .map(|s| sanitize_text(s.trim(), 64))
                .filter(|s| !s.is_empty());
            Some(YouTubeLoungeCommand::SetPlaylist {
                video_id: vid.to_owned(),
                current_time_secs,
                playlist: YouTubeCastPlaylist { list_id, index, entries },
            })
        }
        "play" => Some(YouTubeLoungeCommand::Play),
        "pause" => Some(YouTubeLoungeCommand::Pause),
        "seekTo" => {
            let pos = payload
                .and_then(|p| p.get("newTime").or_else(|| p.get("position")))
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                })
                .map(|t| t.max(0.0).floor() as u64)
                .unwrap_or(0);
            Some(YouTubeLoungeCommand::SeekTo { position_secs: pos })
        }
        "stopVideo" => Some(YouTubeLoungeCommand::StopVideo),
        "next" => Some(YouTubeLoungeCommand::Next),
        "previous" => Some(YouTubeLoungeCommand::Previous),
        "getNowPlaying" => Some(YouTubeLoungeCommand::GetNowPlaying),
        "setVolume" => {
            let obj = payload.and_then(Value::as_object);
            let volume = obj
                .and_then(|o| o.get("volume"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_f64().map(|f| f.round() as i64))
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).map(|f| f.round() as i64))
                })
                .map(|v| v.clamp(0, 100) as u8);
            let delta = obj
                .and_then(|o| o.get("delta"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_f64().map(|f| f.round() as i64))
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).map(|f| f.round() as i64))
                })
                .map(|d| d.clamp(-100, 100) as i8);
            let muted = obj.and_then(|o| o.get("muted")).and_then(|v| {
                v.as_bool().or_else(|| {
                    v.as_str().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                        "true" => Some(true),
                        "false" => Some(false),
                        _ => None,
                    })
                })
            });
            Some(YouTubeLoungeCommand::SetVolume {
                volume,
                delta,
                muted,
            })
        }
        "getVolume" => Some(YouTubeLoungeCommand::GetVolume),
        "noop" => Some(YouTubeLoungeCommand::Noop),
        _ => None,
    }
}

fn device_verification_url(response: &Value, user_code: &str) -> String {
    // Google normally requires entering the user code manually at the returned verification URL.
    for key in ["verification_url", "verification_uri"] {
        if let Some(value) = response.get(key).and_then(Value::as_str)
            && reqwest::Url::parse(value).is_ok_and(|url| url.scheme() == "https")
        {
            return value.to_owned();
        }
    }
    format!(
        "https://www.google.com/device?user_code={}",
        pct_encode(user_code)
    )
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k), pct_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_flow_scope_explicitly_omits_calendar() {
        assert!(!YOUTUBE_DEVICE_SCOPES.to_ascii_lowercase().contains("calendar"));
        let good = YouTubeDeviceFlowConfig::google_default("client-123", None);
        assert!(good.validate().is_ok());

        let mut bad = good.clone();
        bad.scope = "https://www.googleapis.com/auth/calendar.readonly".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn pairing_tracks_pending_expired_and_linked_state() {
        let yt = YouTubeService::with_fixture();
        assert_eq!(yt.link_state(), YouTubeLinkState::Unlinked);

        let pending = YouTubeLinkState::PendingCode {
            user_code: "TEST-PAIR".into(),
            verification_url: "https://www.google.com/device".into(),
            expires_at_unix: now_unix() + 60,
        };
        yt.device_link.lock().unwrap().state = pending.clone();
        assert_eq!(yt.link_state(), pending);
        assert_eq!(yt.cancel_pairing(), YouTubeLinkState::Unlinked);
        assert_eq!(yt.link_state(), YouTubeLinkState::Unlinked);

        yt.device_link.lock().unwrap().state = pending;
        if let YouTubeLinkState::PendingCode {
            expires_at_unix, ..
        } = &mut yt.device_link.lock().unwrap().state
        {
            *expires_at_unix = now_unix();
        }
        assert_eq!(yt.link_state(), YouTubeLinkState::Unlinked);

        let linked = YouTubeLinkState::Linked {
            account_label: "Test account".into(),
        };
        yt.device_link.lock().unwrap().state = linked.clone();
        assert_eq!(yt.cancel_pairing(), linked);
        assert_eq!(yt.unlink(), YouTubeLinkState::Unlinked);
    }

    #[test]
    fn device_verification_falls_back_to_an_encoded_google_device_url() {
        assert_eq!(
            device_verification_url(&serde_json::json!({}), "aB+Z &"),
            "https://www.google.com/device?user_code=aB%2BZ+%26"
        );
        assert_eq!(
            device_verification_url(
                &serde_json::json!({"verification_uri": "https://example.com/pair?flow=tv"}),
                "ABCD"
            ),
            "https://example.com/pair?flow=tv"
        );
    }

    #[tokio::test]
    async fn start_pairing_without_oauth_keeps_service_unlinked() {
        let yt = YouTubeService::with_fixture();
        assert_eq!(
            yt.start_pairing().await.unwrap(),
            YouTubeLinkState::Unlinked
        );
        assert_eq!(yt.link_state(), YouTubeLinkState::Unlinked);
    }

    #[tokio::test]
    async fn cancelling_pairing_discards_an_in_flight_device_code() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = YouTubeDeviceFlowConfig::google_default("test-client", None);
        cfg.device_code_url = format!("http://{}/device/code", server.local_addr().unwrap());
        let yt =
            YouTubeService::new(Arc::new(FixtureYouTubeProvider::default()), Some(cfg)).unwrap();

        let (result, ()) = tokio::join!(yt.start_pairing(), async {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            assert_eq!(yt.cancel_pairing(), YouTubeLinkState::Unlinked);
            let body = r#"{"device_code":"test-device","user_code":"TEST-PAIR"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        assert_eq!(result.unwrap(), YouTubeLinkState::Unlinked);
        assert_eq!(yt.link_state(), YouTubeLinkState::Unlinked);
    }

    #[test]
    fn stop_intents_reach_the_receiver_even_without_local_playback() {
        let yt = YouTubeService::with_fixture();
        assert_eq!(yt.stop_revision(), 0);
        assert!(!yt.stop());
        assert_eq!(yt.stop_revision(), 1);
        assert!(yt.control("pause", None).is_err());
        assert_eq!(yt.stop_revision(), 1);
        assert_eq!(yt.control("stop", None).unwrap().status, YouTubeStatus::Idle);
        assert_eq!(yt.stop_revision(), 2);
    }

    #[tokio::test]
    async fn fixture_search_play_pause_seek_stop_works() {
        let yt = YouTubeService::with_fixture();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);

        let hits = yt.search("lullaby", 5).await.unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].video_id, "qkLullaby02");
        assert_eq!(yt.playback_state().status, YouTubeStatus::Browsing);

        let playing = yt.play(Some("qkLullaby02"), None).await.unwrap();
        assert_eq!(playing.status, YouTubeStatus::Playing);
        assert_eq!(playing.position_secs, 0);

        let seeked = yt.control("seek", Some(120)).unwrap();
        assert_eq!(seeked.position_secs, 120);

        let paused = yt.control("pause", None).unwrap();
        assert_eq!(paused.status, YouTubeStatus::Paused);

        let resumed = yt.control("resume", None).unwrap();
        assert_eq!(resumed.status, YouTubeStatus::Playing);

        assert!(yt.stop());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(!yt.stop());
    }

    #[test]
    fn invidious_video_validates_11_char_id_and_https_thumbnail() {
        assert!(is_valid_youtube_video_id("dQw4w9WgXcQ"));
        assert!(!is_valid_youtube_video_id("short"));
        assert!(!is_valid_youtube_video_id("too_long_123"));
        assert!(!is_valid_youtube_video_id("bad/../id12"));

        assert!(parse_invidious_video(&serde_json::json!({
            "videoId": "bad/../id12",
            "title": "Evil",
            "author": "A"
        }))
        .is_none());

        let parsed = parse_invidious_video(&serde_json::json!({
            "videoId": "dQw4w9WgXcQ",
            "title": "Valid",
            "author": "Quack",
            "videoThumbnails": [
                { "url": "http://127.0.0.1/evil.jpg", "width": 1280, "height": 720 },
                { "url": "https://img.example/good\n.jpg", "width": 1280, "height": 720 }
            ]
        }))
        .unwrap();
        assert_eq!(
            parsed.thumb_url,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        );
    }

    #[tokio::test]
    async fn unconfigured_service_never_returns_fixture_videos() {
        let yt = YouTubeService::unconfigured(YouTubeViewerBackend::WpeTv, None).unwrap();
        assert!(!yt.is_configured());
        let search_err = yt.search("ducks", 5).await.unwrap_err();
        assert!(search_err.contains("not configured"));
        let play_err = yt.play(None, Some("Five Little Ducks")).await.unwrap_err();
        assert!(play_err.contains("not configured"));
        let by_id_err = yt.play(Some("qkDuckSng01"), None).await.unwrap_err();
        assert!(by_id_err.contains("not found"));

        let fixture = YouTubeService::with_fixture();
        assert!(fixture.is_configured());
    }

    #[tokio::test]
    async fn innertube_localizes_video_search_continuations_and_filtered_backfill() {
        use serde_json::json;

        assert_eq!(search_locale_for_query("птицы ציפורים"), ("he", "IL"));
        assert_eq!(search_locale_for_query("東京"), ("en", "US"));
        for (query, hl, gl) in [
            ("birds ציפורים", "he", "IL"),
            ("birds птицы", "ru", "US"),
            ("birds", "en", "US"),
        ] {
            assert_eq!(search_locale_for_query(query), (hl, gl));
            let more = json!({"continuationItemRenderer": {
                "continuationEndpoint": {"continuationCommand": {"token": "more"}}
            }});
            let (base, requests) = innertube_search_fixture(vec![
                json!({"contents":[
                    {"lockupViewModel": next_lockup("localLive01", Some("שידור חי"))},
                    {"videoRenderer": {
                        "videoId":"localLive02", "title":{"simpleText":"שידור חי"},
                        "lengthText":{"simpleText":"0:00"}
                    }},
                    more
                ]}),
                json!({"contents":[
                    {"lockupViewModel":next_lockup("localClip01", Some("2:30"))}, more
                ]}),
                json!({"contents":[{"lockupViewModel":next_lockup("localClip02", Some("3:00"))}]}),
            ])
            .await;
            let catalog = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
            let service = YouTubeService::new(Arc::new(catalog), None).unwrap();
            let hits = service.search(query, 4).await.unwrap();
            let durations: Vec<_> = hits.iter().map(|hit| hit.duration_secs).collect();
            if hl == "en" {
                assert_eq!(durations, [0, 0, 150, 180]);
            } else {
                assert_eq!(durations, [150, 180]);
            }
            let bodies = requests.await.unwrap();
            let context = &bodies[0]["context"];
            assert_eq!(context["client"]["hl"], hl);
            assert_eq!(context["client"]["gl"], gl);
            assert_eq!(bodies[0], json!({"context":context, "query":query}));
            assert_eq!(bodies[1], json!({"context":context, "continuation":"more"}));
            assert_eq!(
                bodies[2],
                json!({"context":context, "query":query, "params":"EgIQAQ%3D%3D"})
            );
        }
    }

    #[tokio::test]
    async fn innertube_strips_bidi_durations_uses_overlay_fallback_and_backfills_after_duration_drops() {
        use serde_json::json;

        assert_eq!(parse_duration_hms_or_ms("\u{200E}3:45\u{200F}"), Some(225));
        assert_eq!(
            parse_duration_hms_or_ms("\u{202A}1:02:03\u{202C}"),
            Some(3723)
        );
        // Malformed lengthText falls back to a valid non-live overlay; LIVE stays rejected.
        let renderer = json!({
            "videoId": "bidiVid0001",
            "title": {"simpleText": "רכבות"},
            "lengthText": {"simpleText": "—"},
            "thumbnailOverlays": [{
                "thumbnailOverlayTimeStatusRenderer": {
                    "text": {"simpleText": "\u{200E}4:20\u{200F}"}
                }
            }]
        });
        assert_eq!(
            parse_innertube_video_renderer(&renderer).unwrap().duration_secs,
            260
        );
        let live_renderer = json!({
            "videoId": "bidiVid0002",
            "title": {"simpleText": "שידור"},
            "lengthText": {"simpleText": "LIVE"},
            "thumbnailOverlays": [{
                "thumbnailOverlayTimeStatusRenderer": {
                    "text": {"simpleText": "4:20"}
                }
            }]
        });
        assert!(parse_innertube_video_renderer(&live_renderer).is_none());

        // Non-English page with only duration-0 drops (and no continuation) must still backfill.
        let (base, requests) = innertube_search_fixture(vec![
            json!({"contents":[
                {"lockupViewModel": next_lockup("dropZero001", Some("שידור חי"))}
            ]}),
            json!({"contents":[
                {"lockupViewModel": next_lockup("backfill001", Some("\u{200E}5:00\u{200F}"))}
            ]}),
        ])
        .await;
        let catalog = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let service = YouTubeService::new(Arc::new(catalog), None).unwrap();
        let hits = service.search("רכבות", 2).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].video_id, "backfill001");
        assert_eq!(hits[0].duration_secs, 300);
        let bodies = requests.await.unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[1]["params"], "EgIQAQ%3D%3D");
    }

    #[tokio::test]
    async fn music_web_fallback_keeps_english_us_for_a_hebrew_query() {
        use crate::music::{
            MusicProvider, MusicProviderKind, MusicSourceConfig, YouTubeMusicProvider,
        };
        use serde_json::json;

        let (base, requests) = innertube_search_fixture(vec![
            json!({}),
            json!({"contents":[{"lockupViewModel":next_lockup("musicClip01", Some("3:00"))}]}),
        ])
        .await;
        let provider = YouTubeMusicProvider::with_innertube_base_url(
            MusicSourceConfig {
                kind: MusicProviderKind::YouTubeMusic,
                ..Default::default()
            },
            base,
            false,
        );
        let hits = provider.search("ציפורים", 1, None).await.unwrap();
        assert_eq!(hits[0].track_id, "musicClip01");
        let bodies = requests.await.unwrap();
        assert_eq!(bodies[0]["context"]["client"]["clientName"], "WEB_REMIX");
        let client = &bodies[1]["context"]["client"];
        assert_eq!(client["clientName"], "WEB");
        assert_eq!(client["hl"], "en");
        assert_eq!(client["gl"], "US");
    }

    async fn innertube_search_fixture(
        pages: Vec<Value>,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for page in pages {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_full_http_request(&mut socket).await;
                assert!(request.starts_with("POST /youtubei/v1/search"));
                let (_, body) = request.split_once("\r\n\r\n").unwrap();
                requests.push(serde_json::from_str::<Value>(body).unwrap());
                let body = page.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (base, server)
    }

    #[tokio::test]
    async fn innertube_universal_search_omits_video_filter_and_one_continuation_fills_twelve_unique_cards() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut context = Value::Null;
            for page in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = len.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                if page == 0 {
                    assert_eq!(body["query"], "birds");
                    assert!(
                        body.get("params").is_none(),
                        "universal Innertube search must omit filtered params (EgIQAQ%3D%3D disables phonetic/semantic recovery)"
                    );
                    context = body["context"].clone();
                } else {
                    assert_eq!(body, serde_json::json!({"context": context, "continuation": "page2"}));
                }
                // Page 0 mixes non-organic containers (ad, Shorts grid, Latest-from shelf,
                // artist Topic card, playlist lockup) before organic videos; page 1 repeats
                // one ID and offers another continuation.
                let range = if page == 0 { 0..7 } else { 6..16 };
                let mut items: Vec<Value> = if page == 0 {
                    vec![
                        serde_json::json!({"adSlotRenderer": {"videoRenderer": {
                            "videoId": "adSkip00001", "title": {"simpleText": "Sponsored"}, "lengthText": {"simpleText": "0:30"}
                        }}}),
                        serde_json::json!({"officialCardViewModel": {"contents": [{"lockupViewModel": {
                            "contentId": "topicCd0001", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                            "metadata": {"lockupMetadataViewModel": {"title": {"content": "Static Topic Card"}}}
                        }}]}}),
                        serde_json::json!({"shelfRenderer": {"title": {"simpleText": "Latest from Birds"}, "content": {"videoRenderer": {
                            "videoId": "shelfVid001", "title": {"simpleText": "Unrelated Podcast"}, "lengthText": {"simpleText": "1:30:00"}
                        }}}}),
                        serde_json::json!({"gridShelfViewModel": {"contents": [{"lockupViewModel": {
                            "contentId": "shortVd0001", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                            "metadata": {"lockupMetadataViewModel": {"title": {"content": "Bird Short"}}}
                        }}]}}),
                        serde_json::json!({"lockupViewModel": {
                            "contentId": "RDplaylist1", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                            "metadata": {"lockupMetadataViewModel": {"title": {"content": "Mix - Birds"}}}
                        }}),
                    ]
                } else {
                    Vec::new()
                };
                items.extend(range.map(|i| serde_json::json!({
                    "videoRenderer": {
                        "videoId": format!("vid{i:08}"),
                        "title": {"simpleText": "Birds"},
                        "lengthText": {"simpleText": "1:23"}
                    }
                })));
                items.push(serde_json::json!({"continuationItemRenderer": {
                    "continuationEndpoint": {"continuationCommand": {"token": "page2"}}
                }}));
                let payload = serde_json::json!({
                    "contents": {
                        "twoColumnSearchResultsRenderer": {
                            "primaryContents": {"sectionListRenderer": {"contents": items}},
                            "secondaryContents": {"videoRenderer": {
                                "videoId": "sidebar0001", "title": {"simpleText": "Sidebar"}, "lengthText": {"simpleText": "9:00"}
                            }}
                        }
                    }
                }).to_string();
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let provider = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let hits = provider.search("birds", 12).await.unwrap();
        assert_eq!(hits.len(), 12);
        server.await.unwrap();
        assert_eq!(hits[0].video_id, "vid00000000");
        assert_eq!(hits.last().unwrap().video_id, "vid00000011");
        assert!(hits.iter().all(|v| !matches!(
            v.video_id.as_str(),
            "adSkip00001" | "topicCd0001" | "shelfVid001" | "shortVd0001" | "sidebar0001"
        )));
    }

    #[tokio::test]
    async fn innertube_search_falls_back_to_deferred_shelves_only_when_organic_empty_and_never_ads_or_shorts() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" { break; }
                if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = len.trim().parse::<usize>().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).await.unwrap();
            let payload = serde_json::json!({
                "contents": {
                    "twoColumnSearchResultsRenderer": {
                        "primaryContents": {
                            "sectionListRenderer": {
                                "contents": [
                                    {"adSlotRenderer": {"videoRenderer": {
                                        "videoId": "adOnly00001", "title": {"simpleText": "Ad"}, "lengthText": {"simpleText": "0:30"}
                                    }}},
                                    {"reelShelfRenderer": {"videoRenderer": {
                                        "videoId": "shortOnly01", "title": {"simpleText": "Short"}, "lengthText": {"simpleText": "0:45"}
                                    }}},
                                    {"shelfRenderer": {"title": {"simpleText": "Catalog"}, "content": {"videoRenderer": {
                                        "videoId": "shelfFall01", "title": {"simpleText": "Fallback Song"}, "lengthText": {"simpleText": "3:12"}
                                    }}}}
                                ]
                            }
                        },
                        "secondaryContents": {"videoRenderer": {
                            "videoId": "sideOnly001", "title": {"simpleText": "Sidebar"}, "lengthText": {"simpleText": "4:00"}
                        }}
                    }
                }
            }).to_string();
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        });
        let provider = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let hits = provider.search("fallback melody", 5).await.unwrap();
        server.await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].video_id, "shelfFall01");
        assert_eq!(hits[0].duration_secs, 192);
    }

    #[tokio::test]
    async fn innertube_search_rejects_standalone_shorts_over_60s_and_backfills_deduplicated_videos() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut req_idx = 0usize;
            while req_idx < 2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = len.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let payload = if req_idx == 0 {
                    assert!(body.get("params").is_none());
                    serde_json::json!({
                        "contents": {
                            "twoColumnSearchResultsRenderer": {
                                "primaryContents": {
                                    "sectionListRenderer": {
                                        "contents": [{
                                            "itemSectionRenderer": {
                                                "contents": [
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "shrtLong001",
                                                            "title": {"simpleText": "Bare Short Over 60s"},
                                                            "lengthText": {"simpleText": "1:31"},
                                                            "navigationEndpoint": {
                                                                "reelWatchEndpoint": {"videoId": "shrtLong001"},
                                                                "commandMetadata": {"webCommandMetadata": {"url": "/shorts/shrtLong001"}}
                                                            },
                                                            "thumbnailOverlays": [{
                                                                "thumbnailOverlayTimeStatusRenderer": {"style": "SHORTS", "text": {"simpleText": "SHORTS"}}
                                                            }]
                                                        }
                                                    },
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "univKeep001",
                                                            "title": {"simpleText": "Canonical Universal Hit"},
                                                            "lengthText": {"simpleText": "3:05"}
                                                        }
                                                    }
                                                ]
                                            }
                                        }]
                                    }
                                }
                            }
                        }
                    })
                    .to_string()
                } else {
                    assert_eq!(body["params"], "EgIQAQ%3D%3D");
                    serde_json::json!({
                        "contents": {
                            "twoColumnSearchResultsRenderer": {
                                "primaryContents": {
                                    "sectionListRenderer": {
                                        "contents": [{
                                            "itemSectionRenderer": {
                                                "contents": [
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "univKeep001",
                                                            "title": {"simpleText": "Duplicate"},
                                                            "lengthText": {"simpleText": "3:05"}
                                                        }
                                                    },
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "backFill002",
                                                            "title": {"simpleText": "Backfill Regular Video"},
                                                            "lengthText": {"simpleText": "4:20"}
                                                        }
                                                    },
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "backFill003",
                                                            "title": {"simpleText": "Backfill Third Video"},
                                                            "lengthText": {"simpleText": "5:10"}
                                                        }
                                                    }
                                                ]
                                            }
                                        }]
                                    }
                                }
                            }
                        }
                    })
                    .to_string()
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                req_idx += 1;
            }
        });
        let provider = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let hits = provider.search("cat clips", 3).await.unwrap();
        server.await.unwrap();
        let ids: Vec<&str> = hits.iter().map(|v| v.video_id.as_str()).collect();
        assert_eq!(ids, vec!["univKeep001", "backFill002", "backFill003"]);
    }

    #[tokio::test]
    async fn innertube_search_handles_over_2mib_response_and_preserves_page0_on_page1_error() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let padding = "x".repeat(2_400_000);
            for page in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = len.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let reply = if page == 0 {
                    let payload = serde_json::json!({
                        "trackingPadding": padding,
                        "contents": [{
                            "videoRenderer": {
                                "videoId": "largeOk0001",
                                "title": {"simpleText": "Five Little Ducks"},
                                "lengthText": {"simpleText": "2:54"}
                            }
                        }, {
                            "continuationItemRenderer": {
                                "continuationEndpoint": {"continuationCommand": {"token": "failPage2"}}
                            }
                        }]
                    })
                    .to_string();
                    assert!(payload.len() > MAX_INNERTUBE_JSON_BYTES);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    )
                } else {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string()
                };
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let provider = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let hits = provider.search("five little ducks", 12).await.unwrap();
        server.await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].video_id, "largeOk0001");
    }

    #[test]
    fn lockup_metadata_command_runs_extract_channel_id_and_spell_correction_flags_are_distinct() {
        let lockup = serde_json::json!({
            "contentId": "mYlZ5aDZxFs",
            "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
            "metadata": {
                "lockupMetadataViewModel": {
                    "title": {"content": "Official Card Episode"},
                    "metadata": {
                        "contentMetadataViewModel": {
                            "metadataRows": [{
                                "metadataParts": [{
                                    "text": {
                                        "content": "Kids Public Channel",
                                        "commandRuns": [{
                                            "onTap": {
                                                "innertubeCommand": {
                                                    "browseEndpoint": {"browseId": "UCrNnk0wFBnCS1awGjq_ijGQ"}
                                                }
                                            }
                                        }]
                                    }
                                }]
                            }]
                        }
                    }
                }
            },
            "contentImage": {
                "thumbnailViewModel": {
                    "overlays": [{
                        "thumbnailBottomOverlayViewModel": {
                            "badges": [{"thumbnailBadgeViewModel": {"text": "4:05"}}]
                        }
                    }]
                }
            }
        });
        let parsed = parse_innertube_lockup_view_model(&lockup).expect("parse official-card lockup");
        assert_eq!(parsed.video_id, "mYlZ5aDZxFs");
        assert_eq!(parsed.channel, "Kids Public Channel");
        assert_eq!(parsed.channel_id.as_deref(), Some("UCrNnk0wFBnCS1awGjq_ijGQ"));
        assert_eq!(parsed.duration_secs, 245);

        // Kids Mode negative controls: secondary row, secondary part, nonzero startIndex, or
        // multi-channel collaborator commandRuns must NEVER inherit a collaborator's channel ID.
        for bad_rows in [
            serde_json::json!([
                {"metadataParts": [{"text": {"content": "Unknown Uploader"}}]},
                {"metadataParts": [{"text": {"content": "Featured", "commandRuns": [
                    {"onTap": {"innertubeCommand": {"browseEndpoint": {"browseId": "UCrNnk0wFBnCS1awGjq_ijGQ"}}}}
                ]}}]}
            ]),
            serde_json::json!([
                {"metadataParts": [
                    {"text": {"content": "Unknown Uploader"}},
                    {"text": {"content": "Collaborator", "commandRuns": [
                        {"onTap": {"innertubeCommand": {"browseEndpoint": {"browseId": "UCrNnk0wFBnCS1awGjq_ijGQ"}}}}
                    ]}}
                ]}
            ]),
            serde_json::json!([
                {"metadataParts": [{"text": {"content": "Unknown feat. Kids", "commandRuns": [
                    {"startIndex": 14, "onTap": {"innertubeCommand": {"browseEndpoint": {"browseId": "UCrNnk0wFBnCS1awGjq_ijGQ"}}}}
                ]}}]}
            ]),
            serde_json::json!([
                {"metadataParts": [{"text": {"content": "Channel A & Channel B", "commandRuns": [
                    {"startIndex": 0, "onTap": {"innertubeCommand": {"browseEndpoint": {"browseId": "UCrNnk0wFBnCS1awGjq_ijGQ"}}}},
                    {"startIndex": 12, "onTap": {"innertubeCommand": {"browseEndpoint": {"browseId": "UCotherChannel0000000001"}}}}
                ]}}]}
            ]),
        ] {
            let mut collab = lockup.clone();
            collab["metadata"]["lockupMetadataViewModel"]["metadata"]["contentMetadataViewModel"]["metadataRows"] = bad_rows;
            let p = parse_innertube_lockup_view_model(&collab).unwrap();
            assert_eq!(p.channel_id, None, "must fail closed on non-owner channel metadata");
        }

        // Overlay-only Short lockup (>60s, time-status style=SHORTS) must be rejected in search.
        let short_lockup = serde_json::json!({
            "lockupViewModel": {
                "contentId": "shrtLock001",
                "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "Long Overlay Short"}}},
                "contentImage": {
                    "thumbnailViewModel": {
                        "overlays": [{
                            "thumbnailOverlayTimeStatusRenderer": {
                                "style": "SHORTS",
                                "text": {"simpleText": "1:31"}
                            }
                        }]
                    }
                }
            }
        });
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut shorts_skipped = 0usize;
        let mut duration_skipped = 0usize;
        collect_innertube_search_videos_depth(
            &short_lockup,
            SearchVideoFilter {
                limit: 5,
                require_duration: false,
            },
            0,
            false,
            &mut seen,
            &mut out,
            &mut shorts_skipped,
            &mut duration_skipped,
        );
        assert!(out.is_empty());
        assert_eq!(shorts_skipped, 1);

        assert_eq!(
            detect_innertube_spell_correction(&serde_json::json!({"showingResultsForRenderer": {}}), 0),
            (true, false)
        );
        assert_eq!(
            detect_innertube_spell_correction(&serde_json::json!({"includingResultsForRenderer": {}}), 0),
            (true, false)
        );
        assert_eq!(
            detect_innertube_spell_correction(&serde_json::json!({"didYouMeanRenderer": {}}), 0),
            (false, true)
        );
    }

    #[tokio::test]
    async fn innertube_provider_parses_search_oembed_and_increments_launch_revision() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("POST /youtubei/v1/search") {
                        assert!(req.contains("User-Agent: Mozilla/5.0") || req.contains("user-agent: Mozilla/5.0"));
                        (
                            "200 OK",
                            serde_json::json!({
                                "contents": {
                                    "twoColumnSearchResultsRenderer": {
                                        "primaryContents": {
                                            "sectionListRenderer": {
                                                "contents": [{
                                                    "itemSectionRenderer": {
                                                        "contents": [
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "bad",
                                                                    "title": { "runs": [{ "text": "Invalid ID" }] },
                                                                    "lengthText": { "simpleText": "1:00" }
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "emptyTitle1",
                                                                    "title": { "runs": [{ "text": "   " }] },
                                                                    "lengthText": { "simpleText": "2:00" }
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "liveStream1",
                                                                    "title": { "runs": [{ "text": "24/7 Nursery Rhymes Live" }] },
                                                                    "badges": [{ "metadataBadgeRenderer": { "style": "BADGE_STYLE_TYPE_LIVE_NOW", "label": "LIVE" } }]
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "e_04-95_M-k",
                                                                    "title": { "runs": [{ "text": "Wheels on the Bus" }, { "text": " | Kids Songs" }] },
                                                                    "ownerText": { "runs": [{ "text": "Super Simple Songs" }] },
                                                                    "lengthText": { "simpleText": "3:48" }
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "longVid1234",
                                                                    "title": { "runs": [{ "text": "Long Nursery Mix" }] },
                                                                    "longBylineText": { "runs": [{ "text": "Cozy Kids" }] },
                                                                    "lengthText": { "simpleText": "1:02:03" }
                                                                }
                                                            }
                                                        ]
                                                    }
                                                }]
                                            }
                                        }
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("GET /oembed?") && first.contains("directVid99") {
                        (
                            "200 OK",
                            serde_json::json!({
                                "title": "Direct Watch Video",
                                "author_name": "Direct Channel",
                                "thumbnail_url": "https://i.ytimg.com/vi/directVid99/hqdefault.jpg"
                            })
                            .to_string(),
                        )
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let provider = HttpYouTubeInnertubeProvider::new(format!("http://{addr}"), None).unwrap();
        let yt = YouTubeService::with_backend(Arc::new(provider), YouTubeViewerBackend::WpeTv, None)
            .unwrap();
        assert!(yt.is_configured());
        assert_eq!(yt.launch_revision(), 0);

        let hits = yt.search("Wheels on the Bus", 5).await.unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].video_id, "e_04-95_M-k");
        assert_eq!(hits[0].title, "Wheels on the Bus | Kids Songs");
        assert_eq!(hits[0].channel, "Super Simple Songs");
        assert_eq!(hits[0].duration_secs, 228);
        assert_eq!(
            hits[0].thumb_url,
            "https://i.ytimg.com/vi/e_04-95_M-k/hqdefault.jpg"
        );
        assert_eq!(hits[1].video_id, "longVid1234");
        assert_eq!(hits[1].channel, "Cozy Kids");
        assert_eq!(hits[1].duration_secs, 3723);

        let opened = yt.open(Some("wheels on the bus"));
        assert_eq!(yt.launch_revision(), 1);
        assert_eq!(
            opened.viewer_url.as_deref(),
            Some("https://www.youtube.com/tv#/search?q=wheels+on+the+bus")
        );

        let playing = yt.play(None, Some("Wheels on the Bus")).await.unwrap();
        assert_eq!(yt.launch_revision(), 2);
        assert_eq!(playing.video_id.as_deref(), Some("e_04-95_M-k"));
        assert_eq!(
            playing.viewer_url.as_deref(),
            Some("https://www.youtube.com/tv?v=e_04-95_M-k")
        );

        let direct = yt.play(Some("directVid99"), None).await.unwrap();
        assert_eq!(yt.launch_revision(), 3);
        assert_eq!(direct.title.as_deref(), Some("Direct Watch Video"));
        assert_eq!(direct.channel.as_deref(), Some("Direct Channel"));
        assert_eq!(
            direct.viewer_url.as_deref(),
            Some("https://www.youtube.com/tv?v=directVid99")
        );
    }

    #[tokio::test]
    async fn youtube_service_preserves_viewer_backend_on_stop_and_rejects_bad_ids() {
        let yt = YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::MpvYtDlp,
            None,
        )
        .unwrap();
        assert_eq!(yt.playback_state().viewer_backend, YouTubeViewerBackend::MpvYtDlp);

        let invalid = yt.play(Some("../bad"), None).await.unwrap_err();
        assert!(invalid.contains("invalid YouTube video_id"));

        let playing = yt.play(Some("qkLullaby02"), None).await.unwrap();
        assert_eq!(playing.viewer_backend, YouTubeViewerBackend::MpvYtDlp);
        assert_eq!(
            playing.viewer_url.as_deref(),
            Some("https://www.youtube.com/watch?v=qkLullaby02")
        );

        let stopped = yt.control("stop", None).unwrap();
        assert_eq!(stopped.status, YouTubeStatus::Idle);
        assert_eq!(stopped.viewer_backend, YouTubeViewerBackend::MpvYtDlp);
    }

    #[test]
    fn innertube_parser_skips_live_runs_and_bounds_json_depth() {
        let live_runs = serde_json::json!({
            "videoId": "liveRuns123",
            "title": { "runs": [{ "text": "24/7 Live" }] },
            "lengthText": { "simpleText": "0:00" },
            "thumbnailOverlays": [{
                "thumbnailOverlayTimeStatusRenderer": {
                    "text": { "runs": [{ "text": "LIVE" }] }
                }
            }]
        });
        assert!(parse_innertube_video_renderer(&live_runs).is_none());

        // Deeply nested JSON beyond MAX_INNERTUBE_JSON_DEPTH must terminate cleanly without stack overflow.
        let mut nested = serde_json::json!({
            "videoRenderer": {
                "videoId": "deepVid1234",
                "title": { "simpleText": "Deep" },
                "lengthText": { "simpleText": "1:00" }
            }
        });
        for _ in 0..(MAX_INNERTUBE_JSON_DEPTH + 16) {
            nested = serde_json::json!([nested]);
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        collect_innertube_videos_depth(&nested, 5, 0, &mut seen, &mut out);
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn native_gstreamer_play_fails_truthfully_when_player_offline() {
        let yt = YouTubeService::with_fixture();
        assert!(yt.viewer_ready());
        assert_eq!(yt.viewer_backend(), YouTubeViewerBackend::NativeGStreamer);
        yt.set_viewer_ready(false);
        let err = yt
            .play(None, Some("lullaby"))
            .await
            .expect_err("offline NativeGStreamer player must reject youtube.play");
        assert!(
            err.contains("offline"),
            "unexpected error message: {err}"
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(yt.launch_revision(), 0);

        yt.set_viewer_ready(true);
        let ok = yt.play(None, Some("lullaby")).await.unwrap();
        assert_eq!(ok.status, YouTubeStatus::Playing);
        assert_eq!(yt.launch_revision(), 1);
    }

    #[test]
    fn viewer_backend_parses_legacy_wpe_tv_toml_alias_as_native_gstreamer() {
        let parsed: YouTubeViewerBackend = serde_json::from_str("\"wpe_tv\"").unwrap();
        assert_eq!(parsed, YouTubeViewerBackend::NativeGStreamer);
        assert_eq!(parsed.as_str(), "native_gstreamer");
        assert_eq!(YouTubeViewerBackend::WpeTv, YouTubeViewerBackend::NativeGStreamer);
        for backend in [
            YouTubeViewerBackend::NativeGStreamer,
            YouTubeViewerBackend::CatTube,
            YouTubeViewerBackend::MpvYtDlp,
        ] {
            let encoded = serde_json::to_string(&backend).unwrap();
            assert_eq!(encoded, format!("\"{}\"", backend.as_str()));
            let decoded: YouTubeViewerBackend = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, backend);
        }
    }

    #[test]
    fn innertube_parser_supports_grid_compact_and_lockup_renderers() {
        let payload = serde_json::json!({
            "items": [
                {
                    "gridVideoRenderer": {
                        "videoId": "gridVid1234",
                        "title": { "simpleText": "Grid Ducks" },
                        "shortBylineText": { "runs": [{ "text": "Pond Grid" }] },
                        "lengthText": { "simpleText": "2:05" }
                    }
                },
                {
                    "compactVideoRenderer": {
                        "videoId": "compVid1234",
                        "title": { "runs": [{ "text": "Compact Duck" }] },
                        "longBylineText": { "runs": [{ "text": "Small Stream" }] },
                        "thumbnailOverlays": [{
                            "thumbnailOverlayTimeStatusRenderer": {
                                "text": { "simpleText": "4:12" }
                            }
                        }]
                    }
                },
                {
                    "lockupViewModel": {
                        "contentId": "lockVid1234",
                        "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                        "metadata": {
                            "lockupMetadataViewModel": {
                                "title": { "content": "Lockup Lullaby" },
                                "metadata": {
                                    "contentMetadataViewModel": {
                                        "metadataRows": [{
                                            "metadataParts": [{ "text": { "content": "Calm Pond" } }]
                                        }]
                                    }
                                }
                            }
                        },
                        "contentImage": {
                            "thumbnailViewModel": {
                                "image": {
                                    "sources": [{ "url": "https://i.ytimg.com/vi/lockVid1234/hqdefault.jpg", "width": 480 }]
                                },
                                "overlays": [{
                                    "thumbnailOverlayBadgeViewModel": {
                                        "thumbnailBadges": [{
                                            "thumbnailBadgeViewModel": { "text": "7:30" }
                                        }]
                                    }
                                }]
                            }
                        }
                    }
                }
            ]
        });
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        collect_innertube_videos_depth(&payload, 10, 0, &mut seen, &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].video_id, "gridVid1234");
        assert_eq!(out[0].duration_secs, 125);
        assert_eq!(out[1].video_id, "compVid1234");
        assert_eq!(out[1].duration_secs, 252);
        assert_eq!(out[2].video_id, "lockVid1234");
        assert_eq!(out[2].title, "Lockup Lullaby");
        assert_eq!(out[2].channel, "Calm Pond");
        assert_eq!(out[2].duration_secs, 450);
    }

    async fn read_full_http_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 2048];
        let header_end = loop {
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return String::from_utf8_lossy(&buf).into_owned(),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    if buf.len() >= 64 * 1024 {
                        return String::from_utf8_lossy(&buf).into_owned();
                    }
                }
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let content_len = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0)
            .min(64 * 1024);
        let body_start = header_end + 4;
        while buf.len().saturating_sub(body_start) < content_len {
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn range_header(request: &str) -> Option<&str> {
        request
            .lines()
            .take_while(|line| !line.is_empty())
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("range").then(|| value.trim())
            })
    }

    #[tokio::test]
    async fn resolve_media_streams_prefers_visionos_falls_back_through_ladder_and_prefers_audio_url()
    {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let seen_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen_requests);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let seen_c = Arc::clone(&seen_c);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    seen_c.lock().unwrap().push(req.clone());
                    let is_vision_direct = req.contains("\"vIsIoN12345\"");
                    let is_split_only = req.contains("\"sPlItOnly12\"");
                    let body_json = if is_vision_direct && req.contains("\"VISIONOS\"") {
                        serde_json::json!({
                            "responseContext": { "visitorData": "CgtVisionVisitorData123%3D%3D" },
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Vision Mix", "lengthSeconds": "90" },
                            "streamingData": {
                                "formats": [{
                                    "itag": 18,
                                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                    "height": 360,
                                    "bitrate": 400_000,
                                    "url": "https://rr1.googlevideo.com/vision-muxed-18"
                                }]
                            }
                        })
                    } else if is_split_only && req.contains("\"VISIONOS\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Split Audio", "lengthSeconds": "120" },
                            "playerConfig": { "audioConfig": { "perceptualLoudnessDb": 6.0 } },
                            "streamingData": {
                                "adaptiveFormats": [
                                    {
                                        "itag": 136,
                                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                        "height": 720,
                                        "fps": 30,
                                        "bitrate": 1_200_000,
                                        "url": "https://rr1.googlevideo.com/split-v"
                                    },
                                    {
                                        "itag": 140,
                                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                        "bitrate": 128_000,
                                        "url": "https://rr1.googlevideo.com/split-aac"
                                    }
                                ]
                            }
                        })
                    } else if req.contains("\"VISIONOS\"") || req.contains("\"IOS_PRODUCER\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "Sign in required" }
                        })
                    } else if !is_vision_direct && req.contains("\"ANDROID_KIDS\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": {
                                "title": "Duck Symphony",
                                "lengthSeconds": "245"
                            },
                            "playerConfig": { "audioConfig": { "loudnessDb": 6.0 } },
                            "streamingData": {
                                "adaptiveFormats": [
                                    {
                                        "itag": 248,
                                        "mimeType": "video/webm; codecs=\"vp9\"",
                                        "height": 1080,
                                        "fps": 30,
                                        "bitrate": 2_500_000,
                                        "url": "https://rr1.googlevideo.com/vp9-1080"
                                    },
                                    {
                                        "itag": 136,
                                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                        "height": 720,
                                        "fps": 30,
                                        "bitrate": 1_200_000,
                                        "url": "https://rr1.googlevideo.com/h264-720p30"
                                    },
                                    {
                                        "itag": 140,
                                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                        "bitrate": 128_000,
                                        "url": "https://rr1.googlevideo.com/aac-128"
                                    },
                                    {
                                        "itag": 999,
                                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                        "height": 720,
                                        "fps": 30,
                                        "bitrate": 9_000_000,
                                        "url": "https://metadata.google.internal/evil-ssrf"
                                    }
                                ],
                                "formats": [
                                    {
                                        "itag": 18,
                                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                        "height": 360,
                                        "bitrate": 400_000,
                                        "url": "https://rr1.googlevideo.com/muxed-360"
                                    }
                                ]
                            }
                        })
                    } else {
                        serde_json::json!({ "playabilityStatus": { "status": "ERROR" } })
                    };
                    let bytes = serde_json::to_vec(&body_json).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let yt = YouTubeService::with_fixture()
            .with_state_dir(dir.path().to_path_buf())
            .with_innertube_base_url(&base_url)
            .unwrap();
        let resolved_vision = yt.resolve_media_streams("vIsIoN12345").await.unwrap();
        assert_eq!(
            resolved_vision.muxed_url.as_deref(),
            Some("https://rr1.googlevideo.com/vision-muxed-18")
        );
        assert_eq!(resolved_vision.user_agent.as_deref(), Some(YOUTUBE_VISIONOS_UA));
        assert_eq!(resolved_vision.client_name.as_deref(), Some("VISIONOS"));
        assert_eq!(resolved_vision.loudness_gain_milli, 1000);

        // Next call must carry persisted X-Goog-Visitor-Id and traverse VISIONOS -> IOS_PRODUCER -> ANDROID_KIDS.
        let resolved = yt.resolve_media_streams("dQw4w9WgXcQ").await.unwrap();
        assert_eq!(
            resolved.video_url.as_deref(),
            Some("https://rr1.googlevideo.com/h264-720p30")
        );
        assert_eq!(
            resolved.audio_url.as_deref(),
            Some("https://rr1.googlevideo.com/aac-128")
        );
        assert_eq!(
            resolved.muxed_url.as_deref(),
            Some("https://rr1.googlevideo.com/muxed-360")
        );
        assert_eq!(resolved.duration_secs, Some(245));
        assert_eq!(resolved.title.as_deref(), Some("Duck Symphony"));
        assert_eq!(resolved.user_agent.as_deref(), Some(YOUTUBE_ANDROID_KIDS_UA));
        assert_eq!(resolved.client_name.as_deref(), Some("ANDROID_KIDS"));
        assert_eq!(resolved.loudness_gain_milli, 501);

        // Verify ladder order & InnerTube client headers on dQw4w9WgXcQ requests.
        let dq_reqs: Vec<String> = seen_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("\"dQw4w9WgXcQ\""))
            .cloned()
            .collect();
        assert_eq!(dq_reqs.len(), 3);
        let lower0 = dq_reqs[0].to_ascii_lowercase();
        let lower1 = dq_reqs[1].to_ascii_lowercase();
        let lower2 = dq_reqs[2].to_ascii_lowercase();
        assert!(dq_reqs[0].contains("\"VISIONOS\""));
        assert!(lower0.contains("x-youtube-client-name: 101"));
        assert!(lower0.contains("x-youtube-client-version: 1.02"));
        assert!(lower0.contains("x-goog-visitor-id: cgtvisionvisitordata123%3d%3d"));
        assert!(dq_reqs[1].contains("\"IOS_PRODUCER\""));
        assert!(lower1.contains("x-youtube-client-name: 92"));
        assert!(dq_reqs[2].contains("\"ANDROID_KIDS\""));
        assert!(lower2.contains("x-youtube-client-name: 18"));
        assert!(lower2.contains("x-youtube-client-version: 7.36.1"));

        // YouTubeAudioStreamResolver prefers audio-only adaptive audio_url over muxed_url.
        let audio_only =
            crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "dQw4w9WgXcQ")
                .await
                .unwrap();
        assert_eq!(audio_only.audio_url, "https://rr1.googlevideo.com/aac-128");
        assert_eq!(audio_only.duration_secs, Some(245));
        assert_eq!(audio_only.user_agent.as_deref(), Some(YOUTUBE_ANDROID_KIDS_UA));
        assert_eq!(audio_only.loudness_gain_milli, 501);

        let audio_split =
            crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "sPlItOnly12")
                .await
                .unwrap();
        assert_eq!(audio_split.audio_url, "https://rr1.googlevideo.com/split-aac");
        assert_eq!(audio_split.duration_secs, Some(120));
        assert_eq!(audio_split.user_agent.as_deref(), Some(YOUTUBE_VISIONOS_UA));
        assert_eq!(audio_split.loudness_gain_milli, 501);
    }

    #[test]
    fn lounge_payload_parser_extracts_browserchannel_commands() {
        let frame1 = "[[0,[\"c\",\"sid-abc123\",\"\",8]],[1,[\"S\",\"gsess-xyz\"]]]";
        let frame2 = "[[2,[\"setPlaylist\",{\"videoId\":\"dQw4w9WgXcQ\",\"currentTime\":\"15.8\",\"listId\":\"PL123\"}]],[3,[\"seekTo\",{\"newTime\":42}]],[4,[\"pause\"]],[5,[\"play\"]],[6,[\"stopVideo\"]]]";
        let payload = format!("{}\n{}{}\n{}", frame1.len(), frame1, frame2.len(), frame2);
        let (aid, cmds) = parse_lounge_payload(&payload);
        assert_eq!(aid, 6);
        assert_eq!(
            cmds,
            vec![
                YouTubeLoungeCommand::SessionInit {
                    sid: "sid-abc123".into()
                },
                YouTubeLoungeCommand::GSessionId {
                    gsessionid: "gsess-xyz".into()
                },
                YouTubeLoungeCommand::SetPlaylist {
                    video_id: "dQw4w9WgXcQ".into(),
                    current_time_secs: 15,
                    playlist: YouTubeCastPlaylist {
                        list_id: Some("PL123".into()),
                        ..Default::default()
                    },
                },
                YouTubeLoungeCommand::SeekTo { position_secs: 42 },
                YouTubeLoungeCommand::Pause,
                YouTubeLoungeCommand::Play,
                YouTubeLoungeCommand::StopVideo,
            ]
        );
    }

    #[test]
    fn drain_lounge_frames_handles_split_chunks_utf8_lengths_and_video_ids_fallback() {
        let mut buf = String::new();
        let frame_a = "[[2,[\"loungeStatus\",{\"name\":\"Quack 🦆\"}]]\n,[3,[\"getNowPlaying\"]]\n]";
        let utf16_len = frame_a.encode_utf16().count();
        let full_a = format!("{utf16_len}\n{frame_a}");

        // Feed length prefix split across chunks, then partial JSON, then remainder.
        buf.push_str(&full_a[..1]);
        assert_eq!(drain_lounge_frames(&mut buf), (0, vec![]));
        buf.push_str(&full_a[1..18]);
        assert_eq!(drain_lounge_frames(&mut buf), (0, vec![]));
        buf.push_str(&full_a[18..]);
        let (aid, cmds) = drain_lounge_frames(&mut buf);
        assert_eq!(aid, 3);
        assert_eq!(cmds, vec![YouTubeLoungeCommand::GetNowPlaying]);
        assert!(buf.trim().is_empty());

        // `setPlaylist` without `videoId` falls back to `videoIds[currentIndex]`.
        let frame_b = "[[4,[\"setPlaylist\",{\"videoIds\":\"aaa11111111,dQw4w9WgXcQ\",\"currentIndex\":\"1\",\"currentTime\":242.4,\"listId\":\"RD123\"}]],[5,[\"setVolume\",{\"volume\":\"45\",\"delta\":\"-5\"}]],[6,[\"getVolume\"]]]";
        buf.push_str(&format!("{}\n{}", frame_b.len(), frame_b));
        let (aid_b, cmds_b) = drain_lounge_frames(&mut buf);
        assert_eq!(aid_b, 6);
        assert_eq!(
            cmds_b,
            vec![
                YouTubeLoungeCommand::SetPlaylist {
                    video_id: "dQw4w9WgXcQ".into(),
                    current_time_secs: 242,
                    playlist: YouTubeCastPlaylist {
                        list_id: Some("RD123".into()),
                        index: 1,
                        entries: vec![(0, "aaa11111111".into()), (1, "dQw4w9WgXcQ".into())].into(),
                    },
                },
                YouTubeLoungeCommand::SetVolume {
                    volume: Some(45),
                    delta: Some(-5),
                    muted: None,
                },
                YouTubeLoungeCommand::GetVolume,
            ]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn lounge_now_playing_form_sends_now_playing_and_state_change_with_incrementing_ofs() {
        let mut session = YouTubeLoungeBindSession {
            sid: "sid-1".into(),
            gsessionid: "gsess-1".into(),
            next_aid: 4,
            rid: 2,
            ofs: 0,
        };
        let idle = YouTubePlaybackState::default();
        let body_idle = build_lounge_now_playing_form(&mut session, &idle, None, false);
        assert!(body_idle.contains("count=2"));
        assert!(body_idle.contains("ofs=0"));
        assert!(body_idle.contains("req0__sc=nowPlaying"));
        assert!(body_idle.contains("req1__sc=onStateChange"));
        assert!(body_idle.contains("req1_state=0"));
        assert_eq!(session.ofs, 2);

        let playing = YouTubePlaybackState {
            status: YouTubeStatus::Playing,
            video_id: Some("dQw4w9WgXcQ".into()),
            position_secs: 242,
            duration_secs: 906,
            ..Default::default()
        };
        let body_buf = build_lounge_now_playing_form(&mut session, &playing, Some("PL_CAST"), true);
        assert!(body_buf.contains("ofs=2"));
        assert!(body_buf.contains("req0_state=3"));
        assert!(body_buf.contains("req1_state=3"));
        assert_eq!(session.ofs, 4);

        let body_play =
            build_lounge_now_playing_form(&mut session, &playing, Some("PL_CAST"), false);
        assert!(body_play.contains("count=2"));
        assert!(body_play.contains("ofs=4"));
        assert!(body_play.contains("req0__sc=nowPlaying"));
        assert!(body_play.contains("req0_videoId=dQw4w9WgXcQ"));
        assert!(body_play.contains("req0_listId=PL_CAST"));
        assert!(body_play.contains("req0_currentTime=242"));
        assert!(body_play.contains("req0_duration=906"));
        assert!(body_play.contains("req0_state=1"));
        assert!(body_play.contains("req1__sc=onStateChange"));
        assert!(body_play.contains("req1_state=1"));
        assert_eq!(session.ofs, 6);

        let body_vol = build_lounge_volume_form(&mut session, 45, false);
        assert!(body_vol.contains("count=1"));
        assert!(body_vol.contains("ofs=6"));
        assert!(body_vol.contains("req0__sc=onVolumeChanged"));
        assert!(body_vol.contains("req0_volume=45"));
        assert!(body_vol.contains("req0_muted=false"));
        assert_eq!(session.ofs, 7);
    }

    #[test]
    fn youtube_playback_state_deserializes_legacy_json_with_autoplay_default_true() {
        let legacy = serde_json::json!({
            "status": "playing",
            "viewer_backend": "native_gstreamer",
            "viewer_url": "https://www.youtube.com/tv?v=dQw4w9WgXcQ",
            "video_id": "dQw4w9WgXcQ",
            "title": "Test",
            "channel": "Chan",
            "duration_secs": 120,
            "position_secs": 10,
            "thumb_url": null
        });
        let st: YouTubePlaybackState = serde_json::from_value(legacy).unwrap();
        assert!(st.autoplay_next);
        assert!(st.up_next.is_empty());
        assert_eq!(st.eos_countdown_secs, None);
    }

    #[tokio::test]
    async fn resolve_media_streams_rejects_403_probe_falls_back_to_ytdlp_and_caches() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    let reply = if first.starts_with("POST /youtubei/v1/player") {
                        let body = serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Probe 403", "lengthSeconds": "60" },
                            "streamingData": {
                                "formats": [{
                                    "itag": 18,
                                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                    "height": 360,
                                    "bitrate": 400_000,
                                    "url": format!("http://{addr}/cdn-403")
                                }]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /cdn-403") {
                        assert_eq!(range_header(&req), Some("bytes=0-"));
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else if first.starts_with("GET /cdn-206") {
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
                            .to_string()
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
                            .to_string()
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();
        let loopback_policy = youtube_ssrf_policy(true);
        for (status, accepted) in [(206, true), (200, true), (403, false)] {
            let url = format!("{base_url}/cdn-{status}");
            let probe =
                probe_stream_url(&yt.http, &url, None, loopback_policy, "VISIONOS", "muxed");
            assert_eq!(probe.await.is_ok(), accepted);
        }

        let dir = std::env::temp_dir().join(format!("quack-ytdlp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let qjs_path = dir.join("qjs");
        std::fs::write(&qjs_path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&qjs_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ytdlp_path = dir.join("mock-yt-dlp");
        let args_log = dir.join("args.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'https://metadata.google.internal/ssrf-blocked\\nhttps://rr1.googlevideo.com/ytdlp-v\\nhttps://rr1.googlevideo.com/ytdlp-a\\n'\n",
            args_log.display()
        );
        std::fs::write(&ytdlp_path, script).unwrap();
        std::fs::set_permissions(&ytdlp_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let resolved = yt
            .resolve_media_streams_inner(
                "dQw4w9WgXcQ",
                Some(ytdlp_path.to_str().unwrap()),
                Some(&qjs_path),
            )
            .await
            .unwrap();
        assert_eq!(
            resolved.video_url.as_deref(),
            Some("https://rr1.googlevideo.com/ytdlp-v")
        );
        assert_eq!(
            resolved.audio_url.as_deref(),
            Some("https://rr1.googlevideo.com/ytdlp-a")
        );
        let logged = std::fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("--no-config"));
        assert!(logged.contains("--no-playlist"));
        assert!(logged.contains("-g"));
        assert!(logged.contains(&format!("quickjs:{}", qjs_path.display())));

        // Remove mock script and confirm second resolve serves from 600s cache.
        std::fs::remove_file(&ytdlp_path).unwrap();
        let cached = yt
            .resolve_media_streams_inner("dQw4w9WgXcQ", Some("/nonexistent/yt-dlp"), None)
            .await
            .unwrap();
        assert_eq!(cached, resolved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn seek_delta_survives_stale_progress_until_target_or_expiry() {
        let yt = YouTubeService::with_fixture();
        assert_eq!(yt.browse_category(), "All");
        let id = Some("qkDuckSng01");
        yt.play(id, None).await.unwrap();
        yt.control("seek_delta", Some(10)).unwrap();
        yt.update_playback_progress(id, Some(1), Some(180), None, None);
        assert_eq!(yt.playback_state().position_secs, 10);
        yt.update_playback_progress(id, Some(9), None, None, None);
        assert_eq!(yt.playback_state().position_secs, 9);
        yt.update_playback_progress(id, Some(4), None, None, None);
        assert_eq!(yt.playback_state().position_secs, 4);
        yt.control("seek", Some(70)).unwrap();
        yt.playback.lock().unwrap().pending_seek = Some((70, Instant::now()));
        yt.update_playback_progress(id, Some(5), None, None, None);
        assert_eq!(yt.playback_state().position_secs, 5);
    }

    #[tokio::test]
    async fn control_supports_seek_delta_next_previous_and_autoplay_actions() {
        let yt = YouTubeService::with_fixture();
        let _ = yt.search("duck", 5).await.unwrap();
        let first = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        assert_eq!(first.video_id.as_deref(), Some("qkDuckSng01"));
        assert!(!yt.has_previous_video());

        // seek_delta clamps to [0, duration_secs]
        let s1 = yt.control("seek_delta", Some(30)).unwrap();
        assert_eq!(s1.position_secs, 30);
        let s2 = yt.control("seek_delta", Some(-10)).unwrap();
        assert_eq!(s2.position_secs, 20);
        let s3 = yt.control("seek_delta", Some(-999)).unwrap();
        assert_eq!(s3.position_secs, 0);
        let s4 = yt.control("seek_delta", Some(99_999)).unwrap();
        assert_eq!(s4.position_secs, first.duration_secs);

        let rev_before = yt.launch_revision();
        yt.set_up_next(vec![
            YouTubeVideo {
                category: String::new(),
                video_id: "qkLullaby02".into(),
                title: "Lullaby".into(),
                channel: "Quiet".into(),
                channel_id: None,
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: String::new(),
                video_id: "qkPasta0003".into(),
                title: "Pasta".into(),
                channel: "Kitchen".into(),
                channel_id: None,
                duration_secs: 612,
                thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
            },
        ]);
        assert_eq!(yt.peek_next_video().unwrap().video_id, "qkLullaby02");

        let next = yt.control("next", None).unwrap();
        assert_eq!(next.video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(yt.launch_revision(), rev_before + 1);
        assert!(yt.has_previous_video());
        assert_eq!(yt.peek_next_video().unwrap().video_id, "qkPasta0003");

        let prev = yt.control("previous", None).unwrap();
        assert_eq!(prev.video_id.as_deref(), Some("qkDuckSng01"));
        assert_eq!(yt.launch_revision(), rev_before + 2);
        assert!(!yt.has_previous_video());
        assert_eq!(yt.peek_next_video().unwrap().video_id, "qkLullaby02");

        yt.set_eos_countdown(Some(4));
        assert_eq!(yt.playback_state().eos_countdown_secs, Some(4));
        let cancelled = yt.control("cancel_autoplay", None).unwrap();
        assert_eq!(cancelled.eos_countdown_secs, None);
        assert!(cancelled.autoplay_next);

        let toggled = yt.control("toggle_autoplay", None).unwrap();
        assert!(!toggled.autoplay_next);
        let on = yt.control("autoplay_on", None).unwrap();
        assert!(on.autoplay_next);
        let off = yt.control("autoplay_off", None).unwrap();
        assert!(!off.autoplay_next);
    }

    #[tokio::test]
    async fn fetch_up_next_extracts_lockup_and_compact_renderers_excluding_watched_videos() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("POST /youtubei/v1/next") {
                        (
                            "200 OK",
                            serde_json::json!({
                                "contents": {
                                    "twoColumnWatchNextResults": {
                                        "secondaryResults": {
                                            "secondaryResults": {
                                                "results": [
                                                    {
                                                        "compactVideoRenderer": {
                                                            "videoId": "qkLullaby02",
                                                            "title": { "simpleText": "Current Video Should Exclude" },
                                                            "lengthText": { "simpleText": "3:00" }
                                                        }
                                                    },
                                                    {
                                                        "compactVideoRenderer": {
                                                            "videoId": "qkDuckSng01",
                                                            "title": { "simpleText": "History Video Should Exclude" },
                                                            "lengthText": { "simpleText": "2:00" }
                                                        }
                                                    },
                                                    {
                                                        "compactVideoRenderer": {
                                                            "videoId": "nextFresh01",
                                                            "title": { "simpleText": "Fresh Up Next" },
                                                            "longBylineText": { "runs": [{ "text": "Fresh Channel" }] },
                                                            "lengthText": { "simpleText": "4:20" }
                                                        }
                                                    },
                                                    {
                                                        "lockupViewModel": next_lockup("nextFresh02", Some("5:21"))
                                                    },
                                                    {
                                                        "lockupViewModel": next_lockup("nextFresh03", None)
                                                    }
                                                ]
                                            }
                                        }
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();

        let up_next = yt.fetch_up_next("qkLullaby02").await;
        assert_eq!(up_next.len(), 3);
        assert_eq!(up_next[0].video_id, "nextFresh01");
        assert_eq!(up_next[0].title, "Fresh Up Next");
        assert_eq!(up_next[0].channel, "Fresh Channel");
        assert_eq!(up_next[0].duration_secs, 260);
        assert_eq!(up_next[1].video_id, "nextFresh02");
        assert_eq!(up_next[1].duration_secs, 321);
        assert_eq!(up_next[2].video_id, "nextFresh03");
        assert_eq!(up_next[2].duration_secs, 0);
    }

    fn next_lockup(id: &str, badge_text: Option<&str>) -> Value {
        serde_json::json!({
            "contentId": id,
            "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
            "metadata": { "lockupMetadataViewModel": { "title": { "content": "Related Video" } } },
            "contentImage": { "thumbnailViewModel": { "overlays": [{
                "thumbnailBottomOverlayViewModel": { "badges": badge_text.into_iter().map(|text| {
                    serde_json::json!({ "thumbnailBadgeViewModel": { "text": text } })
                }).collect::<Vec<_>>() }
            }] } }
        })
    }

    async fn native_next_fixture(status: &'static str, value: Value) -> YouTubeService {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = value.to_string();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        YouTubeService::with_fixture().with_innertube_base_url(&base).unwrap()
    }

    #[tokio::test]
    async fn native_next_promotes_playable_autoplay_target_before_truncating() {
        let mut rows: Vec<_> = (0..10).map(|i| serde_json::json!({
            "lockupViewModel": next_lockup(&format!("otherVid{i:03}"), Some("24:53"))
        })).collect();
        rows.push(serde_json::json!({"compactVideoRenderer": {
            "videoId": "nextFresh01", "title": {"simpleText": "Selected"},
            "lengthText": {"simpleText": "3:48"},
            "shortBylineText": {"simpleText": "Studio"}
        }}));
        let yt = native_next_fixture("200 OK", serde_json::json!({
            "contents": {"twoColumnWatchNextResults": {
                "autoplay": {"autoplay": {"sets": [{"autoplayVideo": {
                    "watchEndpoint": {"videoId": "nextFresh01"}
                }}]}},
                "secondaryResults": {"secondaryResults": {"results": rows}}
            }}
        })).await;
        let next = yt.fetch_up_next("qkDuckSng01").await;
        assert_eq!(next.len(), 10);
        assert_eq!(next[0].video_id, "nextFresh01");
        assert_eq!(next[0].duration_secs, 228);
        assert_eq!(next[0].channel, "Studio");
        assert_eq!(next[1].video_id, "otherVid000");
    }

    #[tokio::test]
    async fn native_next_failed_refresh_preserves_tail_for_eos_and_rejects_late_changes() {
        let yt = native_next_fixture("503 Unavailable", serde_json::json!({})).await;
        let rows = FixtureYouTubeProvider::default_videos();
        yt.seed_qa_state(vec![rows[0].clone()], Some((rows[1].clone(), 0)), rows[2..4].to_vec());
        let (b, launch, stop) = yt.control_with_revisions("next", None).unwrap();
        let id = b.video_id.as_deref().unwrap();
        let refresh = yt.fetch_up_next(id).await;
        assert!(yt.set_up_next_if_revisions(Some(id), launch, stop, refresh));
        assert_eq!(yt.playback_control_with_revisions().0.up_next[0], rows[3]);
        assert_eq!(yt.start_eos_countdown_if_active(Some(id), Some(launch), Some(stop), 5),
            EosCountdownTick::Updated);
        let EosAutoplayAdvance::Advanced { playback, .. } =
            yt.advance_eos_autoplay_if_active(Some(id), Some(launch), Some(stop))
        else { panic!("queued video must survive a failed refresh") };
        assert_eq!(playback.video_id.as_ref(), Some(&rows[3].video_id));
        assert!(!yt.set_up_next_if_revisions(Some(id), launch, stop, vec![rows[4].clone()]));
    }

    #[tokio::test]
    async fn native_next_screen_and_control_exclude_recent_and_newly_blocked_rows() {
        use crate::youtube_policy::{RoomYouTubePolicy, YouTubePolicyStore, YouTubePolicyUpdate};
        let yt = YouTubeService::with_fixture();
        let rows = FixtureYouTubeProvider::default_videos();
        yt.seed_qa_state(rows[..3].to_vec(), Some((rows[0].clone(), 0)), vec![]);
        yt.control("next", None).unwrap();
        let short = YouTubeVideo { duration_secs: 30, ..rows[3].clone() };
        assert!(yt.set_up_next_if_revisions(
            Some(&rows[1].video_id), yt.launch_revision(), yt.stop_revision(),
            vec![rows[0].clone(), short, rows[2].clone()],
        ));
        let policy = Arc::new(YouTubePolicyStore::in_memory("test".into()));
        yt.set_policy_store(Arc::clone(&policy));
        policy.apply_owner_update(YouTubePolicyUpdate {
            room: Some(RoomYouTubePolicy { calm_browse: true, ..Default::default() }),
            ..Default::default()
        }).unwrap();
        assert_eq!(yt.playback_control_with_revisions().0.up_next, vec![rows[2].clone()]);
        assert_eq!(yt.peek_next_video(), Some(rows[2].clone()));
        let revs = Some((yt.launch_revision(), yt.stop_revision()));
        assert_eq!(yt.prewarm_next_video_id(&rows[1].video_id, revs), Some(rows[2].video_id.clone()));
        yt.set_audio_only(true).unwrap();
        assert!(yt.control("next", None).unwrap().audio_only);
        assert!(yt.prewarm_next_video_id(&rows[1].video_id, revs).is_none());
        assert!(yt.playback_control_with_revisions().0.up_next.is_empty());
        assert!(yt.control("next", None).is_err());
        yt.set_up_next(vec![rows[0].clone()]);
        assert_eq!(yt.peek_next_video(), Some(rows[0].clone()));
        assert_eq!(yt.control("next", None).unwrap().video_id.as_ref(), Some(&rows[0].video_id));
    }

    #[test]
    fn native_next_overlay_never_revives_excluded_or_unplayable_videos() {
        let yt = YouTubeService::with_fixture();
        let mut val = serde_json::json!({
            "contents": [{"lockupViewModel": next_lockup("nextFresh01", Some("8:00"))}],
            "playerOverlays": {"playerOverlayRenderer": {"autoplay": {
                "playerOverlayAutoplayRenderer": {
                    "videoId": "nextFresh02", "title": {"simpleText": "Overlay"},
                    "lengthText": {"simpleText": "3:30"}
                }
            }}}
        });
        assert_eq!(yt.rank_up_next(&val, HashSet::new())[0].video_id, "nextFresh02");
        let excluded = HashSet::from(["nextFresh02".to_string()]);
        let rows = yt.rank_up_next(&val, excluded);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].video_id, "nextFresh01");
        val["playerOverlays"]["playerOverlayRenderer"]["autoplay"]["playerOverlayAutoplayRenderer"]
            ["isPlayable"] = Value::Bool(false);
        assert_eq!(yt.rank_up_next(&val, HashSet::new()), rows);
    }

    #[tokio::test]
    async fn native_next_long_cast_playlist_keeps_sender_position_and_successor() {
        let ids: Vec<_> = (0..202).map(|index| format!("cast{index:07}")).collect();
        for explicit in [false, true] {
            let mut payload = serde_json::json!({"videoIds": ids.join(","), "currentIndex": 200});
            if explicit {
                payload["videoId"] = Value::String(ids[200].clone());
            }
            let frame = serde_json::json!([[1, ["setPlaylist", payload]]]);
            let (_, mut commands) = parse_lounge_payload(&frame.to_string());
            let YouTubeLoungeCommand::SetPlaylist { video_id, playlist, .. } = commands.remove(0)
            else { panic!("expected sender list") };
            assert_eq!(video_id, ids[200]);
            assert_eq!(playlist.index, 200);
            assert!(playlist.entries.len() <= MAX_CAST_PLAYLIST);
            let yt = YouTubeService::with_fixture();
            yt.play_cast_playlist_if_unmodified_with_revisions(
                &video_id, 0, Some(playlist), yt.launch_revision(), yt.stop_revision(), |commit| commit(),
            ).await.unwrap().unwrap();
            let next = yt.control("next", None).unwrap();
            assert_eq!(next.video_id.as_ref(), Some(&ids[201]));
            assert_eq!(next.cast_playlist.unwrap().index, 201);
            assert!(yt.peek_next_video().is_none());
        }
    }

    #[tokio::test]
    async fn native_next_fresh_cast_drops_previous_sender_tail_even_on_overlapping_id() {
        for replacement in [None, Some(YouTubeCastPlaylist::default())] {
            let yt = YouTubeService::with_fixture();
            let (_, mut commands) = parse_lounge_payload(
                r#"[[1,["setPlaylist",{"videoIds":"qkDuckSng01,qkLullaby02,qkPasta0003"}]]]"#,
            );
            let YouTubeLoungeCommand::SetPlaylist { video_id, playlist, .. } = commands.remove(0)
            else { panic!("expected sender list") };
            yt.play_cast_playlist_if_unmodified_with_revisions(
                &video_id, 0, Some(playlist), yt.launch_revision(), yt.stop_revision(), |commit| commit(),
            ).await.unwrap().unwrap();
            assert_eq!(yt.peek_next_video().unwrap().video_id, "qkLullaby02");
            let (state, launch, stop) = yt.play_cast_playlist_if_unmodified_with_revisions(
                "qkLullaby02", 0, replacement, yt.launch_revision(), yt.stop_revision(), |commit| commit(),
            ).await.unwrap().unwrap();
            assert!(state.up_next.is_empty());
            let id = state.video_id.as_deref();
            assert!(yt.set_up_next_if_revisions(id, launch, stop, Vec::new()));
            assert!(yt.control("next", None).is_err());
            assert_eq!(yt.start_eos_countdown_if_active(id, Some(launch), Some(stop), 5),
                EosCountdownTick::FinishWithoutAutoplay);
        }
    }

    #[tokio::test]
    async fn native_next_cast_eos_reports_sender_indices_and_preserves_metadata() {
        let yt = YouTubeService::with_fixture();
        let videos = yt.search("", 5).await.unwrap();
        let (_, mut commands) = parse_lounge_payload(
            r#"[[1,["setPlaylist",{"videoIds":"invalid,qkDuckSng01,,qkLullaby02","currentIndex":1,"listId":"PL_TEST"}]]]"#,
        );
        let YouTubeLoungeCommand::SetPlaylist { video_id, playlist, .. } = commands.remove(0)
        else { panic!("expected sender list") };
        let (state, launch, stop) = yt.play_cast_playlist_if_unmodified_with_revisions(
            &video_id, 0, Some(playlist), yt.launch_revision(), yt.stop_revision(), |commit| commit(),
        ).await.unwrap().unwrap();
        assert_eq!(state.video_id.as_deref(), Some("qkDuckSng01"));
        assert_eq!(state.up_next, vec![videos[2].clone()]);
        let mut session = YouTubeLoungeBindSession {
            sid: "sid".into(), gsessionid: "gsess".into(), next_aid: 0, rid: 0, ofs: 0,
        };
        let body = build_lounge_now_playing_form(&mut session, &state, None, false);
        assert!(body.contains("req0_currentIndex=1"));
        assert!(body.contains("req0_listId=PL_TEST"));
        let id = state.video_id.as_deref();
        assert_eq!(yt.start_eos_countdown_if_active(id, Some(launch), Some(stop), 5),
            EosCountdownTick::Updated);
        let EosAutoplayAdvance::Advanced { playback, .. } =
            yt.advance_eos_autoplay_if_active(id, Some(launch), Some(stop))
        else { panic!("expected sender successor") };
        assert_eq!(playback.video_id.as_deref(), Some("qkLullaby02"));
        let body = build_lounge_now_playing_form(&mut session, &playback, None, false);
        assert!(body.contains("req0_currentIndex=3"));
        assert!(yt.peek_next_video().is_none());
        let previous = yt.control("previous", None).unwrap();
        assert_eq!(previous.video_id.as_deref(), Some("qkDuckSng01"));
        assert_eq!(yt.peek_next_video().unwrap().video_id, "qkLullaby02");
    }

    #[test]
    fn next_lockup_requires_identity_and_keeps_unknown_duration() {
        let unknown = parse_innertube_lockup_view_model(&next_lockup("nextFresh02", Some("HD")))
            .expect("valid video with an unknown duration");
        assert_eq!(unknown.title, "Related Video");
        assert_eq!(unknown.duration_secs, 0);
        assert!(parse_innertube_lockup_view_model(&next_lockup("short", None)).is_none());
        assert!(parse_innertube_lockup_view_model(&next_lockup("nextFresh02", Some("LIVE"))).is_none());
        let mut untitled = next_lockup("nextFresh02", None);
        untitled.as_object_mut().unwrap().remove("metadata");
        assert!(parse_innertube_lockup_view_model(&untitled).is_none());
    }

    #[tokio::test]
    async fn latest_played_is_bounded_unique_and_survives_back_and_stop() {
        let yt = YouTubeService::with_fixture();
        assert!(yt.latest_played(10).is_empty());
        yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.play(Some("qkLullaby02"), None).await.unwrap();
        yt.control("previous", None).unwrap();
        assert!(yt.stop());
        let latest = yt.latest_played(10);
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].video_id, "qkDuckSng01");
        assert_eq!(latest[1].video_id, "qkLullaby02");
        assert_eq!(yt.latest_played(1).as_slice(), &latest[..1]);
        assert!(yt.latest_played(0).is_empty());

        for index in 0..=MAX_YOUTUBE_HISTORY {
            let mut video = latest[0].clone();
            video.video_id = format!("test{index:07}");
            yt.commit_video_playback_internal(video, 0, true).unwrap();
        }
        let capped = yt.latest_played(usize::MAX);
        assert_eq!(capped.len(), MAX_YOUTUBE_HISTORY);
        assert_eq!(capped[0].video_id, format!("test{MAX_YOUTUBE_HISTORY:07}"));
        assert_eq!(capped.last().unwrap().video_id, "test0000001");
    }

    #[tokio::test]
    async fn search_category_latest_played_uses_watch_history_without_provider_search() {
        let yt = YouTubeService::new(Arc::new(UnconfiguredYouTubeProvider), None).unwrap();
        yt.commit_video_playback_internal(
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkDuckSng01".into(),
                title: "Five Little Ducks".into(),
                channel: "Little Pond".into(),
                channel_id: None,
                duration_secs: 185,
                thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
            },
            0,
            true,
        )
        .unwrap();
        let stop_rev = yt.stop_revision();
        let results = yt
            .search_category_if_stop_unmodified("", 12, Some("Latest played"), stop_rev)
            .await
            .expect("Latest played must not invoke unconfigured search provider")
            .expect("stop revision unchanged");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].video_id, "qkDuckSng01");
        assert_eq!(yt.browse_category(), "Latest played");
        assert_eq!(yt.last_results(), results);
    }

    #[tokio::test]
    async fn play_by_query_populates_twelve_results_by_default() {
        struct ManyDuckProvider;

        #[async_trait]
        impl YouTubeCatalogProvider for ManyDuckProvider {
            fn is_configured(&self) -> bool {
                true
            }

            async fn search(&self, _query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
                Ok((0..limit.min(15))
                    .map(|i| YouTubeVideo {
                        category: String::new(),
                        video_id: format!("duckVid{i:04}"),
                        title: format!("Duck Video {i}"),
                        channel: "Duck Channel".into(),
                        channel_id: None,
                        duration_secs: 180 + i as u64,
                        thumb_url: format!("https://i.ytimg.com/vi/duckVid{i:04}/hqdefault.jpg"),
                    })
                    .collect())
            }

            async fn get_video(&self, _video_id: &str) -> Result<Option<YouTubeVideo>, String> {
                Ok(None)
            }
        }

        let yt = YouTubeService::with_backend(
            Arc::new(ManyDuckProvider),
            YouTubeViewerBackend::MpvYtDlp,
            None,
        )
        .unwrap();
        let pb = yt.play(None, Some("duck")).await.unwrap();
        assert_eq!(pb.video_id.as_deref(), Some("duckVid0000"));
        assert_eq!(yt.last_results().len(), DEFAULT_YOUTUBE_BROWSE_LIMIT);
        assert_eq!(yt.last_results().len(), 12);
    }

    async fn check_open_range_resolution(blocked_path: Option<&str>, audio_only: bool) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base)
            .unwrap();
        let id = "qkRange0001";
        let mut clients = Vec::new();
        let mut ranges = Vec::new();
        let serve = async {
            while let Ok((mut sock, _)) = listener.accept().await {
                let req = read_full_http_request(&mut sock).await;
                if req.starts_with("POST /youtubei/v1/player") {
                    let body: Value =
                        serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                    let client = body["context"]["client"]["clientName"].as_str().unwrap();
                    assert!(yt.cached_streams_if_fresh(id).is_none());
                    clients.push(client.to_owned());
                    let response = serde_json::json!({
                        "playabilityStatus": {"status": "OK"},
                        "streamingData": {"adaptiveFormats": [
                            {"itag": 136, "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                             "height": 720, "bitrate": 1200000, "url": format!("{base}/{client}/video")},
                            {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                             "bitrate": 128000, "url": format!("{base}/{client}/audio")}
                        ]}
                    }).to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                        response.len()
                    );
                    sock.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    let path = req.split_whitespace().nth(1).unwrap();
                    let range = range_header(&req).unwrap();
                    ranges.push(range.to_owned());
                    let reply = match range {
                        "bytes=0-" if Some(path) == blocked_path => {
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                        "bytes=0-0" | "bytes=0-" => {
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
                        }
                        _ => panic!("unexpected probe range"),
                    };
                    sock.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        };
        let resolve =
            yt.resolve_media_streams_with_policy_flags(id, None, None, audio_only, audio_only);
        let streams = tokio::select! {
            () = serve => panic!("loopback server stopped"),
            result = resolve => result.unwrap(),
        };
        let expected = if blocked_path.is_some() {
            assert_eq!(clients, ["VISIONOS", "IOS_PRODUCER"]);
            "IOS_PRODUCER"
        } else {
            assert_eq!(clients, ["VISIONOS"]);
            "VISIONOS"
        };
        assert_eq!(
            ranges,
            vec!["bytes=0-"; clients.len() * if audio_only { 1 } else { 2 }]
        );
        assert_eq!(streams.client_name.as_deref(), Some(expected));
        assert_eq!(streams.audio_url, Some(format!("{base}/{expected}/audio")));
        assert_eq!(
            streams.video_url,
            (!audio_only).then(|| format!("{base}/{expected}/video"))
        );
        assert!(streams.muxed_url.is_none());
        assert_eq!(yt.cached_streams_if_fresh(id).unwrap(), streams);
    }

    #[tokio::test]
    async fn open_range_rejection_on_split_video_caches_only_ios_producer() {
        check_open_range_resolution(Some("/VISIONOS/video"), false).await;
    }

    #[tokio::test]
    async fn open_range_rejection_on_split_audio_caches_only_ios_producer() {
        check_open_range_resolution(Some("/VISIONOS/audio"), false).await;
    }

    #[tokio::test]
    async fn open_range_rejection_on_audio_only_caches_only_ios_producer() {
        check_open_range_resolution(Some("/VISIONOS/audio"), true).await;
    }

    #[tokio::test]
    async fn healthy_open_range_keeps_visionos_first() {
        check_open_range_resolution(None, false).await;
    }

    #[tokio::test]
    async fn open_range_probe_returns_on_headers_while_body_stays_open() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let yt = YouTubeService::with_fixture();
        let headers = async {
            let (mut sock, _) = listener.accept().await.unwrap();
            assert_eq!(
                range_header(&read_full_http_request(&mut sock).await),
                Some("bytes=0-")
            );
            sock.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1000000\r\n\r\n")
                .await
                .unwrap();
            sock // join! holds the socket open until the probe completes.
        };
        let probe = probe_stream_url(
            &yt.http,
            &url,
            None,
            youtube_ssrf_policy(true),
            "VISIONOS",
            "muxed",
        );
        let (_, result) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(headers, probe)
        })
        .await
        .expect("stream probe waited for the body");
        result.unwrap();
    }

    #[tokio::test]
    async fn resolve_media_streams_rejects_403_split_falls_back_or_upgrades_cleanly() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    let reply = if first.starts_with("POST /youtubei/v1/player") {
                        let is_upgrade = req.contains("\"uPgRaDe720a\"");
                        let body = if req.contains("\"VISIONOS\"") {
                            serde_json::json!({
                                "playabilityStatus": { "status": "OK" },
                                "videoDetails": { "title": "VisionOS Mixed", "lengthSeconds": "100" },
                                "streamingData": {
                                    "adaptiveFormats": [
                                        {
                                            "itag": 136,
                                            "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                            "height": 720,
                                            "fps": 30,
                                            "bitrate": 1_200_000,
                                            "url": format!("http://{addr}/cdn-403-v")
                                        },
                                        {
                                            "itag": 140,
                                            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                            "bitrate": 128_000,
                                            "url": format!("http://{addr}/cdn-ok-a")
                                        }
                                    ],
                                    "formats": [{
                                        "itag": 18,
                                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                        "height": 360,
                                        "bitrate": 400_000,
                                        "url": format!("http://{addr}/cdn-ok-m18")
                                    }]
                                }
                            })
                        } else if is_upgrade && req.contains("\"IOS_PRODUCER\"") {
                            serde_json::json!({
                                "playabilityStatus": { "status": "OK" },
                                "videoDetails": { "title": "HD Split Upgrade", "lengthSeconds": "100" },
                                "streamingData": {
                                    "adaptiveFormats": [
                                        {
                                            "itag": 136,
                                            "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                            "height": 720,
                                            "fps": 30,
                                            "bitrate": 1_200_000,
                                            "url": format!("http://{addr}/cdn-ok-v720")
                                        },
                                        {
                                            "itag": 140,
                                            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                            "bitrate": 128_000,
                                            "url": format!("http://{addr}/cdn-ok-a140")
                                        }
                                    ]
                                }
                            })
                        } else {
                            serde_json::json!({
                                "playabilityStatus": { "status": "UNPLAYABLE", "reason": "skip" }
                            })
                        }
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /cdn-403") {
                        assert_eq!(range_header(&req), Some("bytes=0-"));
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        assert_eq!(range_header(&req), Some("bytes=0-"));
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
                            .to_string()
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();

        // 1. 403 split + working m18 on VISIONOS upgrades to working 720p split on IOS_PRODUCER.
        let upgraded = yt.resolve_media_streams("uPgRaDe720a").await.unwrap();
        assert_eq!(upgraded.video_url.as_deref(), Some(format!("{base_url}/cdn-ok-v720").as_str()));
        assert_eq!(upgraded.audio_url.as_deref(), Some(format!("{base_url}/cdn-ok-a140").as_str()));
        assert_eq!(upgraded.client_name.as_deref(), Some("IOS_PRODUCER"));

        // 2. When no working split profile exists, fallback muxed strips 403 split URLs.
        let muxed_only = yt.resolve_media_streams("mUxFallback").await.unwrap();
        assert!(muxed_only.video_url.is_none());
        assert!(muxed_only.audio_url.is_none());
        assert_eq!(muxed_only.muxed_url.as_deref(), Some(format!("{base_url}/cdn-ok-m18").as_str()));
        assert_eq!(muxed_only.client_name.as_deref(), Some("VISIONOS"));
    }

    #[tokio::test]
    async fn advance_eos_autoplay_if_active_rejects_cancelled_and_service_replaced_sessions() {
        let yt = YouTubeService::with_fixture();
        let _ = yt.search("duck", 3).await.unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev1 = yt.launch_revision();
        let stop0 = yt.stop_revision();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev1), Some(stop0), 5),
            EosCountdownTick::Updated
        );
        yt.control("cancel_autoplay", None).unwrap();
        assert_eq!(
            yt.tick_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev1), Some(stop0), 4),
            EosCountdownTick::FinishWithoutAutoplay
        );
        assert_eq!(yt.playback_state().eos_countdown_secs, None);
        assert_eq!(yt.playback_state().status, YouTubeStatus::Browsing);

        // Re-arm on the same video, then cancel and verify advance also rejects and finishes cleanly.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev2 = yt.launch_revision();
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev2), Some(stop0), 5),
            EosCountdownTick::Updated
        );
        yt.control("cancel_autoplay", None).unwrap();
        assert!(matches!(
            yt.advance_eos_autoplay_if_active(Some("qkDuckSng01"), Some(rev2), Some(stop0)),
            EosAutoplayAdvance::FinishWithoutAutoplay
        ));
        assert_eq!(yt.playback_state().up_next.len(), 1);
        assert_eq!(yt.playback_state().eos_countdown_secs, None);

        // Same-video replay bumps launch_revision even though video_id stays "qkDuckSng01";
        // stale start/tick/advance from `rev2` must all return Superseded without touching replay.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_same = yt.launch_revision();
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev_same), Some(stop0), 5),
            EosCountdownTick::Updated
        );
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_replay = yt.launch_revision();
        assert!(rev_replay > rev_same);
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev_same), Some(stop0), 5),
            EosCountdownTick::Superseded
        );
        assert_eq!(
            yt.tick_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev_same), Some(stop0), 4),
            EosCountdownTick::Superseded
        );
        assert!(matches!(
            yt.advance_eos_autoplay_if_active(Some("qkDuckSng01"), Some(rev_same), Some(stop0)),
            EosAutoplayAdvance::Superseded
        ));
        assert_eq!(yt.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(yt.playback_state().eos_countdown_secs, None);

        // Different-video replacement + stop_revision bump also supersede stale EOS operations.
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev_replay), Some(stop0), 5),
            EosCountdownTick::Updated
        );
        let _ = yt.play(Some("qkPasta0003"), None).await.unwrap();
        assert!(matches!(
            yt.advance_eos_autoplay_if_active(Some("qkDuckSng01"), Some(rev_replay), Some(stop0)),
            EosAutoplayAdvance::Superseded
        ));
        let rev_pasta = yt.launch_revision();
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkPasta0003"), Some(rev_pasta), Some(stop0), 5),
            EosCountdownTick::Updated
        );
        assert!(yt.stop());
        assert_eq!(
            yt.tick_eos_countdown_if_active(Some("qkPasta0003"), Some(rev_pasta), Some(stop0), 4),
            EosCountdownTick::Superseded
        );
    }

    #[tokio::test]
    async fn cast_video_lookup_superseded_by_stop_or_stale_callback_never_commits() {
        struct GateCastProvider {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl YouTubeCatalogProvider for GateCastProvider {
            async fn search(
                &self,
                _query: &str,
                _limit: usize,
            ) -> Result<Vec<YouTubeVideo>, String> {
                Ok(Vec::new())
            }
            async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(Some(YouTubeVideo {
                    category: String::new(),
                    video_id: video_id.to_string(),
                    title: "Slow Cast".into(),
                    channel: "Cast".into(),
                    channel_id: None,
                    duration_secs: 60,
                    thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
                }))
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(GateCastProvider {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                }),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        yt.set_viewer_ready(true);

        // 1. Intervening stop() during async get_video() prevents superseded cast commit.
        let r0 = yt.launch_revision();
        let s0 = yt.stop_revision();
        let yt_c = Arc::clone(&yt);
        let task = tokio::spawn(async move {
            yt_c.play_cast_video_if_unmodified_with_revisions("dQw4w9WgXcQ", 5, r0, s0, |commit| {
                commit()
            })
            .await
        });
        entered.notified().await;
        let _ = yt.stop();
        release.notify_one();
        assert!(task.await.unwrap().unwrap().is_none());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);

        // 2. Skipping `commit()` inside `run_if_current` under `self.playback` prevents commit
        // even with unchanged revisions, while returning Some((pb, rev, stop)) when invoked.
        let r1 = yt.launch_revision();
        let s1 = yt.stop_revision();
        let yt_c2 = Arc::clone(&yt);
        let task2 = tokio::spawn(async move {
            yt_c2
                .play_cast_video_if_unmodified_with_revisions("dQw4w9WgXcQ", 7, r1, s1, |_commit| {})
                .await
        });
        entered.notified().await;
        release.notify_one();
        assert!(task2.await.unwrap().unwrap().is_none());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);

        let yt_c3 = Arc::clone(&yt);
        let task3 = tokio::spawn(async move {
            yt_c3
                .play_cast_video_if_unmodified_with_revisions(
                    "dQw4w9WgXcQ",
                    7,
                    r1,
                    s1,
                    |commit| commit(),
                )
                .await
        });
        entered.notified().await;
        release.notify_one();
        let (pb, r2, s2) = task3.await.unwrap().unwrap().expect("live cast must commit");
        assert_eq!(pb.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert!(r2 > r1);
        assert_eq!(s2, s1);

        // 3. control_with_revisions next/previous run atomically with monotonic launch revisions.
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        let (pb_next, r3, s3) = yt.control_with_revisions("next", None).unwrap();
        assert_eq!(pb_next.video_id.as_deref(), Some("qkLullaby02"));
        assert!(r3 > r2);
        assert_eq!(s3, s2);
        let (pb_prev, r4, s4) = yt.control_with_revisions("previous", None).unwrap();
        assert_eq!(pb_prev.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert!(r4 > r3);
        assert_eq!(s4, s3);
    }

    #[test]
    fn youtube_clients_override_validates_and_rejects_injections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(YOUTUBE_CLIENTS_OVERRIDE_FILE);
        let yt = YouTubeService::with_fixture().with_state_dir(dir.path().to_path_buf());

        // 1. Default compiled ladder order: VISIONOS -> IOS_PRODUCER -> ANDROID_KIDS.
        let defaults = yt.effective_player_profiles();
        let names: Vec<&str> = defaults.iter().map(|p| p.client_name).collect();
        assert_eq!(names, vec!["VISIONOS", "IOS_PRODUCER", "ANDROID_KIDS"]);
        assert_eq!(defaults[0].client_id, "101");
        assert_eq!(defaults[1].client_id, "92");
        assert_eq!(defaults[2].client_id, "18");
        assert_eq!(ANDROID_VR_CAPTION_PROFILE.client_name, "ANDROID_VR");

        // 2. Valid 0600 override hot-reloads VISIONOS version + os_version + user_agent.
        let valid_json = serde_json::json!([{
            "client_name": "VISIONOS",
            "client_version": "1.09",
            "os_version": "26.6.0",
            "user_agent": "com.google.ios.youtube/1.09 (RealityDevice17,1; U; CPU OS 26_6 like Mac OS X)"
        }]);
        write_file_atomic_durable(&path, &serde_json::to_vec(&valid_json).unwrap(), 0o600).unwrap();
        let overridden = yt.effective_player_profiles();
        assert_eq!(overridden[0].client_version, "1.09");
        assert_eq!(overridden[0].os_version, "26.6.0");
        assert!(overridden[0].user_agent.contains("1.09"));
        assert_eq!(overridden[1].client_version, YOUTUBE_IOS_PRODUCER_CLIENT_VERSION);

        // 3. Unknown base_url / url field injection is rejected -> compiled defaults.
        let url_field_json = serde_json::json!([{
            "client_name": "VISIONOS",
            "client_version": "1.09",
            "base_url": "https://evil.example"
        }]);
        write_file_atomic_durable(&path, &serde_json::to_vec(&url_field_json).unwrap(), 0o600)
            .unwrap();
        assert_eq!(
            yt.effective_player_profiles()[0].client_version,
            YOUTUBE_VISIONOS_CLIENT_VERSION
        );

        // 4. Control character injection (\r\n) in user_agent or version is rejected -> defaults.
        let crlf_json = serde_json::json!([{
            "client_name": "VISIONOS",
            "client_version": "1.09\r\nX-Injected: 1"
        }]);
        write_file_atomic_durable(&path, &serde_json::to_vec(&crlf_json).unwrap(), 0o600).unwrap();
        assert_eq!(
            yt.effective_player_profiles()[0].client_version,
            YOUTUBE_VISIONOS_CLIENT_VERSION
        );

        // 5. Unknown / retired client name (ANDROID) is rejected -> defaults.
        let unknown_client_json = serde_json::json!([{
            "client_name": "ANDROID",
            "client_version": "20.10.38"
        }]);
        write_file_atomic_durable(
            &path,
            &serde_json::to_vec(&unknown_client_json).unwrap(),
            0o600,
        )
        .unwrap();
        assert_eq!(
            yt.effective_player_profiles()[0].client_version,
            YOUTUBE_VISIONOS_CLIENT_VERSION
        );

        // 6. URL scheme inside string value is rejected -> defaults.
        let url_in_ua = serde_json::json!([{
            "client_name": "VISIONOS",
            "client_version": "1.09",
            "user_agent": "https://evil.example/ua"
        }]);
        write_file_atomic_durable(&path, &serde_json::to_vec(&url_in_ua).unwrap(), 0o600).unwrap();
        assert_eq!(
            yt.effective_player_profiles()[0].client_version,
            YOUTUBE_VISIONOS_CLIENT_VERSION
        );
    }

    #[test]
    fn parse_streams_prefers_non_drc_original_audio_and_computes_loudness_gain() {
        let policy = youtube_ssrf_policy(true);
        assert_eq!(compute_loudness_gain_milli(Some(6.0)), 501);
        assert_eq!(compute_loudness_gain_milli(Some(0.0)), 1000);
        assert_eq!(compute_loudness_gain_milli(Some(-5.0)), 1000);
        assert_eq!(compute_loudness_gain_milli(Some(30.0)), 100);
        assert_eq!(compute_loudness_gain_milli(None), 1000);
        assert_eq!(compute_loudness_gain_milli(Some(f64::NAN)), 1000);

        let payload = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "title": "Studio Track", "lengthSeconds": "210" },
            "playerConfig": {
                "audioConfig": {
                    "perceptualLoudnessDb": 6.0,
                    "loudnessDb": 12.0
                }
            },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 256_000,
                        "isDrc": true,
                        "audioTrack": { "displayName": "English (US) original", "audioIsDefault": true },
                        "url": "https://rr1.googlevideo.com/audio-drc-256"
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 256_000,
                        "isDrc": false,
                        "xtags": "acont=dubbed:lang=es",
                        "audioTrack": { "displayName": "Spanish (auto-dubbed)", "audioIsDefault": true },
                        "url": "https://rr1.googlevideo.com/audio-dubbed-256"
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128_000,
                        "isDrc": false,
                        "xtags": "acont=original:lang=en",
                        "audioTrack": { "displayName": "English (US) original", "audioIsDefault": false },
                        "url": "https://rr1.googlevideo.com/audio-original-nondrc-128"
                    }
                ]
            }
        });
        let parsed =
            parse_innertube_player_streams(&payload, "VISIONOS", YOUTUBE_VISIONOS_UA, policy)
                .unwrap();
        assert_eq!(
            parsed.audio_url.as_deref(),
            Some("https://rr1.googlevideo.com/audio-original-nondrc-128")
        );
        assert_eq!(parsed.client_name.as_deref(), Some("VISIONOS"));
        assert_eq!(parsed.loudness_gain_milli, 501);

        // Fallback to loudnessDb when perceptualLoudnessDb is null/absent.
        let fallback_payload = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "playerConfig": {
                "audioConfig": {
                    "perceptualLoudnessDb": null,
                    "loudnessDb": 30.0
                }
            },
            "streamingData": {
                "adaptiveFormats": [{
                    "itag": 140,
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "bitrate": 128_000,
                    "url": "https://rr1.googlevideo.com/audio-only"
                }]
            }
        });
        let parsed_fb = parse_innertube_player_streams(
            &fallback_payload,
            "IOS_PRODUCER",
            YOUTUBE_IOS_PRODUCER_UA,
            policy,
        )
        .unwrap();
        assert_eq!(parsed_fb.loudness_gain_milli, 100);
    }

    #[tokio::test]
    async fn bot_wall_backoff_invalidate_deprioritize_and_single_flight_coalescing() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let player_hits = Arc::new(AtomicUsize::new(0));
        let force_bot_wall = Arc::new(AtomicBool::new(true));
        let seen_clients: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let hits_c = Arc::clone(&player_hits);
        let bw_c = Arc::clone(&force_bot_wall);
        let clients_c = Arc::clone(&seen_clients);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let hits_c = Arc::clone(&hits_c);
                let bw_c = Arc::clone(&bw_c);
                let clients_c = Arc::clone(&clients_c);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    hits_c.fetch_add(1, Ordering::AcqRel);
                    let client = if req.contains("\"VISIONOS\"") {
                        "VISIONOS"
                    } else if req.contains("\"IOS_PRODUCER\"") {
                        "IOS_PRODUCER"
                    } else {
                        "ANDROID_KIDS"
                    };
                    clients_c.lock().unwrap().push(client.to_string());
                    let body = if bw_c.load(Ordering::Acquire) {
                        serde_json::json!({
                            "responseContext": { "visitorData": "CgtBotWallVisitor%3D%3D" },
                            "playabilityStatus": {
                                "status": "LOGIN_REQUIRED",
                                "reason": "Sign in to confirm you're not a bot"
                            }
                        })
                    } else {
                        if req.contains("\"cOaLeScE123\"") {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                        }
                        serde_json::json!({
                            "responseContext": { "visitorData": "CgtHealthyVisitor%3D%3D" },
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Healthy Video", "lengthSeconds": "180" },
                            "streamingData": {
                                "adaptiveFormats": [
                                    {
                                        "itag": 136,
                                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                        "height": 720,
                                        "fps": 30,
                                        "bitrate": 1_200_000,
                                        "url": format!("https://rr1.googlevideo.com/{client}-v")
                                    },
                                    {
                                        "itag": 140,
                                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                        "bitrate": 128_000,
                                        "url": format!("https://rr1.googlevideo.com/{client}-a")
                                    }
                                ]
                            }
                        })
                    };
                    let bytes = serde_json::to_vec(&body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(
            YouTubeService::with_fixture()
                .with_state_dir(dir.path().to_path_buf())
                .with_innertube_base_url(&base_url)
                .unwrap(),
        );
        assert!(!yt.is_bot_wall_active());
        assert!(yt.prewarm_up_next_allowed());

        // 1. All-client bot-wall engages 60s backoff and blocks subsequent network calls.
        assert!(yt.resolve_media_streams("bOtWaLl0001").await.is_err());
        assert!(yt.is_bot_wall_active());
        assert!(!yt.prewarm_up_next_allowed());
        assert_eq!(yt.bot_wall.lock().unwrap().last_backoff_secs, 60);
        let hits_after_first = player_hits.load(Ordering::Acquire);
        assert!(yt.resolve_media_streams("bOtWaLl0002").await.is_err());
        assert_eq!(
            player_hits.load(Ordering::Acquire),
            hits_after_first,
            "active bot-wall backoff must suppress network calls"
        );

        // 2. Simulate backoff window expiry -> second bot-wall escalates to 120s.
        yt.bot_wall.lock().unwrap().backoff_until = None;
        assert!(yt.resolve_media_streams("bOtWaLl0003").await.is_err());
        assert_eq!(yt.bot_wall.lock().unwrap().last_backoff_secs, 120);
        // Visitor reroll history persisted at 0600, capped at 2 rerolls per 6h.
        let v_bytes = read_private_regular_file(
            &dir.path().join(YOUTUBE_VISITOR_STATE_FILE),
            MAX_YOUTUBE_VISITOR_FILE_BYTES,
        )
        .unwrap()
        .expect("youtube-visitor.json persisted");
        let v_state: YouTubeVisitorState = serde_json::from_slice(&v_bytes).unwrap();
        assert_eq!(v_state.reroll_epochs.len(), 2);

        // 3. Clean OK resolve resets bot-wall state and picks VISIONOS first.
        force_bot_wall.store(false, Ordering::Release);
        yt.bot_wall.lock().unwrap().backoff_until = None;
        seen_clients.lock().unwrap().clear();
        let first_ok = yt.resolve_media_streams("dEpRiOr1234").await.unwrap();
        assert!(!yt.is_bot_wall_active());
        assert_eq!(yt.bot_wall.lock().unwrap().consecutive_hits, 0);
        assert_eq!(first_ok.client_name.as_deref(), Some("VISIONOS"));

        // 4. invalidate_stream_cache(vid, Some("VISIONOS")) evicts cache & tries IOS_PRODUCER first.
        seen_clients.lock().unwrap().clear();
        yt.invalidate_stream_cache("dEpRiOr1234", Some("VISIONOS"));
        let second_ok = yt.resolve_media_streams("dEpRiOr1234").await.unwrap();
        assert_eq!(second_ok.client_name.as_deref(), Some("IOS_PRODUCER"));
        assert_eq!(
            seen_clients.lock().unwrap().as_slice(),
            &["IOS_PRODUCER".to_string()]
        );

        // 5. Single-flight coalescing: two concurrent resolves execute only ONE network request.
        let before_coalesce = player_hits.load(Ordering::Acquire);
        let yt1 = Arc::clone(&yt);
        let yt2 = Arc::clone(&yt);
        let (r1, r2) = tokio::join!(
            yt1.resolve_media_streams("cOaLeScE123"),
            yt2.resolve_media_streams("cOaLeScE123")
        );
        assert_eq!(r1.unwrap(), r2.unwrap());
        assert_eq!(
            player_hits.load(Ordering::Acquire) - before_coalesce,
            1,
            "concurrent resolves for the same video_id must coalesce to 1 network request"
        );
    }

    #[test]
    fn song_index_trusts_structured_media_type_and_only_unique_single_performer_pages() {
        let artist = |name: &str, id: &str| {
            serde_json::json!({
                "text":name, "navigationEndpoint":{"browseEndpoint":{"browseId":id,
                    "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{
                        "pageType":"MUSIC_PAGE_TYPE_ARTIST"
                    }}
                }}
            })
        };
        let page = "UC0000000000000000000001";
        let other = "UC0000000000000000000002";
        let item = |label: &str, kind: &str, credit: Value| {
            let row = serde_json::json!({
                "playlistItemData":{"videoId":"qkStudio001"},
                "flexColumns":[
                    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{
                        "text":"Harbor", "navigationEndpoint":{"watchEndpoint":{
                            "videoId":"qkStudio001", "watchEndpointMusicSupportedConfigs":{
                                "watchEndpointMusicConfig":{"musicVideoType":kind}
                            }
                        }}
                    }]}}},
                    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":label},credit]}}}
                ]
            });
            parse_web_remix_list_item(&row, None, None, None, false, 0, &mut vec![]).unwrap()
        };
        let song = "MUSIC_VIDEO_TYPE_ATV";
        for lang in ["Song", "שיר", "Песня"] {
            assert!(item(lang, song, artist("Coastline", page)).is_atv);
            for video in ["MUSIC_VIDEO_TYPE_OMV", "MUSIC_VIDEO_TYPE_UGC", "unknown"] {
                assert!(!item(lang, video, artist("Coastline", page)).is_atv);
            }
        }
        for extra in [
            artist("Other", other),
            serde_json::json!({
                "text":"Other", "navigationEndpoint":{"browseEndpoint":{"browseId":other}}
            }),
        ] {
            let subtitle = serde_json::json!({"runs":[artist("Coastline", page), extra]});
            assert!(!parse_web_remix_subtitle(Some(&subtitle)).single_artist_page);
        }
        let pair = [
            item("שיר", song, artist("קו החוף", page)),
            item("Song", song, artist("Coastline", page)),
            item("Song", song, artist("Coastline Karaoke", page)),
        ];
        let mut ambiguous = pair.to_vec();
        ambiguous.push(item("שיר", song, artist("קו החוף", other)));
        localize_song_credit(&mut ambiguous, "קו החוף");
        assert_eq!(ambiguous[1].track.artist, "Coastline");
        for requested in ["קו החוף", "קו החוף לייב", "קו החוף live"] {
            let mut localized = pair.clone();
            localize_song_credit(&mut localized, requested);
            assert_eq!(localized[1].track.artist, "קו החוף");
            assert_eq!(localized[2].track.artist, "Coastline Karaoke");
        }
        let mut accented = [
            item("שיר", song, artist("קו החוף", page)),
            item("Song", song, artist("Côte", page)),
        ];
        localize_song_credit(&mut accented, "קו החוף");
        assert_eq!(accented[1].track.artist, "קו החוף");
    }

    const SONG_PAGE: &str = "UC0000000000000000000001";
    const OTHER_PAGE: &str = "UC0000000000000000000002";

    fn song_row(id: &str, title: &str, artist: &str, page: &str) -> Value {
        serde_json::json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                    {"text": "Song"},
                    {"text": artist, "navigationEndpoint": {"browseEndpoint": {
                        "browseId": page, "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}
                        }
                    }}},
                    {"text": "3:00"}
                ]}}}
            ]
        }})
    }

    fn bilingual_songs(title: &str) -> Vec<Value> {
        vec![
            song_row(
                "qkLive00001",
                &format!("{title} (Live)"),
                "קו החוף",
                SONG_PAGE,
            ),
            song_row("qkStudio001", title, "Coastline", SONG_PAGE),
        ]
    }

    // Exercise both indexes through music.play. Only dispatch is a silent fixture.
    async fn play_song_rows(
        query: &str,
        songs: Vec<Value>,
        catalog: Vec<Value>,
    ) -> Result<(crate::music::MusicService, crate::music::MusicTrack), crate::music::MusicError>
    {
        use crate::music::{
            MusicAccountStore, MusicProviderKind, MusicService, MusicSourceConfig,
            YouTubeMusicProvider,
        };
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = YouTubeMusicProvider::with_innertube_base_url(
            MusicSourceConfig {
                kind: MusicProviderKind::YouTubeMusic,
                ..Default::default()
            },
            format!("http://{}", listener.local_addr().unwrap()),
            true,
        );
        let dir = tempfile::tempdir().unwrap();
        let service = MusicService::with_providers(
            vec![Arc::new(provider)],
            Arc::new(MusicAccountStore::open(dir.path()).unwrap()),
            None,
            None,
        );
        let mut calls = [0, 0];
        let serve = async {
            while let Ok((mut sock, _)) = listener.accept().await {
                let req = read_full_http_request(&mut sock).await;
                assert!(req.starts_with("POST /youtubei/v1/search"));
                let songs_only = req.contains("\"params\"");
                calls[usize::from(songs_only)] += 1;
                let rows = if songs_only { &songs } else { &catalog };
                let body = serde_json::json!({"contents": rows}).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
            }
        };
        let result = tokio::select! {
            () = serve => panic!("loopback server stopped"),
            result = service.play(query, None, None) => result,
        };
        assert_eq!(calls, [1, 1]);
        let (track, dispatch, _) = result?;
        assert!(dispatch.started);
        Ok((service, track))
    }

    #[tokio::test]
    async fn separatorless_bilingual_songs_resolve_in_both_orders_after_wrappers() {
        for title in ["אור ירוק", "עננים"] {
            for query in [
                format!("{title} קו החוף"),
                format!("קו החוף {title}"),
                format!("השיר {title} קו החוף"),
                format!("קו החוף {title} track"),
            ] {
                let songs = bilingual_songs(title);
                let (_, track) = play_song_rows(&query, songs.clone(), songs).await.unwrap();
                assert_eq!(track.track_id, "qkStudio001");
                assert_eq!(track.title, title);
                assert_eq!(track.artist, "קו החוף");
                assert_eq!(track.channel_id.as_deref(), Some(SONG_PAGE));
            }
        }
    }

    #[tokio::test]
    async fn separatorless_strict_four_word_title_beats_localizable_songs_pair() {
        let query = "אור ירוק קו החוף";
        let catalog = bilingual_songs("אור ירוק");
        let mut songs = catalog.clone();
        songs.push(song_row("qkStrict001", query, "North Wind", OTHER_PAGE));
        let (_, track) = play_song_rows(query, songs, catalog).await.unwrap();
        assert_eq!(track.track_id, "qkStrict001");
    }

    #[tokio::test]
    async fn separatorless_strict_songs_winner_beats_localizable_general_catalog() {
        let query = "אור ירוק קו החוף";
        let songs = vec![song_row("qkStrict001", query, "North Wind", OTHER_PAGE)];
        let (_, track) = play_song_rows(query, songs, bilingual_songs("אור ירוק"))
            .await
            .unwrap();
        assert_eq!(track.track_id, "qkStrict001");
    }

    #[tokio::test]
    async fn separatorless_two_words_after_wrapper_stripping_are_refused() {
        let songs = vec![
            song_row("qkStudio001", "עננים", "Coastline", SONG_PAGE),
            song_row("qkOther0001", "Harbor", "החוף", SONG_PAGE),
        ];
        for query in ["עננים החוף", "שיר עננים החוף", "החוף עננים song"]
        {
            assert!(matches!(
                play_song_rows(query, songs.clone(), songs.clone()).await,
                Err(crate::music::MusicError::NoConfidentMatch)
            ));
        }
    }

    #[tokio::test]
    async fn separatorless_duplicate_localized_credit_on_another_page_is_refused() {
        let mut songs = bilingual_songs("אור ירוק");
        songs.push(song_row("qkOther0001", "Harbor", "קו החוף", OTHER_PAGE));
        assert!(matches!(
            play_song_rows("אור ירוק קו החוף", songs.clone(), songs).await,
            Err(crate::music::MusicError::NoConfidentMatch)
        ));
    }

    #[test]
    fn separatorless_competing_boundaries_and_unverified_spellings_leave_rows_untouched() {
        let unchanged = |query: &str, items: Vec<Value>| {
            let mut rows = Vec::new();
            collect_web_remix_search_candidates_depth(
                &Value::Array(items),
                0,
                &mut rows,
                &mut vec![],
            );
            assert!(rows.len() >= 2);
            let before: Vec<_> = rows.iter().map(|row| row.track.clone()).collect();
            localize_separatorless_song_credit(&mut rows, query);
            assert!(rows.iter().map(|row| &row.track).eq(&before));
        };
        let query = "אור ירוק קו החוף";
        for page in [SONG_PAGE, OTHER_PAGE] {
            let mut songs = bilingual_songs("אור ירוק");
            songs.push(song_row("qkOther0001", "קו החוף", "North Wind", page));
            songs.push(song_row("qkOther0002", "Harbor", "אור ירוק", page));
            unchanged(query, songs);
        }
        for (artist, witness, page) in [
            ("Coastline", "קו החוף", OTHER_PAGE),
            ("Coastline", "קו החוף", "unverified"),
            ("Coastline", "קו החוף Live", SONG_PAGE),
            ("Coastline Karaoke", "קו החוף", SONG_PAGE),
            ("החופים", "קו החוף", SONG_PAGE),
        ] {
            unchanged(
                query,
                vec![
                    song_row("qkStudio001", "אור ירוק", artist, SONG_PAGE),
                    song_row("qkOther0001", "Harbor", witness, page),
                ],
            );
        }
        unchanged("קו אור ירוק החוף", bilingual_songs("אור ירוק"));
        unchanged(query, bilingual_songs("אור ירוק נוסף"));
    }

    #[tokio::test]
    async fn separatorless_live_sibling_can_only_supply_the_artist_spelling() {
        let query = "אור ירוק קו החוף";
        let mut songs = bilingual_songs("אור ירוק");
        let (_, track) = play_song_rows(query, songs.clone(), songs.clone())
            .await
            .unwrap();
        assert_eq!(track.track_id, "qkStudio001");
        assert_eq!(track.title, "אור ירוק");
        songs.truncate(1);
        assert!(matches!(
            play_song_rows(query, songs.clone(), songs).await,
            Err(crate::music::MusicError::NoConfidentMatch)
        ));
    }

    #[tokio::test]
    async fn separatorless_localized_recording_replays_from_track_memory_cache() {
        let query = "אור ירוק קו החוף";
        let songs = bilingual_songs("אור ירוק");
        let (service, track) = play_song_rows(query, songs.clone(), songs).await.unwrap();
        assert_eq!(track.track_id, "qkStudio001");
        assert_eq!(track.artist, "קו החוף");
        let cache = service.track_cache().unwrap();
        assert_eq!(
            cache.lookup(query, "youtube_music", now_unix_epoch_secs()),
            Some(track.clone())
        );
        // The search listener is gone, so a second lookup cannot use either index.
        let (repeat, dispatch, _) = service.play(query, None, None).await.unwrap();
        assert!(dispatch.started);
        assert_eq!(repeat, track);
    }

    #[test]
    fn song_language_follows_the_requested_performer_and_parses_localized_results() {
        for (query, language, label) in [
            ("The Harbor by North Bay", "en", "Song"),
            ("שיר של אור אביב", "he", "שיר"),
            ("Январь группы Тихая река", "ru", "Песня"),
            ("North Star של אור אביב", "he", "שיר"),
            ("North Star של אור אביב live", "he", "שיר"),
            ("Январь группы Тихая река live", "ru", "Песня"),
            ("ספינה של North Bay", "en", "Song"),
        ] {
            assert_eq!(music_metadata_language(query), language);
            let rendered =
                serde_json::json!({"runs":[{"text":label},{"text":" • "},{"text":"Artist Name"}]});
            let parsed = parse_web_remix_subtitle(Some(&rendered));
            assert!(parsed.is_song_label);
            assert_eq!(parsed.artist.as_deref(), Some("Artist Name"));
        }
    }

    #[tokio::test]
    async fn web_remix_studio_search_enriches_album_and_rdamvm_resolves_radio_mix() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();
                    let body = if first.starts_with("POST /youtubei/v1/search") {
                        assert!(req.contains("\"WEB_REMIX\""));
                        assert!(lower.contains("x-youtube-client-name: 67"));
                        serde_json::json!({
                            "responseContext": { "visitorData": "CgtRemixVisitor%3D%3D" },
                            "contents": {
                                "tabbedSearchResultsRenderer": {
                                    "tabs": [{
                                        "tabRenderer": {
                                            "content": {
                                                "sectionListRenderer": {
                                                    "contents": [{
                                                        "musicShelfRenderer": {
                                                            "contents": [
                                                                {
                                                                    "musicResponsiveListItemRenderer": {
                                                                        "flexColumns": [
                                                                            {
                                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                                    "text": {
                                                                                        "runs": [{
                                                                                            "text": "Midnight City (Official Music Video)",
                                                                                            "navigationEndpoint": {
                                                                                                "watchEndpoint": {
                                                                                                    "videoId": "omvVid00001",
                                                                                                    "watchEndpointMusicSupportedConfigs": {
                                                                                                        "watchEndpointMusicConfig": {
                                                                                                            "musicVideoType": "MUSIC_VIDEO_TYPE_OMV"
                                                                                                        }
                                                                                                    }
                                                                                                }
                                                                                            }
                                                                                        }]
                                                                                    }
                                                                                }
                                                                            },
                                                                            {
                                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                                    "text": { "runs": [{ "text": "Video" }, { "text": " • " }, { "text": "M83" }, { "text": " • " }, { "text": "4:08" }] }
                                                                                }
                                                                            }
                                                                        ]
                                                                    }
                                                                },
                                                                {
                                                                    "musicResponsiveListItemRenderer": {
                                                                        "overlay": {
                                                                            "musicItemThumbnailOverlayRenderer": {
                                                                                "content": {
                                                                                    "musicPlayButtonRenderer": {
                                                                                        "playNavigationEndpoint": {
                                                                                            "watchEndpoint": {
                                                                                                "videoId": "atvSong0001",
                                                                                                "watchEndpointMusicSupportedConfigs": {
                                                                                                    "watchEndpointMusicConfig": {
                                                                                                        "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                                                                                                    }
                                                                                                }
                                                                                            }
                                                                                        }
                                                                                    }
                                                                                }
                                                                            }
                                                                        },
                                                                        "flexColumns": [
                                                                            {
                                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                                    "text": { "runs": [{ "text": "Midnight City" }] }
                                                                                }
                                                                            },
                                                                            {
                                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                                    "text": {
                                                                                        "runs": [
                                                                                            { "text": "Song" },
                                                                                            { "text": " • " },
                                                                                            {
                                                                                                "text": "M83",
                                                                                                "navigationEndpoint": {
                                                                                                    "browseEndpoint": {
                                                                                                        "browseId": "UCartist123",
                                                                                                        "browseEndpointContextSupportedConfigs": {
                                                                                                            "browseEndpointContextMusicConfig": {
                                                                                                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                                                            }
                                                                                                        }
                                                                                                    }
                                                                                                }
                                                                                            },
                                                                                            { "text": " • " },
                                                                                            {
                                                                                                "text": "Hurry Up, We're Dreaming",
                                                                                                "navigationEndpoint": {
                                                                                                    "browseEndpoint": {
                                                                                                        "browseId": "MPREb_m83Album",
                                                                                                        "browseEndpointContextSupportedConfigs": {
                                                                                                            "browseEndpointContextMusicConfig": {
                                                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                                                            }
                                                                                                        }
                                                                                                    }
                                                                                                }
                                                                                            }
                                                                                        ]
                                                                                    }
                                                                                }
                                                                            }
                                                                        ]
                                                                    }
                                                                }
                                                            ]
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        })
                    } else if first.starts_with("POST /youtubei/v1/browse") {
                        assert!(req.contains("\"MPREb_m83Album\""));
                        serde_json::json!({
                            "header": {
                                "musicResponsiveHeaderRenderer": {
                                    "title": { "runs": [{ "text": "Hurry Up, We're Dreaming" }] },
                                    "straplineTextOne": { "runs": [{ "text": "M83" }] },
                                    "thumbnail": {
                                        "musicThumbnailRenderer": {
                                            "thumbnail": {
                                                "thumbnails": [{ "url": "https://lh3.googleusercontent.com/album-art", "width": 544 }]
                                            }
                                        }
                                    }
                                }
                            },
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "atvSong0001" },
                                                "flexColumns": [{
                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                        "text": { "runs": [{ "text": "Midnight City" }] }
                                                    }
                                                }],
                                                "fixedColumns": [{
                                                    "musicResponsiveListItemFixedColumnRenderer": {
                                                        "text": { "runs": [{ "text": "4:03" }] }
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "atvSong0002" },
                                                "flexColumns": [{
                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                        "text": { "runs": [{ "text": "Reunion" }] }
                                                    }
                                                }],
                                                "fixedColumns": [{
                                                    "musicResponsiveListItemFixedColumnRenderer": {
                                                        "text": { "runs": [{ "text": "3:55" }] }
                                                    }
                                                }]
                                            }
                                        }
                                    ]
                                }
                            }
                        })
                    } else if first.starts_with("POST /youtubei/v1/next") {
                        assert!(req.contains("\"RDAMVMatvSong0001\""));
                        serde_json::json!({
                            "contents": {
                                "singleColumnMusicWatchNextResultsRenderer": {
                                    "tabbedRenderer": {
                                        "watchNextTabbedResultsRenderer": {
                                            "tabs": [{
                                                "tabRenderer": {
                                                    "content": {
                                                        "musicQueueRenderer": {
                                                            "content": {
                                                                "playlistPanelRenderer": {
                                                                    "contents": [
                                                                        {
                                                                            "playlistPanelVideoRenderer": {
                                                                                "videoId": "atvSong0001",
                                                                                "title": { "runs": [{ "text": "Midnight City" }] },
                                                                                "shortBylineText": { "runs": [{ "text": "M83" }] },
                                                                                "lengthText": { "runs": [{ "text": "4:03" }] }
                                                                            }
                                                                        },
                                                                        {
                                                                            "playlistPanelVideoRenderer": {
                                                                                "videoId": "radMix00001",
                                                                                "title": { "runs": [{ "text": "Wait" }] },
                                                                                "longBylineText": { "runs": [{ "text": "M83" }, { "text": " • " }, { "text": "Hurry Up, We're Dreaming" }] },
                                                                                "lengthText": { "runs": [{ "text": "5:43" }] }
                                                                            }
                                                                        },
                                                                        {
                                                                            "playlistPanelVideoRenderer": {
                                                                                "videoId": "radMix00002",
                                                                                "title": { "runs": [{ "text": "Outro" }] },
                                                                                "shortBylineText": { "runs": [{ "text": "M83" }] },
                                                                                "lengthText": { "runs": [{ "text": "4:07" }] }
                                                                            }
                                                                        }
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }]
                                        }
                                    }
                                }
                            }
                        })
                    } else {
                        serde_json::json!({})
                    };
                    let bytes = serde_json::to_vec(&body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();
        let studio = yt
            .fetch_web_remix_studio_tracks("Midnight City M83", 5)
            .await
            .unwrap();
        assert!(!studio.is_empty());
        assert_eq!(studio[0].track_id, "atvSong0001");
        assert_eq!(studio[0].title, "Midnight City");
        assert_eq!(studio[0].artist, "M83");
        assert_eq!(studio[0].album.as_deref(), Some("Hurry Up, We're Dreaming"));
        assert_eq!(studio[0].duration_ms, Some(243_000));
        assert_eq!(
            studio[0].cover_url.as_deref(),
            Some("https://lh3.googleusercontent.com/album-art")
        );

        let radio =
            crate::music::YouTubeAudioStreamResolver::resolve_radio_mix(&yt, "atvSong0001", 5)
                .await
                .unwrap();
        assert_eq!(radio.len(), 2);
        assert_eq!(radio[0].track_id, "radMix00001");
        assert_eq!(radio[0].title, "Wait");
        assert_eq!(radio[0].artist, "M83");
        assert_eq!(radio[0].album.as_deref(), Some("Hurry Up, We're Dreaming"));
        assert_eq!(radio[0].duration_ms, Some(343_000));
        assert_eq!(radio[1].track_id, "radMix00002");
        assert_eq!(radio[1].title, "Outro");
    }

    #[tokio::test]
    async fn ssrf_dns_guard_fails_closed_for_non_public_targets() {
        let strict = youtube_ssrf_policy(false);
        let private_url = format!("https://{}/a", std::net::Ipv4Addr::new(10, 0, 0, 5));
        assert!(validate_ssrf_url_with_dns("https://127.0.0.1/a", strict).await.is_err());
        assert!(validate_ssrf_url_with_dns(&private_url, strict).await.is_err());
        assert!(validate_ssrf_url_with_dns("https://[::1]/a", strict).await.is_err());
        assert!(validate_ssrf_url_with_dns("https://localhost/a", strict).await.is_err());
        assert!(
            validate_ssrf_url_with_dns("https://nonexistent.invalid/a", strict)
                .await
                .is_err()
        );
        assert!(validate_ssrf_url_with_dns("https://192.0.2.1/stream", strict).await.is_ok());
    }

    #[test]
    fn player_parser_extracts_short_description_and_allowlisted_caption_tracks() {
        let policy = youtube_ssrf_policy(false);
        let payload = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "title": "Tomato Pasta",
                "lengthSeconds": "612",
                "shortDescription": "0:00 Intro\n1:20 Sauce\n4:00 Serve"
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [
                        {
                            "baseUrl": "https://www.youtube.com/api/timedtext?v=qkPasta0003&lang=en",
                            "name": { "simpleText": "English" },
                            "languageCode": "en",
                            "isTranslatable": true
                        },
                        {
                            "baseUrl": "https://evil.example/api/timedtext?v=qkPasta0003&lang=he",
                            "name": { "simpleText": "Blocked Evil Host" },
                            "languageCode": "he",
                            "isTranslatable": true
                        }
                    ]
                }
            },
            "streamingData": {
                "formats": [
                    {
                        "url": "https://rr1.googlevideo.com/videoplayback?id=1",
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "height": 360,
                        "bitrate": 500000
                    }
                ]
            }
        });
        let parsed =
            parse_innertube_player_streams(&payload, "VISIONOS", YOUTUBE_VISIONOS_UA, policy)
                .unwrap();
        assert_eq!(
            parsed.short_description.as_deref(),
            Some("0:00 Intro\n1:20 Sauce\n4:00 Serve")
        );
        assert_eq!(parsed.caption_tracks.len(), 1);
        assert_eq!(parsed.caption_tracks[0].lang_code, "en");
        assert!(!parsed.caption_tracks[0].is_auto);
    }

    #[tokio::test]
    async fn enrichment_audio_only_captions_chapters_sponsorblock_and_clean_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let vid = "qkPasta0003";
        let prefix = crate::youtube_enrichment::sponsorblock_hash_prefix(vid);
        let prefix_clone = prefix.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let prefix_req = prefix_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let skip_path = format!("GET /api/skipSegments/{prefix_req}");
                    let brand_path = format!("GET /api/branding/{prefix_req}");
                    let reply = if first.starts_with(&skip_path) {
                        let body = serde_json::json!([{
                            "videoID": "qkPasta0003",
                            "segments": [
                                { "category": "sponsor", "actionType": "skip", "segment": [20.0, 45.0] },
                                { "category": "poi_highlight", "actionType": "poi", "segment": [215.0, 215.0] }
                            ]
                        }])
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with(&brand_path) {
                        let body = serde_json::json!({
                            "qkPasta0003": {
                                "titles": [
                                    { "title": "Clean Tomato Pasta Recipe", "votes": 10, "casualMode": false }
                                ]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /api/timedtext") && first.contains("tlang=he") {
                        let body = "WEBVTT\n\n00:00:10.000 --> 00:00:15.000\nהוסיפו שום טרי למחבת\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /api/timedtext") {
                        let body = "WEBVTT\n\n00:00:10.000 --> 00:00:15.000\nAdd minced garlic now\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("POST /youtubei/v1/next") {
                        let body = serde_json::json!({
                            "playerOverlays": {
                                "playerOverlayRenderer": {
                                    "decoratedPlayerBarRenderer": {
                                        "decoratedPlayerBarRenderer": {
                                            "playerBar": {
                                                "multiMarkersPlayerBarRenderer": {
                                                    "markersMap": [
                                                        {
                                                            "key": "HEATSEEKER",
                                                            "value": {
                                                                "heatmap": {
                                                                    "heatmapRenderer": {
                                                                        "heatMarkers": [
                                                                            { "heatMarkerRenderer": { "timeRangeStartMillis": 180000, "heatMarkerIntensityScoreNormalized": 0.95 } }
                                                                        ]
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_fixture()
                .with_innertube_base_url(&base_url)
                .unwrap()
                .with_sponsorblock_base_url(&base_url)
                .unwrap(),
        );
        yt.set_dearrow_enabled(true);
        let _ = yt.play(Some(vid), None).await.unwrap();

        let rev_before = yt.control_revision();
        assert!(yt.set_audio_only(true).unwrap());
        assert!(yt.control_revision() > rev_before);
        assert!(yt.playback_state().audio_only);

        // Strict ^[a-z]{2,3}$ validation on set_captions.
        assert!(yt.set_captions(true, Some("en&evil=1".into())).is_err());
        assert!(yt.set_captions(true, Some("EN".into())).is_err());
        let (cap_on, cap_lang) = yt.set_captions(true, Some("en".into())).unwrap();
        assert!(cap_on);
        assert_eq!(cap_lang.as_deref(), Some("en"));

        let track = YouTubeCaptionTrack {
            lang_code: "en".into(),
            name: "English".into(),
            base_url: format!("{base_url}/api/timedtext?v={vid}&lang=en"),
            is_auto: false,
        };
        yt.spawn_background_enrichment(
            vid.into(),
            612,
            Some("0:00 Intro\n1:30 Garlic Prep\n4:00 Simmer Sauce".into()),
            vec![track],
        );

        // Poll briefly for background task completion.
        for _ in 0..40 {
            let st = yt.playback_state();
            if !st.sponsor_segments.is_empty() && yt.active_caption_line(12_000).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let st = yt.playback_state();
        assert_eq!(st.chapters.len(), 3);
        assert_eq!(st.highlight_secs, Some(215));
        assert_eq!(st.sponsor_segments.len(), 1);
        assert_eq!(st.title.as_deref(), Some("Clean Tomato Pasta Recipe"));
        assert_eq!(
            yt.active_caption_line(12_000).as_deref(),
            Some("Add minced garlic now")
        );
        assert!(
            yt.compact_chapters_for_prompt()
                .unwrap()
                .contains("1:30 Garlic Prep")
        );
        assert_eq!(yt.find_moment_secs("garlic").map(|(s, _)| s), Some(90));
        assert_eq!(yt.find_moment_secs("best part").map(|(s, _)| s), Some(215));

        // Switch caption language to Hebrew -> fetches translated VTT via `&tlang=he`.
        yt.set_captions(true, Some("he".into())).unwrap();
        assert!(yt.fetch_captions_for_active().await >= 1);
        assert_eq!(
            yt.active_caption_line(12_000).as_deref(),
            Some("הוסיפו שום טרי למחבת")
        );

        // Seek works via seek_to.
        let sought = yt.seek_to(215).unwrap();
        assert_eq!(sought.position_secs, 215);

        // Switching to another video clears chapters, highlight, sponsors, cues, and resets audio_only.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let next_st = yt.playback_state();
        assert!(!next_st.audio_only);
        assert!(next_st.chapters.is_empty());
        assert_eq!(next_st.highlight_secs, None);
        assert!(next_st.sponsor_segments.is_empty());
        assert_eq!(yt.active_caption_line(12_000), None);

        // Fetch /next populates heatmap peak on active video without extra round-trips.
        let _ = yt.play(Some(vid), None).await.unwrap();
        let _ = yt.fetch_up_next(vid).await;
        assert_eq!(yt.playback_state().highlight_secs, Some(180));

        // Stop clears everything cleanly.
        assert!(yt.stop());
        let stopped = yt.playback_state();
        assert!(!stopped.audio_only);
        assert!(!stopped.captions_enabled);
        assert_eq!(stopped.caption_lang, None);
        assert!(stopped.chapters.is_empty());
        assert_eq!(stopped.highlight_secs, None);
        assert!(stopped.sponsor_segments.is_empty());
    }

    #[test]
    fn innertube_parsers_extract_canonical_channel_id() {
        let renderer = serde_json::json!({
            "videoId": "qkKidsChan1",
            "title": { "runs": [{ "text": "Counting Ducks" }] },
            "lengthText": { "simpleText": "3:15" },
            "ownerText": {
                "runs": [{
                    "text": "Little Pond Music",
                    "navigationEndpoint": {
                        "browseEndpoint": { "browseId": "UCQuackFixture0000000002" }
                    }
                }]
            }
        });
        let vid = parse_innertube_video_renderer(&renderer).expect("parse videoRenderer");
        assert_eq!(vid.channel_id.as_deref(), Some("UCQuackFixture0000000002"));

        let player = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "qkKidsChan1",
                "title": "Counting Ducks",
                "lengthSeconds": "195",
                "channelId": "UCQuackFixture0000000002"
            },
            "streamingData": {
                "formats": [{
                    "url": "https://rr1.googlevideo.com/videoplayback?id=1",
                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                    "height": 360,
                    "bitrate": 500000
                }]
            }
        });
        let streams = parse_innertube_player_streams(
            &player,
            "ANDROID_KIDS",
            YOUTUBE_ANDROID_KIDS_UA,
            youtube_ssrf_policy(false),
        )
        .expect("parse player streams");
        assert_eq!(
            streams.channel_id.as_deref(),
            Some("UCQuackFixture0000000002")
        );
    }

    #[tokio::test]
    async fn kids_mode_enforces_fail_closed_search_cast_eos_and_android_kids_order() {
        use crate::youtube_policy::{
            AllowedYouTubeChannel, RoomYouTubePolicy, YouTubeHistoryEntry, YouTubeHistoryStore,
            YouTubePolicyStore, YouTubePolicyUpdate,
        };

        let policy = Arc::new(
            YouTubePolicyStore::in_memory("unit-kids".into())
                .with_clock(Arc::new(|| (2026, 20261208, 14))),
        );
        let history = Arc::new(YouTubeHistoryStore::in_memory());
        let yt = YouTubeService::with_fixture();
        yt.set_policy_store(Arc::clone(&policy));
        yt.set_history_store(Arc::clone(&history));

        // Enable Kids Mode allowing ONLY Little Pond Music (qkDuckSng01 => UCQuackFixture0000000002).
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCQuackFixture0000000002".into(),
                    name: "Little Pond Music".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        // 1. Search filters strictly to allowlisted channel.
        let hits = yt.search("", 12).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].video_id, "qkDuckSng01");

        // 2. Client ladder promotes ANDROID_KIDS first in Kids Mode.
        let profiles = yt.ordered_player_profiles_for_video("qkDuckSng01");
        assert_eq!(profiles[0].client_name, "ANDROID_KIDS");

        // 3. Unallowlisted video play is rejected fail-closed.
        assert!(yt.play(Some("dQw4w9WgXcQ"), None).await.is_err());

        // 4. Cast NEVER fails open to synthetic "YouTube Cast" for unknown video IDs.
        let (lrev, srev) = (yt.launch_revision(), yt.stop_revision());
        let cast_err = yt
            .play_cast_video_if_unmodified_with_revisions(
                "zUnknownVid",
                0,
                lrev,
                srev,
                |commit| commit(),
            )
            .await
            .unwrap_err();
        assert!(
            cast_err.contains("Kids Mode"),
            "unexpected cast error: {cast_err}"
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Browsing);

        // 5. Allowlisted video plays cleanly and pre-populated unallowlisted up_next cannot advance on EOS.
        let pb = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        assert_eq!(pb.video_id.as_deref(), Some("qkDuckSng01"));
        let (rev_l, rev_s) = (yt.launch_revision(), yt.stop_revision());
        // Attempt to inject unallowlisted up_next directly; set_up_next filters it out.
        yt.set_up_next(vec![YouTubeVideo {
            category: "Music".into(),
            video_id: "dQw4w9WgXcQ".into(),
            title: "Blocked Jazz".into(),
            channel: "Quack Lounge".into(),
            channel_id: Some("UCQuackFixture0000000001".into()),
            duration_secs: 3600,
            thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
        }]);
        assert!(yt.playback_state().up_next.is_empty());
        assert_eq!(
            yt.start_eos_countdown_if_active(Some("qkDuckSng01"), Some(rev_l), Some(rev_s), 5),
            EosCountdownTick::FinishWithoutAutoplay
        );

        // 6. Calm Browse (without Kids Mode) drops Shorts (<= 60s or #shorts) and prioritizes history.
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                room: Some(RoomYouTubePolicy {
                    calm_browse: true,
                    kids_mode_enabled: false,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        history.record_position(YouTubeHistoryEntry {
            video_id: "qkPasta0003".into(),
            title: "Pasta".into(),
            channel: "Kitchen".into(),
            channel_id: Some("UCQuackFixture0000000004".into()),
            position_secs: 45,
            duration_secs: 612,
            audio_only: false,
            updated_at_epoch: 1_760_000_000,
        });
        let filtered = yt.filter_videos_for_policy(vec![
            YouTubeVideo {
                category: String::new(),
                video_id: "qkShort0001".into(),
                title: "Fast Trick #shorts".into(),
                channel: "Shorty".into(),
                channel_id: None,
                duration_secs: 180,
                thumb_url: "https://i.ytimg.com/vi/qkShort0001/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: String::new(),
                video_id: "qkShort0002".into(),
                title: "Quick Clip".into(),
                channel: "Shorty".into(),
                channel_id: None,
                duration_secs: 45,
                thumb_url: "https://i.ytimg.com/vi/qkShort0002/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: String::new(),
                video_id: "dQw4w9WgXcQ".into(),
                title: "Jazz".into(),
                channel: "Quack Lounge".into(),
                channel_id: Some("UCQuackFixture0000000001".into()),
                duration_secs: 3600,
                thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: String::new(),
                video_id: "qkPasta0003".into(),
                title: "Pasta".into(),
                channel: "Kitchen".into(),
                channel_id: Some("UCQuackFixture0000000004".into()),
                duration_secs: 612,
                thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
            },
        ]);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].video_id, "qkPasta0003");
        assert_eq!(filtered[1].video_id, "dQw4w9WgXcQ");

        // 7. erase_visitor_data clears persisted youtube-visitor.json.
        let dir = tempfile::tempdir().unwrap();
        let yt_disk = YouTubeService::with_fixture().with_state_dir(dir.path().to_path_buf());
        yt_disk.record_visitor_data_if_needed(Some("CgtTestVisitorData123456"));
        assert!(dir.path().join(YOUTUBE_VISITOR_STATE_FILE).exists());
        yt_disk.erase_visitor_data();
        assert!(!dir.path().join(YOUTUBE_VISITOR_STATE_FILE).exists());
        assert!(yt_disk.current_visitor_data().is_none());
    }

    #[tokio::test]
    async fn resolve_media_streams_rejects_unallowlisted_channel_in_kids_mode() {
        use crate::youtube_policy::{
            AllowedYouTubeChannel, RoomYouTubePolicy, YouTubePolicyStore, YouTubePolicyUpdate,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_first_client = Arc::new(Mutex::new(None::<String>));
        let seen_clone = Arc::clone(&seen_first_client);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                while raw.len() < 32 * 1024 {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdrs = String::from_utf8_lossy(&raw[..pos]);
                        content_len = hdrs.lines().find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        });
                    }
                    if let Some(he) = header_end
                        && raw.len().saturating_sub(he) >= content_len.unwrap_or(0)
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                {
                    let mut first = seen_clone.lock().unwrap();
                    if first.is_none() {
                        if req.contains("\"ANDROID_KIDS\"") {
                            *first = Some("ANDROID_KIDS".into());
                        } else if req.contains("\"VISIONOS\"") {
                            *first = Some("VISIONOS".into());
                        }
                    }
                }
                let body = serde_json::json!({
                    "playabilityStatus": { "status": "OK" },
                    "videoDetails": {
                        "videoId": "qkBlocked01",
                        "title": "Blocked Channel Video",
                        "lengthSeconds": "120",
                        "channelId": "UCNotAllowedChannel00001"
                    },
                    "streamingData": {
                        "formats": [{
                            "url": format!("http://{addr}/stream.mp4"),
                            "mimeType": "video/mp4",
                            "height": 360,
                            "bitrate": 500000
                        }]
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let policy = Arc::new(
            YouTubePolicyStore::in_memory("unit-kids".into())
                .with_clock(Arc::new(|| (2026, 20261208, 14))),
        );
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCAllowedOnly00000000001".into(),
                    name: "Allowed".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        yt.set_policy_store(policy);

        let err = yt.resolve_media_streams("qkBlocked01").await.unwrap_err();
        assert!(
            err.contains("allowlisted") || err.contains("Kids Mode"),
            "unexpected resolve error: {err}"
        );
        assert_eq!(
            seen_first_client.lock().unwrap().as_deref(),
            Some("ANDROID_KIDS")
        );
        server.abort();
    }

    #[tokio::test]
    async fn adversarial_audio_only_video_cap_midstream_policy_and_pinned_opus_fallback() {
        use crate::youtube_policy::{
            AllowedYouTubeChannel, RoomYouTubePolicy, YouTubeHistoryEntry, YouTubePolicyStore,
            YouTubePolicyUpdate,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Mock InnerTube: VISIONOS serves AAC/MP4 only; ANDROID_KIDS serves WebM/Opus + channelId.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp: Vec<u8> = if req.starts_with("GET /opus.webm") || req.starts_with("HEAD /opus.webm") {
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/webm\r\nContent-Length: 4\r\nConnection: close\r\n\r\n\x1a\x45\xdf\xa3".to_vec()
                } else if req.starts_with("GET /aac.m4a") || req.starts_with("GET /vid.mp4") {
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\n0000".to_vec()
                } else {
                    let is_android_kids = req.contains("ANDROID_KIDS");
                    let adaptive = if is_android_kids {
                        serde_json::json!([
                            {
                                "url": format!("http://{addr}/aac.m4a"),
                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                "bitrate": 128000
                            },
                            {
                                "url": format!("http://{addr}/opus.webm"),
                                "mimeType": "audio/webm; codecs=\"opus\"",
                                "bitrate": 160000
                            }
                        ])
                    } else {
                        serde_json::json!([
                            {
                                "url": format!("http://{addr}/vid.mp4"),
                                "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                "height": 720,
                                "fps": 30,
                                "bitrate": 900000
                            },
                            {
                                "url": format!("http://{addr}/aac.m4a"),
                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                "bitrate": 128000
                            }
                        ])
                    };
                    let body = serde_json::json!({
                        "playabilityStatus": { "status": "OK" },
                        "videoDetails": {
                            "videoId": "qkDuckSng01",
                            "title": "Five Little Ducks",
                            "lengthSeconds": "185",
                            "channelId": "UCQuackFixture0000000002"
                        },
                        "streamingData": { "adaptiveFormats": adaptive }
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .into_bytes()
                };
                let _ = sock.write_all(&resp).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let pinned_stream = yt.resolve_pinned_opus_stream("qkDuckSng01").await.unwrap();
        assert!(
            pinned_stream.audio_url.ends_with("/opus.webm"),
            "resolve_pinned_opus_stream must prefer ANDROID_KIDS WebM/Opus over AAC/MP4, got {}",
            pinned_stream.audio_url
        );
        assert_eq!(
            pinned_stream.channel_id.as_deref(),
            Some("UCQuackFixture0000000002")
        );
        server.abort();

        // 2. set_audio_only(false) must refuse restoring video once daily video cap is exhausted.
        let policy = Arc::new(
            YouTubePolicyStore::in_memory("unit-kids".into())
                .with_clock(Arc::new(|| (2026, 20261208, 14))),
        );
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCQuackFixture0000000002".into(),
                    name: "Little Pond Music".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    daily_limit_mins: 1,
                    count_audio_only_towards_limit: false,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(policy.record_monotonic_watch_secs(60, false).as_deref(), Some("daily_limit"));

        let yt2 = YouTubeService::with_fixture();
        yt2.set_policy_store(Arc::clone(&policy));
        let entry = YouTubeHistoryEntry {
            video_id: "qkDuckSng01".into(),
            title: "Five Little Ducks".into(),
            channel: "Little Pond Music".into(),
            channel_id: Some("UCQuackFixture0000000002".into()),
            position_secs: 20,
            duration_secs: 185,
            audio_only: true,
            updated_at_epoch: 1_760_000_000,
        };
        let (pb, _) = yt2
            .play_history_entry_if_stop_unmodified_and_run(&entry, yt2.stop_revision(), || ())
            .unwrap()
            .unwrap();
        assert!(pb.audio_only);
        assert!(
            yt2.set_audio_only(false).is_err(),
            "set_audio_only(false) must not bypass exhausted daily video cap"
        );
        assert!(yt2.playback_state().audio_only);

        // 3. Revoking active channel from allowlist stops active playback via enforce_active_policy.
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![]),
                ..Default::default()
            })
            .unwrap();
        assert!(yt2.enforce_active_policy().is_some());
        assert_eq!(yt2.playback_state().status, YouTubeStatus::Idle);
    }

    #[test]
    fn parse_youtube_url_extracts_video_id_and_timestamps_and_rejects_non_youtube_hosts() {
        assert_eq!(
            parse_youtube_url("https://youtu.be/dQw4w9WgXcQ"),
            Some(("dQw4w9WgXcQ".into(), None))
        );
        assert_eq!(
            parse_youtube_url("https://youtu.be/dQw4w9WgXcQ?t=90"),
            Some(("dQw4w9WgXcQ".into(), Some(90)))
        );
        assert_eq!(
            parse_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s"),
            Some(("dQw4w9WgXcQ".into(), Some(90)))
        );
        assert_eq!(
            parse_youtube_url("https://m.youtube.com/watch?v=qkDuckSng01&start=42"),
            Some(("qkDuckSng01".into(), Some(42)))
        );
        assert_eq!(
            parse_youtube_url("https://music.youtube.com/watch?v=qkLullaby02&list=RD123"),
            Some(("qkLullaby02".into(), None))
        );
        assert_eq!(
            parse_youtube_url("https://youtube.com/shorts/qkPasta0003?feature=share"),
            Some(("qkPasta0003".into(), None))
        );
        assert_eq!(
            parse_youtube_url("https://www.youtube.com/live/qkHeKids004?t=1h2m3s"),
            Some(("qkHeKids004".into(), Some(3723)))
        );

        // Negative controls: non-YouTube hosts, spoofed subdomains, bad schemes, invalid IDs.
        assert_eq!(parse_youtube_url("https://example.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(parse_youtube_url("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(parse_youtube_url("https://notyoutube.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(parse_youtube_url("javascript:alert(1)"), None);
        assert_eq!(parse_youtube_url("https://youtu.be/short"), None);
        assert_eq!(parse_youtube_url("https://www.youtube.com/channel/UC1234567890"), None);
    }

    #[test]
    fn format_lounge_pairing_code_normalizes_digits_and_rejects_noise() {
        assert_eq!(
            format_lounge_pairing_code("123456789012\n"),
            Some("123 456 789 012".into())
        );
        assert_eq!(
            format_lounge_pairing_code("123-456-789-012"),
            Some("123 456 789 012".into())
        );
        assert_eq!(
            format_lounge_pairing_code("123 456 789"),
            Some("123 456 789".into())
        );
        assert_eq!(format_lounge_pairing_code("<html>123456789012</html>"), None);
        assert_eq!(format_lounge_pairing_code("12345"), None);
        assert_eq!(format_lounge_pairing_code(""), None);
    }

    #[tokio::test]
    async fn lounge_get_pairing_code_fetches_and_formats_12_digit_code() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let ok = req.starts_with("POST /api/lounge/pairing/get_pairing_code?ctx=pair")
                    && req.contains("screen_id=scr-42")
                    && req.contains("lounge_token=tok-99")
                    && req.contains("access_type=permanent");
                let (status, body) = if ok {
                    ("200 OK", "987654321012")
                } else {
                    ("400 Bad Request", "bad")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let code = yt
            .lounge_get_pairing_code("scr-42", "tok-99", "QuackKitchen")
            .await
            .unwrap();
        assert_eq!(code, "987 654 321 012");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn lounge_secret_generation_and_percent_encoding_cover_base64_specials() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let fixture_b64 = "Ab+Cd/Ef==Gh+Ij/Kl==";
        let encoded_val = pct_encode(fixture_b64);
        assert!(
            encoded_val.contains("%2B")
                && encoded_val.contains("%2F")
                && encoded_val.contains("%3D")
        );

        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = Arc::clone(&captured);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first = req.lines().next().unwrap_or("").to_string();
                captured_srv.lock().unwrap().push(req.clone());
                let (status, ctype, body) =
                    if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        assert!(first.contains("enable_screen_id_secret_generation=true"));
                        (
                            "200 OK",
                            "application/json",
                            serde_json::json!({
                                "screenId": "scr-v2-64chars",
                                "screenIdSecret": fixture_b64,
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                        ("200 OK", "text/plain", "111222333444".to_string())
                    } else if first.starts_with("POST /api/lounge/bc/bind") && req.contains("count=0")
                    {
                        let frame = "[[0,[\"c\",\"sid-sec\",\"\",8]],[1,[\"S\",\"gs-sec\"]]]";
                        ("200 OK", "text/plain", format!("{}\n{}", frame.len(), frame))
                    } else {
                        ("200 OK", "text/plain", String::new())
                    };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let (sid, sec) = yt.lounge_generate_screen_id_with_secret().await.unwrap();
        assert_eq!(sid, "scr-v2-64chars");
        assert_eq!(sec.as_deref(), Some(fixture_b64));

        let code = yt
            .lounge_get_pairing_code_with_secret(&sid, "tok-99", "QuackKitchen", sec.as_deref())
            .await
            .unwrap();
        assert_eq!(code, "111 222 333 444");

        let (mut session, _) = yt
            .lounge_bind_open_with_secret(&sid, "tok-99", "dev-1", "QuackKitchen", sec.as_deref())
            .await
            .unwrap();
        let stream = yt
            .lounge_bind_stream_open_with_secret(
                &session,
                "tok-99",
                "dev-1",
                "QuackKitchen",
                sec.as_deref(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(matches!(stream, LoungeStreamOpen::Connected(_)));
        yt.lounge_post_volume_with_secret(
            &mut session,
            "tok-99",
            "dev-1",
            "QuackKitchen",
            sec.as_deref(),
            40,
            false,
        )
        .await
        .unwrap();
        let _ = srv.await;

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 5);
        for req in &reqs[1..] {
            assert!(
                req.contains(&format!("screenIdSecret={encoded_val}")),
                "request missing percent-encoded screenIdSecret: {req}"
            );
            assert!(
                req.contains("enforce_screen_id_secret_validation=true"),
                "request missing enforce_screen_id_secret_validation=true: {req}"
            );
            assert!(
                !req.contains(fixture_b64),
                "raw unencoded base64 '+'/'/'/'=' must never appear in wire request: {req}"
            );
        }
    }

    #[tokio::test]
    async fn lounge_bind_open_tags_screen_id_secret_403_without_leaking_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "<HTML><HEAD><TITLE>Invalid or missing screen id secret.</TITLE></HEAD></HTML>";
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let err = yt
            .lounge_bind_open_with_secret("scr-old", "tok-99", "dev-1", "Quack", None)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 403"), "err={err}");
        assert!(err.contains("screen_id_secret_invalid"), "err={err}");
        assert!(!err.contains("<HTML>"), "raw HTML must not enter error string: {err}");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn lounge_stream_pairing_and_post_endpoints_classify_invalid_screen_id_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = "<HTML><TITLE>Invalid or missing screen id secret.</TITLE></HTML>";
                    let resp = format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let mut session = YouTubeLoungeBindSession {
            sid: "sid-1".into(),
            gsessionid: "gs-1".into(),
            next_aid: 1,
            rid: 2,
            ofs: 0,
        };
        let pair_err = yt
            .lounge_get_pairing_code_with_secret("scr-1", "tok-1", "Quack", None)
            .await
            .unwrap_err();
        assert!(pair_err.contains("screen_id_secret_invalid"), "{pair_err}");

        let stream_res = yt
            .lounge_bind_stream_open_with_secret(
                &session,
                "tok-1",
                "dev-1",
                "Quack",
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(matches!(stream_res, LoungeStreamOpen::InvalidScreenIdSecret));

        let state_err = yt
            .lounge_post_now_playing_state_with_secret(
                &mut session,
                "tok-1",
                "dev-1",
                "Quack",
                None,
                &YouTubePlaybackState::default(),
                None,
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(state_err, LoungePostError::InvalidScreenIdSecret);
        assert!(state_err.is_invalid_screen_id_secret());

        let vol_err = yt
            .lounge_post_volume_with_secret(&mut session, "tok-1", "dev-1", "Quack", None, 40, false)
            .await
            .unwrap_err();
        assert_eq!(vol_err, LoungePostError::InvalidScreenIdSecret);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn lounge_stream_stalled_403_body_times_out_cleanly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                // Send 403 headers promising 64 bytes, then hold the socket open without body.
                let hdr = "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: 64\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let session = YouTubeLoungeBindSession {
            sid: "sid-1".into(),
            gsessionid: "gs-1".into(),
            next_aid: 1,
            rid: 2,
            ofs: 0,
        };
        let started = std::time::Instant::now();
        let res = yt
            .lounge_bind_stream_open_with_secret(
                &session,
                "tok-1",
                "dev-1",
                "Quack",
                None,
                Duration::from_millis(200),
            )
            .await
            .unwrap();
        assert!(
            matches!(res, LoungeStreamOpen::SessionExpired(403)),
            "stalled 403 body must fall back to generic SessionExpired(403)"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "403 error-body read must remain bounded, took {:?}",
            started.elapsed()
        );
        srv.abort();
    }

    #[tokio::test]
    async fn lounge_accepts_modern_64char_screen_id_80char_secret_and_183char_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let sid_64 = "a".repeat(64);
        let b64_80 = format!("{}a+b/c==", "B".repeat(73));
        assert_eq!(b64_80.len(), 80);
        let tok_183 = format!("{}-_{}", "T".repeat(90), "U".repeat(91));
        assert_eq!(tok_183.len(), 183);

        let sid_srv = sid_64.clone();
        let b64_srv = b64_80.clone();
        let tok_srv = tok_183.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let (ctype, body) = if first.starts_with("GET /api/lounge/pairing/generate_screen_id")
                {
                    (
                        "application/json",
                        serde_json::json!({
                            "screenId": sid_srv,
                            "screenIdSecret": b64_srv,
                        })
                        .to_string(),
                    )
                } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch") {
                    (
                        "application/json",
                        serde_json::json!({
                            "screens": [{
                                "screenId": sid_srv,
                                "loungeToken": tok_srv,
                                "expiration": 9_999_999_999_000u64,
                            }]
                        })
                        .to_string(),
                    )
                } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                    ("text/plain", "123456789012".to_string())
                } else {
                    (
                        "text/plain",
                        "58\n[[0,[\"c\",\"0123456789ABCDEF\",\"\",8]],[1,[\"S\",\"gsess-0123456789abcdef0123456789\"]]]\n".to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap();
        let (sid, sec_opt) = yt.lounge_generate_screen_id_with_secret().await.unwrap();
        assert_eq!(sid, sid_64);
        assert_eq!(sec_opt.as_deref(), Some(b64_80.as_str()));

        let (tok, exp) = yt.lounge_get_lounge_token(&sid).await.unwrap();
        assert_eq!(tok, tok_183);
        assert_eq!(exp, Some(9_999_999_999_000));

        let code = yt
            .lounge_get_pairing_code_with_secret(&sid, &tok, "Quack", sec_opt.as_deref())
            .await
            .unwrap();
        assert_eq!(code, "123 456 789 012");

        let (session, _cmds) = yt
            .lounge_bind_open_with_secret(&sid, &tok, "dev-1", "Quack", sec_opt.as_deref())
            .await
            .unwrap();
        assert_eq!(session.sid, "0123456789ABCDEF");
        assert_eq!(session.gsessionid, "gsess-0123456789abcdef0123456789");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn web_remix_subtitle_preserves_multi_artist_filters_cyrillic_noise_and_localizes_general()
    {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let artist_run = |name: &str, id: &str| {
            serde_json::json!({
                "text": name,
                "navigationEndpoint": {
                    "browseEndpoint": {
                        "browseId": id,
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {
                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                            }
                        }
                    }
                }
            })
        };
        let album_run = |name: &str, id: &str| {
            serde_json::json!({
                "text": name,
                "navigationEndpoint": {
                    "browseEndpoint": {
                        "browseId": id,
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {
                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                            }
                        }
                    }
                }
            })
        };
        let duet_sub = serde_json::json!({
            "runs": [
                { "text": "Song" },
                { "text": " • " },
                artist_run("Artist A", "UC0000000000000000000001"),
                { "text": " & " },
                artist_run("Artist B", "UC0000000000000000000002"),
                { "text": " • " },
                album_run("Shared Album", "MPREb_sharedAlbum"),
                { "text": " • " },
                { "text": "3:20" }
            ]
        });
        let parsed = parse_web_remix_subtitle(Some(&duet_sub));
        assert_eq!(parsed.artist.as_deref(), Some("Artist A & Artist B"));
        assert!(!parsed.single_artist_page);
        assert_eq!(parsed.album.as_deref(), Some("Shared Album"));
        assert_eq!(parsed.duration_secs, Some(200));

        // Separators (", " and " & ") between 3 artist runs must never leak into fallback album.
        let trio_sub = serde_json::json!({
            "runs": [
                { "text": "песня" },
                { "text": " • " },
                artist_run("Artist A", "UC0000000000000000000001"),
                { "text": ", " },
                artist_run("Artist B", "UC0000000000000000000002"),
                { "text": " & " },
                artist_run("Artist C", "UC0000000000000000000003"),
                { "text": " • " },
                { "text": "2:45" }
            ]
        });
        let trio = parse_web_remix_subtitle(Some(&trio_sub));
        assert_eq!(trio.artist.as_deref(), Some("Artist A & Artist B & Artist C"));
        assert!(!trio.single_artist_page);
        assert_eq!(trio.album, None);
        assert!(trio.is_song_label);

        // Cyrillic noise filter matches both capitalized and lowercase Russian labels.
        for noise in ["Песня", "песня", "Видео", "видео", "Альбом", "альбом"] {
            assert!(is_music_subtitle_noise(noise), "{noise}");
        }
        assert!(!is_music_subtitle_noise("Кино"));

        // MusicSearch::General also localizes single-artist-page credits while keeping multi-artist untouched.
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = server.accept().await {
                let _req = read_full_http_request(&mut sock).await;
                let page = "UC0000000000000000000001";
                let other = "UC0000000000000000000002";
                let body = serde_json::json!({
                    "contents": {
                        "musicShelfRenderer": {
                            "contents": [
                                {
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": "qkGenLoc001" },
                                        "flexColumns": [
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "אור ירוק" }] } } },
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                { "text": "שיר" }, { "text": " • " },
                                                artist_run("Coastline", page),
                                                { "text": " • " }, { "text": "3:00" }
                                            ] } } }
                                        ]
                                    }
                                },
                                {
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": "qkGenLoc002" },
                                        "flexColumns": [
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "אור ירוק (Live)" }] } } },
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                { "text": "שיר" }, { "text": " • " },
                                                artist_run("קו החוף", page),
                                                { "text": " • " }, { "text": "3:10" }
                                            ] } } }
                                        ]
                                    }
                                },
                                {
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": "qkGenDuet03" },
                                        "flexColumns": [
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "אור ירוק" }] } } },
                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                { "text": "שיר" }, { "text": " • " },
                                                artist_run("Coastline", page),
                                                { "text": " & " },
                                                artist_run("Guest", other),
                                                { "text": " • " }, { "text": "3:05" }
                                            ] } } }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                });
                let bytes = serde_json::to_vec(&body).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            }
        });
        let client = reqwest::Client::new();
        let (tracks, _) = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::General("אור ירוק של קו החוף"),
            10,
        )
        .await
        .unwrap();
        let single = tracks.iter().find(|t| t.track_id == "qkGenLoc001").unwrap();
        assert_eq!(single.artist, "קו החוף");
        let duet = tracks.iter().find(|t| t.track_id == "qkGenDuet03").unwrap();
        assert_eq!(duet.artist, "Coastline & Guest");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn web_remix_skips_album_browse_when_direct_atv_complete_and_never_displaces_direct_hits()
    {
        use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let browse_calls = Arc::new(AtomicUsize::new(0));
        let browse_c = Arc::clone(&browse_calls);

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let browse_c = Arc::clone(&browse_c);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("POST /youtubei/v1/browse") {
                        browse_c.fetch_add(1, StdOrdering::Relaxed);
                        let tracks: Vec<_> = (1..=15)
                            .map(|i| {
                                serde_json::json!({
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": format!("albTrk000{i:02}") },
                                        "flexColumns": [{
                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                "text": { "runs": [{ "text": format!("Unrelated Track {i}") }] }
                                            }
                                        }],
                                        "fixedColumns": [{
                                            "musicResponsiveListItemFixedColumnRenderer": {
                                                "text": { "runs": [{ "text": "3:15" }] }
                                            }
                                        }]
                                    }
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "header": {
                                "musicResponsiveHeaderRenderer": {
                                    "title": { "runs": [{ "text": "Big Album" }] },
                                    "straplineTextOne": { "runs": [{ "text": "Other Artist" }] }
                                }
                            },
                            "contents": { "musicShelfRenderer": { "contents": tracks } }
                        })
                    } else if req.contains("Complete Direct") {
                        serde_json::json!({
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [{
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "dirAtv00001" },
                                            "flexColumns": [
                                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Complete Direct" }] } } },
                                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                    { "text": "Song" }, { "text": " • " },
                                                    { "text": "Mira Vale" }, { "text": " • " },
                                                    {
                                                        "text": "Glass Atlas",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "MPREb_skipMe",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    { "text": " • " }, { "text": "3:42" }
                                                ] } } }
                                            ]
                                        }
                                    }]
                                }
                            }
                        })
                    } else if req.contains("Variant Trap") {
                        // Direct ATV result is a Live variant (matches token "Variant" + artist)
                        // while the real studio recording lives inside the album browse card.
                        serde_json::json!({
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "varAtv00001" },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Variant Trap (Live)" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Song" }, { "text": " • " },
                                                        { "text": "Mira Vale" }, { "text": " • " },
                                                        { "text": "3:40" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "MPREb_studioAlbum",
                                                        "browseEndpointContextSupportedConfigs": {
                                                            "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                        }
                                                    }
                                                },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Variant Trap" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "Mira Vale" }] } } }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        })
                    } else {
                        // Incomplete direct search (OMV + album card): triggers fallback browse,
                        // but direct matching hit must still outrank unrelated album tracks.
                        serde_json::json!({
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "flexColumns": [
                                                    {
                                                        "musicResponsiveListItemFlexColumnRenderer": {
                                                            "text": {
                                                                "runs": [{
                                                                    "text": "Fallback Song",
                                                                    "navigationEndpoint": {
                                                                        "watchEndpoint": {
                                                                            "videoId": "dirHit00001",
                                                                            "watchEndpointMusicSupportedConfigs": {
                                                                                "watchEndpointMusicConfig": { "musicVideoType": "MUSIC_VIDEO_TYPE_OMV" }
                                                                            }
                                                                        }
                                                                    }
                                                                }]
                                                            }
                                                        }
                                                    },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Video" }, { "text": " • " }, { "text": "Mira Vale" }, { "text": " • " }, { "text": "3:10" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "MPREb_bigAlbum",
                                                        "browseEndpointContextSupportedConfigs": {
                                                            "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                        }
                                                    }
                                                },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Fallback Album" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "Other Artist" }] } } }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        })
                    };
                    let bytes = serde_json::to_vec(&body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let client = reqwest::Client::new();
        let (direct, _) = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::General("Complete Direct Mira Vale"),
            20,
        )
        .await
        .unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].track_id, "dirAtv00001");
        assert_eq!(
            browse_calls.load(StdOrdering::Relaxed),
            0,
            "complete direct ATV hit must skip extra /browse RTT"
        );

        let (fallback, _) = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::General("Fallback Song Mira Vale"),
            20,
        )
        .await
        .unwrap();
        assert_eq!(browse_calls.load(StdOrdering::Relaxed), 1);
        assert_eq!(
            fallback[0].track_id, "dirHit00001",
            "direct matching hit must outrank unrelated album-browse tracks"
        );

        // A live-variant direct ATV hit fails catalog selection, so album browse MUST still run.
        let _ = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::General("Variant Trap by Mira Vale"),
            20,
        )
        .await
        .unwrap();
        assert_eq!(
            browse_calls.load(StdOrdering::Relaxed),
            2,
            "variant or unrelated direct ATV hit must NOT skip album /browse fallback"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn web_remix_preserves_direct_atv_rank_without_duration_and_keeps_songs_index_order() {
        use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let browse_calls = Arc::new(AtomicUsize::new(0));
        let browse_c = Arc::clone(&browse_calls);

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let browse_c = Arc::clone(&browse_c);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("POST /youtubei/v1/browse") {
                        browse_c.fetch_add(1, StdOrdering::Relaxed);
                        serde_json::json!({
                            "header": {
                                "musicResponsiveHeaderRenderer": {
                                    "title": { "runs": [{ "text": "Little Meadow Pony" }] },
                                    "straplineTextOne": { "runs": [{ "text": "Obscure Single Artist" }] }
                                }
                            },
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [{
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "obsSgl00001" },
                                            "flexColumns": [{
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Little Meadow Pony" }] }
                                                }
                                            }],
                                            "fixedColumns": [{
                                                "musicResponsiveListItemFixedColumnRenderer": {
                                                    "text": { "runs": [{ "text": "2:05" }] }
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }
                        })
                    } else if req.contains("EgWKAQIIAWoMEA4QChADEAQQCRAF") {
                        // Songs index: Rank #0 is canonical plural studio recording; Rank #1 is
                        // obscure literal-substring upload. Organic Songs-index order must win.
                        serde_json::json!({
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "canSng00001" },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Little Meadow Ponies" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Song" }, { "text": " • " },
                                                        { "text": "Canonical Studio Band" }, { "text": " • " },
                                                        { "text": "2:01" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "obsSng00002" },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Little Meadow Pony" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Song" }, { "text": " • " },
                                                        { "text": "Obscure Cover Act" }, { "text": " • " },
                                                        { "text": "2:15" }
                                                    ] } } }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        })
                    } else {
                        // General search omits duration/album on direct ATV rows (live WEB_REMIX
                        // layout) and includes a bottom-shelf self-titled single album hint.
                        serde_json::json!({
                            "contents": {
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                                                        "text": "Little Meadow Ponies | Sing Along Compilation",
                                                        "navigationEndpoint": {
                                                            "watchEndpoint": {
                                                                "videoId": "vidUgc00001",
                                                                "watchEndpointMusicSupportedConfigs": {
                                                                    "watchEndpointMusicConfig": { "musicVideoType": "MUSIC_VIDEO_TYPE_UGC" }
                                                                }
                                                            }
                                                        }
                                                    }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Video" }, { "text": " • " }, { "text": "Big Video Channel" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                                                        "text": "Little Meadow Ponies",
                                                        "navigationEndpoint": {
                                                            "watchEndpoint": {
                                                                "videoId": "canAtv00001",
                                                                "watchEndpointMusicSupportedConfigs": {
                                                                    "watchEndpointMusicConfig": { "musicVideoType": "MUSIC_VIDEO_TYPE_ATV" }
                                                                }
                                                            }
                                                        }
                                                    }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Song" }, { "text": " • " }, { "text": "Canonical Studio Band" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                                                        "text": "Little Meadow Pony",
                                                        "navigationEndpoint": {
                                                            "watchEndpoint": {
                                                                "videoId": "obsAtv00002",
                                                                "watchEndpointMusicSupportedConfigs": {
                                                                    "watchEndpointMusicConfig": { "musicVideoType": "MUSIC_VIDEO_TYPE_ATV" }
                                                                }
                                                            }
                                                        }
                                                    }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Song" }, { "text": " • " }, { "text": "Obscure Cover Act" }
                                                    ] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "MPREb_obscureSingle",
                                                        "browseEndpointContextSupportedConfigs": {
                                                            "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                        }
                                                    }
                                                },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Little Meadow Pony" }] } } },
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                                                        { "text": "Single" }, { "text": " • " }, { "text": "Obscure Single Artist" }
                                                    ] } } }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        })
                    };
                    let bytes = serde_json::to_vec(&body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let client = reqwest::Client::new();
        let (general, _) = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::General("Little Meadow Pony"),
            20,
        )
        .await
        .unwrap();
        assert_eq!(
            browse_calls.load(StdOrdering::Relaxed),
            0,
            "direct ATV row without duration must satisfy catalog selection and skip single browse"
        );
        assert_eq!(general[0].track_id, "canAtv00001");
        assert_eq!(general[1].track_id, "obsAtv00002");

        let (songs, _) = query_web_remix_studio_tracks(
            &client,
            &base_url,
            None,
            MusicSearch::Songs("Little Meadow Pony"),
            20,
        )
        .await
        .unwrap();
        assert_eq!(
            songs[0].track_id, "canSng00001",
            "Songs index must keep organic Rank #0 ahead of obscure exact-substring cover"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn audio_only_stream_resolve_uses_open_range_skips_video_and_isolates_video_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let video_probes = Arc::new(AtomicUsize::new(0));
        let audio_probes = Arc::new(AtomicUsize::new(0));
        let player_calls = Arc::new(AtomicUsize::new(0));
        let range_headers = Arc::new(Mutex::new(Vec::<String>::new()));
        let vp = Arc::clone(&video_probes);
        let ap = Arc::clone(&audio_probes);
        let pc = Arc::clone(&player_calls);
        let rh = Arc::clone(&range_headers);

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let vp = Arc::clone(&vp);
                let ap = Arc::clone(&ap);
                let pc = Arc::clone(&pc);
                let rh = Arc::clone(&rh);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("POST /youtubei/v1/player") {
                        pc.fetch_add(1, StdOrdering::Relaxed);
                        let body = serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": {
                                "videoId": "aUdIoOnLy01",
                                "title": "Quiet Tune",
                                "lengthSeconds": "180",
                                "channelId": "UC0000000000000000000001"
                            },
                            "streamingData": {
                                "adaptiveFormats": [
                                    {
                                        "itag": 136,
                                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                        "bitrate": 1_200_000,
                                        "width": 1280,
                                        "height": 720,
                                        "url": format!("http://{addr}/video-403")
                                    },
                                    {
                                        "itag": 140,
                                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                        "bitrate": 128_000,
                                        "url": format!("http://{addr}/audio-ok")
                                    }
                                ]
                            }
                        });
                        let bytes = serde_json::to_vec(&body).unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&bytes).await;
                    } else if first.starts_with("GET /video-403") {
                        vp.fetch_add(1, StdOrdering::Relaxed);
                        let _ = sock
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first.starts_with("GET /audio-ok") {
                        ap.fetch_add(1, StdOrdering::Relaxed);
                        if let Some(range) = range_header(&req) {
                            rh.lock().unwrap().push(range.to_string());
                        }
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nX")
                            .await;
                    }
                });
            }
        });

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();
        let resolved =
            crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "aUdIoOnLy01")
                .await
                .unwrap();
        assert_eq!(resolved.audio_url, format!("http://{addr}/audio-ok"));
        assert_eq!(
            video_probes.load(StdOrdering::Relaxed),
            0,
            "audio-only resolve must never probe video_url"
        );
        assert_eq!(audio_probes.load(StdOrdering::Relaxed), 1);
        assert_eq!(*range_headers.lock().unwrap(), ["bytes=0-"]);

        // Second audio-only call hits stream_cache with zero additional network probes.
        let cached =
            crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "aUdIoOnLy01")
                .await
                .unwrap();
        assert_eq!(cached.audio_url, format!("http://{addr}/audio-ok"));
        assert_eq!(audio_probes.load(StdOrdering::Relaxed), 1);
        assert_eq!(player_calls.load(StdOrdering::Relaxed), 1);

        // Full video resolve must NOT reuse the audio-only cached entry and must probe video_url.
        assert!(yt.resolve_media_streams("aUdIoOnLy01").await.is_err());
        assert!(
            video_probes.load(StdOrdering::Relaxed) >= 1,
            "video resolve must probe video_url instead of trusting audio-only cache"
        );
        srv.abort();
    }
}
