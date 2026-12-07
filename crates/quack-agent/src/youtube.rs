// SPDX-License-Identifier: GPL-3.0-or-later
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
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::security::{is_loopback_host, validate_parsed_ssrf_url, validate_ssrf_url, HttpSchemePolicy, SsrfPolicy};
use crate::voice::ensure_rustls_crypto_provider;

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
pub const DEFAULT_YOUTUBE_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_YOUTUBE_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_INNERTUBE_JSON_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_YOUTUBE_REDIRECTS: usize = 3;
pub const YOUTUBE_WEB_CLIENT_VERSION: &str = "2.20260601.00.00";
pub const YOUTUBE_ANDROID_CLIENT_VERSION: &str = "20.10.38";
pub const YOUTUBE_ANDROID_UA: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 14; gzip)";
pub const YOUTUBE_ANDROID_VR_CLIENT_VERSION: &str = "1.65.10";
pub const YOUTUBE_ANDROID_VR_UA: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
pub const YOUTUBE_IOS_PRODUCER_CLIENT_VERSION: &str = "0.147.945";
pub const YOUTUBE_IOS_PRODUCER_UA: &str =
    "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
pub const YOUTUBE_IOS_CLIENT_VERSION: &str = "20.10.4";
pub const YOUTUBE_IOS_UA: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const YOUTUBE_CONSENT_COOKIE: &str = "CONSENT=YES+cb.20210328-17-p0.en+FX+999; SOCS=CAI";
const MAX_INNERTUBE_JSON_DEPTH: usize = 48;
const YOUTUBE_STREAM_CACHE_TTL: Duration = Duration::from_secs(600);
const YOUTUBE_STREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const YT_DLP_FORMAT: &str = "bestvideo[height<=720][fps<=30][vcodec^=avc1]+bestaudio[acodec^=mp4a]/bestvideo[height<=720][vcodec^=avc1]+bestaudio[acodec^=mp4a]/best[height<=720][ext=mp4]/best[height<=720]";
const MAX_YOUTUBE_HISTORY: usize = 20;
/// Default browse/search result count (multiple of 3-col landscape and 2-col portrait grids).
pub const DEFAULT_YOUTUBE_BROWSE_LIMIT: usize = 12;

pub(crate) fn is_valid_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

async fn read_bounded_bytes(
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

/// Resolved direct CDN playback stream URLs for native GStreamer playback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedYouTubeStreams {
    pub video_url: Option<String>,
    pub audio_url: Option<String>,
    pub muxed_url: Option<String>,
    pub duration_secs: Option<u64>,
    pub title: Option<String>,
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
    pub duration_secs: u64,
    pub thumb_url: String,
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
                duration_secs: 3600,
                thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkDuckSng01".into(),
                title: "Five Little Ducks — Kids Sing-Along".into(),
                channel: "Little Pond Music".into(),
                duration_secs: 185,
                thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkLullaby02".into(),
                title: "Gentle Piano Lullaby for Bedtime".into(),
                channel: "Quiet Night Studio".into(),
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Cooking".into(),
                video_id: "qkPasta0003".into(),
                title: "10-Minute Weeknight Tomato Pasta".into(),
                channel: "Everyday Kitchen".into(),
                duration_secs: 612,
                thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkHeKids004".into(),
                title: "שירי ילדים שמחים — ברווזונים".into(),
                channel: "מוזיקה למשפחה".into(),
                duration_secs: 240,
                thumb_url: "https://i.ytimg.com/vi/qkHeKids004/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Music".into(),
                video_id: "qkRuLull005".into(),
                title: "Спокойная колыбельная для малышей".into(),
                channel: "Тихий вечер".into(),
                duration_secs: 900,
                thumb_url: "https://i.ytimg.com/vi/qkRuLull005/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkKidsA0006".into(),
                title: "Blippi Explores the Fire Truck — Kids Adventure".into(),
                channel: "Kids Workshop".into(),
                duration_secs: 420,
                thumb_url: "https://i.ytimg.com/vi/qkKidsA0006/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Kids".into(),
                video_id: "qkKidsB0007".into(),
                title: "Wheels on the Bus — Happy Kids Sing-Along".into(),
                channel: "Sunny Kids Band".into(),
                duration_secs: 210,
                thumb_url: "https://i.ytimg.com/vi/qkKidsB0007/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkNature008".into(),
                title: "Morning Forest Birds & Brook — 4K Nature".into(),
                channel: "Quiet Nature Cinema".into(),
                duration_secs: 2400,
                thumb_url: "https://i.ytimg.com/vi/qkNature008/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Nature".into(),
                video_id: "qkNature009".into(),
                title: "Alpine Rain & Cedar Leaves — Nature Ambience".into(),
                channel: "Wilderness Soundscape".into(),
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkNature009/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Music".into(),
                video_id: "qkMusic0010".into(),
                title: "Acoustic Morning Coffee — Warm Guitar Music".into(),
                channel: "Countertop Records".into(),
                duration_secs: 1320,
                thumb_url: "https://i.ytimg.com/vi/qkMusic0010/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: "Cooking".into(),
                video_id: "qkCook00011".into(),
                title: "Crispy Roast Potatoes & Herb Oil — Kitchen Guide".into(),
                channel: "Hearth & Pan".into(),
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

    Some(YouTubeVideo {
        category: sanitize_text(item.get("genre").and_then(Value::as_str).unwrap_or(""), 48),
        video_id,
        title,
        channel,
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

async fn post_json_with_safe_redirects(
    client: &reqwest::Client,
    initial_url: &str,
    body: &Value,
    user_agent: &str,
    allow_loopback: bool,
    label: &str,
) -> Result<reqwest::Response, String> {
    let policy = youtube_ssrf_policy(allow_loopback);
    let mut current_url = validate_ssrf_url(initial_url, policy)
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
            validate_parsed_ssrf_url(&next_url, policy)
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

pub(crate) async fn query_innertube_search(
    client: &reqwest::Client,
    base_url: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<YouTubeVideo>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 20);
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
            "hl": "en",
            "gl": "US"
        }
    });
    let mut body = serde_json::json!({
        "context": context,
        "query": q,
        "params": "EgIQAQ%3D%3D"
    });
    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    for page in 0..2 {
        let resp = post_json_with_safe_redirects(
            client, &url, &body, "Mozilla/5.0", allow_loopback, "youtube innertube search",
        ).await?;
        if !resp.status().is_success() {
            return Err(format!("youtube innertube search HTTP {}", resp.status()));
        }
        let val = read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube search").await?;
        collect_innertube_videos_depth(&val, limit, 0, &mut seen, &mut out);
        if page == 1 || out.len() >= limit {
            break;
        }
        let Some(token) = search_continuation(&val, 0) else { break };
        body = serde_json::json!({"context": context, "continuation": token});
    }
    Ok(out)
}

#[async_trait]
impl YouTubeCatalogProvider for HttpYouTubeInnertubeProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        query_innertube_search(&self.client, &self.base_url, query, limit).await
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
            duration_secs: 0,
            thumb_url,
        }))
    }
}

fn extract_innertube_text(val: Option<&Value>) -> String {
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
    let parts: Vec<&str> = raw.trim().split(':').collect();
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

fn parse_innertube_video_renderer(obj: &Value) -> Option<YouTubeVideo> {
    let video_id = obj.get("videoId")?.as_str()?.trim().to_string();
    if !is_valid_youtube_video_id(&video_id) {
        return None;
    }
    if is_live_video_renderer(obj) {
        return None;
    }
    let title = sanitize_text(extract_innertube_text(obj.get("title")).trim(), 160);
    if title.trim().is_empty() {
        return None;
    }
    let raw_dur = match obj.get("lengthText") {
        Some(lt) => extract_innertube_text(Some(lt)),
        None => extract_overlay_duration_text(obj)?,
    };
    if raw_dur.trim().eq_ignore_ascii_case("LIVE") {
        return None;
    }
    let duration_secs = parse_duration_hms_or_ms(&raw_dur)?;
    let channel_raw = [
        obj.get("ownerText"),
        obj.get("longBylineText"),
        obj.get("shortBylineText"),
    ]
    .into_iter()
    .map(|v| sanitize_text(extract_innertube_text(v).trim(), 96))
    .find(|s| !s.trim().is_empty());
    let channel = channel_raw.unwrap_or_else(|| "YouTube".to_string());
    let thumb_url = pick_innertube_thumbnail(obj)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    Some(YouTubeVideo {
        category: String::new(),
        video_id,
        title,
        channel,
        duration_secs,
        thumb_url,
    })
}

fn parse_innertube_lockup_view_model(obj: &Value) -> Option<YouTubeVideo> {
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
        duration_secs: duration_secs.unwrap_or(0),
        thumb_url,
    })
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
            .or_else(|| map.values().find_map(|child| search_continuation(child, depth + 1))),
        Value::Array(items) => items.iter().find_map(|child| search_continuation(child, depth + 1)),
        _ => None,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubePlaybackState {
    pub status: YouTubeStatus,
    pub viewer_backend: YouTubeViewerBackend,
    pub viewer_url: Option<String>,
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration_secs: u64,
    pub position_secs: u64,
    pub thumb_url: Option<String>,
    #[serde(default = "default_true")]
    pub autoplay_next: bool,
    #[serde(default)]
    pub up_next: Vec<YouTubeVideo>,
    #[serde(default)]
    pub eos_countdown_secs: Option<u8>,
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
            duration_secs: 0,
            position_secs: 0,
            thumb_url: None,
            autoplay_next: true,
            up_next: Vec::new(),
            eos_countdown_secs: None,
            pending_seek: None,
        }
    }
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
    browse_category: Mutex<String>,
    device_link: Mutex<DeviceLink>,
    device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    innertube_base_url: String,
    http: reqwest::Client,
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
            browse_category: Mutex::new("All".to_string()),
            device_link: Mutex::new(DeviceLink {
                state: YouTubeLinkState::Unlinked,
                device_code: None,
                generation: 0,
            }),
            device_flow_cfg,
            innertube_base_url: DEFAULT_YOUTUBE_INNERTUBE_BASE_URL.to_string(),
            http,
            #[cfg(test)]
            before_stop_lock_hook: Mutex::new(None),
            #[cfg(test)]
            before_commit_lock_hook: Mutex::new(None),
            #[cfg(test)]
            in_commit_hook: Mutex::new(None),
        })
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
        } else if st == YouTubeStatus::Browsing {
            pb.pending_seek = None;
            pb.status = YouTubeStatus::Browsing;
            pb.viewer_url = None;
            pb.video_id = None;
            pb.title = None;
            pb.channel = None;
            pb.duration_secs = 0;
            pb.position_secs = 0;
            pb.thumb_url = None;
            pb.eos_countdown_secs = None;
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
                    Ok(results) => (Some(true), Some(results)),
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
        (
            pb.clone(),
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
        let results = if category == Some("Latest played") {
            self.latest_played(clamped)
        } else {
            self.provider.search(query, clamped).await?
        };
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
        let results = if category == Some("Latest played") {
            self.latest_played(clamped)
        } else {
            self.provider.search(query, clamped).await?
        };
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
    ) -> Result<(YouTubeVideo, Option<Vec<YouTubeVideo>>), String> {
        if self.viewer_backend == YouTubeViewerBackend::NativeGStreamer && !self.viewer_ready() {
            return Err(
                "YouTube native video player is offline; cannot start playback right now.".into(),
            );
        }
        if let Some(vid) = video_id.map(str::trim).filter(|s| !s.is_empty()) {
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
                Ok((v, None))
            } else if let Some(v) = self.provider.get_video(vid).await? {
                Ok((v, None))
            } else {
                Err(format!("YouTube video '{vid}' not found"))
            }
        } else if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let results = self.provider.search(q, DEFAULT_YOUTUBE_BROWSE_LIMIT).await?;
            let first = results
                .first()
                .cloned()
                .ok_or_else(|| format!("no YouTube results for '{q}'"))?;
            Ok((first, Some(results)))
        } else {
            Err("youtube.play requires video_id or query".into())
        }
    }

    /// Play a video by `video_id` or by searching `query` and picking the top result.
    pub async fn play(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
    ) -> Result<YouTubePlaybackState, String> {
        let (video, search_results) = self.resolve_play_video(video_id, query).await?;
        let mut pb = self.playback.lock().unwrap();
        if let Some(results) = search_results {
            *self.last_results.lock().unwrap() = results;
        }
        Ok(self.commit_video_playback_locked(&mut pb, video, 0, true))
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
        self.play_if_current_and_run(
            video_id,
            query,
            expected_stop_rev,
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
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        let (video, search_results) = self.resolve_play_video(video_id, query).await?;
        #[cfg(test)]
        if let Some(hook) = self.before_commit_lock_hook.lock().unwrap().take() {
            hook();
        }
        let mut pb = self.playback.lock().unwrap();
        if self.stop_revision.load(Ordering::Acquire) != expected_stop_rev {
            return Ok(None);
        }
        let mut commit_slot = Some((video, search_results, on_commit));
        let mut commit_now = || -> (YouTubePlaybackState, R) {
            let (video, search_results, on_commit) = commit_slot
                .take()
                .expect("play_if_current_and_run commit closure invoked once");
            if let Some(results) = search_results {
                *self.last_results.lock().unwrap() = results;
            }
            let state = self.commit_video_playback_locked(&mut pb, video, 0, true);
            #[cfg(test)]
            if let Some(hook) = self.in_commit_hook.lock().unwrap().take() {
                hook();
            }
            let side = on_commit();
            (state, side)
        };
        Ok(with_guard(&mut commit_now))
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
        let cached = self
            .last_results
            .lock()
            .unwrap()
            .iter()
            .find(|v| v.video_id == vid)
            .cloned();
        Ok(if let Some(v) = cached {
            v
        } else if let Ok(Some(v)) = self.provider.get_video(vid).await {
            v
        } else {
            YouTubeVideo {
                category: String::new(),
                video_id: vid.to_string(),
                title: "YouTube Video".to_string(),
                channel: "YouTube Cast".to_string(),
                duration_secs: 0,
                thumb_url: format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg"),
            }
        })
    }

    pub async fn play_cast_video_with_revisions(
        &self,
        video_id: &str,
        position_secs: u64,
    ) -> Result<(YouTubePlaybackState, u64, u64), String> {
        let vid = video_id.trim();
        let video = self.resolve_cast_video_metadata(vid).await?;
        Ok(self.commit_video_playback_with_revisions(video, position_secs, true))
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
        let vid = video_id.trim();
        let video = self.resolve_cast_video_metadata(vid).await?;
        let mut pb = self.playback.lock().unwrap();
        if self.launch_revision.load(Ordering::Acquire) != expected_launch_revision
            || self.stop_revision.load(Ordering::Acquire) != expected_stop_revision
        {
            return Ok(None);
        }
        let mut committed = None;
        let mut video_slot = Some(video);
        let mut commit = || {
            let Some(video) = video_slot.take() else {
                return;
            };
            let playback = self.commit_video_playback_locked(&mut pb, video, position_secs, true);
            let launch_rev = self.launch_revision.load(Ordering::Acquire);
            let stop_rev = self.stop_revision.load(Ordering::Acquire);
            committed = Some((playback, launch_rev, stop_rev));
        };
        run_if_current(&mut commit);
        Ok(committed)
    }

    fn commit_video_playback_internal(
        &self,
        video: YouTubeVideo,
        position_secs: u64,
        push_outgoing_to_history: bool,
    ) -> YouTubePlaybackState {
        self.commit_video_playback_with_revisions(video, position_secs, push_outgoing_to_history)
            .0
    }

    fn commit_video_playback_with_revisions(
        &self,
        video: YouTubeVideo,
        position_secs: u64,
        push_outgoing_to_history: bool,
    ) -> (YouTubePlaybackState, u64, u64) {
        let mut pb = self.playback.lock().unwrap();
        let playback =
            self.commit_video_playback_locked(&mut pb, video, position_secs, push_outgoing_to_history);
        let launch_rev = self.launch_revision.load(Ordering::Acquire);
        let stop_rev = self.stop_revision.load(Ordering::Acquire);
        (playback, launch_rev, stop_rev)
    }

    fn commit_video_playback_locked(
        &self,
        pb: &mut YouTubePlaybackState,
        video: YouTubeVideo,
        position_secs: u64,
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
        let up_next = self.filter_up_next_candidates(&pb.up_next, &video_id);
        let recent_video = YouTubeVideo {
            video_id: video_id.clone(),
            thumb_url: thumb_url.clone(),
            ..video.clone()
        };

        *pb = YouTubePlaybackState {
            status: YouTubeStatus::Playing,
            viewer_backend: self.viewer_backend,
            viewer_url: Some(viewer_url),
            video_id: Some(video_id),
            title: Some(video.title),
            channel: Some(video.channel),
            duration_secs: video.duration_secs,
            position_secs: clamped_pos,
            thumb_url: Some(thumb_url),
            autoplay_next,
            up_next,
            eos_countdown_secs: None,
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
        self.launch_revision.fetch_add(1, Ordering::AcqRel);
        if clamped_pos > 0 {
            self.seek_revision.fetch_add(1, Ordering::AcqRel);
        }
        pb.clone()
    }

    fn filter_up_next_candidates(
        &self,
        existing: &[YouTubeVideo],
        current_video_id: &str,
    ) -> Vec<YouTubeVideo> {
        let recent = self.recent_ids.lock().unwrap().clone();
        let mut seen = HashSet::new();
        seen.insert(current_video_id.to_string());
        let mut out = Vec::new();
        for v in existing {
            if seen.insert(v.video_id.clone()) && !recent.iter().any(|r| r == &v.video_id) {
                out.push(v.clone());
            }
        }
        if out.is_empty() {
            let results = self.last_results.lock().unwrap();
            for v in results.iter() {
                if seen.insert(v.video_id.clone()) && !recent.iter().any(|r| r == &v.video_id) {
                    out.push(v.clone());
                }
            }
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

    fn peek_next_video_locked(&self, pb: &YouTubePlaybackState) -> Option<YouTubeVideo> {
        if let Some(first) = pb.up_next.first() {
            return Some(first.clone());
        }
        let current = pb.video_id.as_deref();
        let recent = self.recent_ids.lock().unwrap();
        let results = self.last_results.lock().unwrap();
        results
            .iter()
            .find(|v| Some(v.video_id.as_str()) != current && !recent.iter().any(|r| r == &v.video_id))
            .cloned()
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
        if pb.autoplay_next && self.peek_next_video_locked(&pb).is_some() {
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
        let next_video = if !pb.up_next.is_empty() {
            Some(pb.up_next.remove(0))
        } else {
            let current = pb.video_id.as_deref();
            let recent = self.recent_ids.lock().unwrap();
            let results = self.last_results.lock().unwrap();
            results
                .iter()
                .find(|v| {
                    Some(v.video_id.as_str()) != current
                        && !recent.iter().any(|r| r == &v.video_id)
                })
                .cloned()
        };
        let Some(next_video) = next_video else {
            self.finish_eos_without_autoplay_locked(&mut pb);
            on_finish();
            return EosAutoplayAdvance::FinishWithoutAutoplay;
        };
        let playback = self.commit_video_playback_locked(&mut pb, next_video, 0, true);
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
            let mut pb = self.commit_video_playback_internal(video, position_secs, false);
            if !up_next.is_empty() {
                self.set_up_next(up_next);
                pb = self.playback.lock().unwrap().clone();
            }
            pb
        } else {
            let mut pb = self.playback.lock().unwrap();
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                status: YouTubeStatus::Browsing,
                viewer_backend: self.viewer_backend,
                viewer_url: Some(YOUTUBE_TV_URL.to_string()),
                autoplay_next,
                up_next,
                ..YouTubePlaybackState::default()
            };
            self.launch_revision.fetch_add(1, Ordering::AcqRel);
            self.bump_stop_revision_locked();
            self.control_revision.fetch_add(1, Ordering::AcqRel);
            pb.clone()
        }
    }

    fn set_up_next_locked(pb: &mut YouTubePlaybackState, videos: Vec<YouTubeVideo>) {
        let current = pb.video_id.clone().unwrap_or_default();
        let mut seen = HashSet::new();
        if !current.is_empty() {
            seen.insert(current);
        }
        pb.up_next = videos
            .into_iter()
            .filter(|v| seen.insert(v.video_id.clone()))
            .collect();
    }

    pub fn set_up_next(&self, videos: Vec<YouTubeVideo>) {
        let mut pb = self.playback.lock().unwrap();
        Self::set_up_next_locked(&mut pb, videos);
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
        Self::set_up_next_locked(&mut pb, videos);
        true
    }

    pub fn peek_next_video(&self) -> Option<YouTubeVideo> {
        let pb = self.playback.lock().unwrap();
        self.peek_next_video_locked(&pb)
    }

    fn pop_next_video_locked(&self, pb: &mut YouTubePlaybackState) -> Option<YouTubeVideo> {
        if !pb.up_next.is_empty() {
            return Some(pb.up_next.remove(0));
        }
        let current = pb.video_id.as_deref();
        let recent = self.recent_ids.lock().unwrap();
        let results = self.last_results.lock().unwrap();
        results
            .iter()
            .find(|v| Some(v.video_id.as_str()) != current && !recent.iter().any(|r| r == &v.video_id))
            .cloned()
    }

    pub fn pop_next_video(&self) -> Option<YouTubeVideo> {
        let mut pb = self.playback.lock().unwrap();
        self.pop_next_video_locked(&mut pb)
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
    /// Excludes current and recently played videos, including when falling back to `last_results`.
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
            let body = serde_json::json!({
                "context": {
                    "client": {
                        "clientName": "WEB",
                        "clientVersion": YOUTUBE_WEB_CLIENT_VERSION,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "videoId": vid
            });
            if let Ok(resp) = post_json_with_safe_redirects(
                &self.http,
                &url,
                &body,
                "Mozilla/5.0",
                allow_loopback,
                "youtube innertube next",
            )
            .await
                && resp.status().is_success()
                && let Ok(val) =
                    read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube next").await
            {
                let mut seen = excluded.clone();
                let mut out = Vec::with_capacity(10);
                collect_innertube_videos_depth(&val, 10, 0, &mut seen, &mut out);
                if !out.is_empty() {
                    return out;
                }
            }
        }

        tracing::warn!(video_id = vid, "YouTube Innertube up-next returned no playable suggestions; falling back to last_results");
        let results = self.last_results.lock().unwrap().clone();
        let mut seen = excluded;
        results
            .into_iter()
            .filter(|v| seen.insert(v.video_id.clone()))
            .take(10)
            .collect()
    }

    /// Resolve direct CDN streams (`video_url`, `audio_url`, `muxed_url`) for `video_id`
    /// via Innertube `/youtubei/v1/player` (`ANDROID` -> `ANDROID_VR` -> `IOS`), probing candidate
    /// URLs for 200/206 before accepting, with sandboxed `yt-dlp` fallback and 600 s caching.
    pub async fn resolve_media_streams(
        &self,
        video_id: &str,
    ) -> Result<ResolvedYouTubeStreams, String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let ytdlp_bin = (clean_base == DEFAULT_YOUTUBE_INNERTUBE_BASE_URL).then_some("yt-dlp");
        self.resolve_media_streams_inner(video_id, ytdlp_bin, None).await
    }

    async fn resolve_media_streams_inner(
        &self,
        video_id: &str,
        ytdlp_bin: Option<&str>,
        qjs_override: Option<&Path>,
    ) -> Result<ResolvedYouTubeStreams, String> {
        let vid = video_id.trim();
        if !is_valid_youtube_video_id(vid) {
            return Err(format!("invalid YouTube video_id '{vid}'"));
        }

        {
            let mut cache = self.stream_cache.lock().unwrap();
            if cache.len() > 64 {
                cache.retain(|_, (ts, _)| ts.elapsed() < YOUTUBE_STREAM_CACHE_TTL);
            }
            if let Some((cached_at, streams)) = cache.get(vid)
                && cached_at.elapsed() < YOUTUBE_STREAM_CACHE_TTL
            {
                return Ok(streams.clone());
            }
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

        let mut errors = Vec::new();
        let mut fallback_muxed: Option<ResolvedYouTubeStreams> = None;
        for profile in INNERTUBE_PLAYER_PROFILES {
            match self
                .fetch_innertube_player_streams(&url, vid, profile, allow_loopback, policy)
                .await
            {
                Ok(streams)
                    if (streams.video_url.is_some() && streams.audio_url.is_some())
                        || streams.muxed_url.is_some() =>
                {
                    let has_split = streams.video_url.is_some() && streams.audio_url.is_some();
                    if has_split {
                        let v_url = streams.video_url.as_deref().unwrap_or("");
                        let a_url = streams.audio_url.as_deref().unwrap_or("");
                        let mut split_err: Option<String> = None;
                        if should_probe_url(v_url)
                            && let Err(pe) = probe_stream_url(
                                &self.http,
                                v_url,
                                streams.user_agent.as_deref(),
                                policy,
                            )
                            .await
                        {
                            split_err = Some(pe);
                        }
                        if split_err.is_none()
                            && should_probe_url(a_url)
                            && let Err(pe) = probe_stream_url(
                                &self.http,
                                a_url,
                                streams.user_agent.as_deref(),
                                policy,
                            )
                            .await
                        {
                            split_err = Some(pe);
                        }
                        if let Some(pe) = split_err {
                            errors.push(format!("{}: {pe}", profile.client_name));
                            if fallback_muxed.is_none()
                                && let Some(mux) = streams.muxed_url.as_deref()
                            {
                                let mux_ok = if should_probe_url(mux) {
                                    probe_stream_url(
                                        &self.http,
                                        mux,
                                        streams.user_agent.as_deref(),
                                        policy,
                                    )
                                    .await
                                    .is_ok()
                                } else {
                                    true
                                };
                                if mux_ok {
                                    fallback_muxed = Some(ResolvedYouTubeStreams {
                                        video_url: None,
                                        audio_url: None,
                                        ..streams
                                    });
                                }
                            }
                            continue;
                        }
                        self.stream_cache
                            .lock()
                            .unwrap()
                            .insert(vid.to_string(), (Instant::now(), streams.clone()));
                        return Ok(streams);
                    } else if let Some(mux) = streams.muxed_url.as_deref() {
                        if should_probe_url(mux)
                            && let Err(pe) = probe_stream_url(
                                &self.http,
                                mux,
                                streams.user_agent.as_deref(),
                                policy,
                            )
                            .await
                        {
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
                Err(e) => errors.push(format!("{}: {e}", profile.client_name)),
            }
        }

        if let Some(streams) = fallback_muxed {
            self.stream_cache
                .lock()
                .unwrap()
                .insert(vid.to_string(), (Instant::now(), streams.clone()));
            return Ok(streams);
        }

        if let Some(bin) = ytdlp_bin {
            match resolve_with_yt_dlp_cmd(vid, policy, bin, qjs_override).await {
                Ok(streams)
                    if (streams.video_url.is_some() && streams.audio_url.is_some())
                        || streams.muxed_url.is_some() =>
                {
                    self.stream_cache
                        .lock()
                        .unwrap()
                        .insert(vid.to_string(), (Instant::now(), streams.clone()));
                    return Ok(streams);
                }
                Ok(_) => errors.push("yt-dlp: no usable stream URLs returned".to_string()),
                Err(e) => errors.push(format!("yt-dlp: {e}")),
            }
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
        profile: &InnertubePlayerProfile,
        allow_loopback: bool,
        policy: SsrfPolicy,
    ) -> Result<ResolvedYouTubeStreams, String> {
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
        let body = serde_json::json!({
            "context": { "client": client_obj },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let resp = post_json_with_safe_redirects(
            &self.http,
            player_url,
            &body,
            profile.user_agent,
            allow_loopback,
            "youtube innertube player",
        )
        .await?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let payload =
            read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube player").await?;
        parse_innertube_player_streams(&payload, profile.user_agent, policy)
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
                let next_video = self
                    .pop_next_video_locked(&mut pb)
                    .ok_or_else(|| "no next YouTube video available".to_string())?;
                let _ = self.commit_video_playback_locked(&mut pb, next_video, 0, true);
            }
            "previous" => {
                let prev_video = {
                    let mut hist = self.history.lock().unwrap();
                    hist.pop()
                }
                .ok_or_else(|| "no previous YouTube video in history".to_string())?;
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
                let _ = self.commit_video_playback_locked(&mut pb, prev_video, 0, false);
            }
            "pause" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to pause".into());
                }
                pb.status = YouTubeStatus::Paused;
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "resume" | "play" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to resume".into());
                }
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
                self.bump_stop_revision_locked();
                self.control_revision.fetch_add(1, Ordering::AcqRel);
            }
            "stop" => {
                let autoplay_next = pb.autoplay_next;
                *pb = YouTubePlaybackState {
                    viewer_backend: self.viewer_backend,
                    autoplay_next,
                    ..YouTubePlaybackState::default()
                };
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
            let autoplay_next = pb.autoplay_next;
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                autoplay_next,
                ..YouTubePlaybackState::default()
            };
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

    /// Generate a fresh YouTube Lounge `screenId`.
    pub async fn lounge_generate_screen_id(&self) -> Result<String, String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let url = format!("{clean_base}/api/lounge/pairing/generate_screen_id");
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
        let screen_id = body.trim().to_string();
        if !is_valid_lounge_token(&screen_id) {
            return Err("invalid lounge screen_id returned".into());
        }
        Ok(screen_id)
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
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let query = form_encode(&[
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
        ]);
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
        if !resp.status().is_success() {
            return Err(format!("lounge bc/bind open HTTP {}", resp.status()));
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
            },
            cmds,
        ))
    }

    /// Perform one bounded BrowserChannel long-poll (`GET /api/lounge/bc/bind`) and parse commands.
    pub async fn lounge_bind_poll(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        poll_timeout: Duration,
    ) -> Result<Vec<YouTubeLoungeCommand>, String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let aid_str = session.next_aid.to_string();
        let query = form_encode(&[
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
        ]);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let resp = self
            .http
            .get(&url)
            .timeout(poll_timeout)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .send()
            .await
            .map_err(|e| format!("lounge bc/bind poll error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("lounge bc/bind poll HTTP {}", resp.status()));
        }
        let text = read_bounded_text(resp, MAX_YOUTUBE_JSON_BYTES, "lounge bc/bind poll").await?;
        let (max_aid, cmds) = parse_lounge_payload(&text);
        if max_aid > session.next_aid {
            session.next_aid = max_aid;
        }
        for cmd in &cmds {
            if let YouTubeLoungeCommand::GSessionId { gsessionid } = cmd
                && !gsessionid.is_empty()
            {
                session.gsessionid = gsessionid.clone();
            }
        }
        Ok(cmds)
    }

    /// Post `nowPlaying` / `onStateChange` acknowledgment back to the mobile YouTube Lounge session.
    pub async fn lounge_post_now_playing(
        &self,
        session: &mut YouTubeLoungeBindSession,
        lounge_token: &str,
        device_id: &str,
        screen_name: &str,
        state: &YouTubePlaybackState,
    ) -> Result<(), String> {
        let clean_base = self.innertube_base_url.trim_end_matches('/');
        let rid_str = session.rid.to_string();
        session.rid = session.rid.saturating_add(1);
        let query = form_encode(&[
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
        ]);
        let url = format!("{clean_base}/api/lounge/bc/bind?{query}");
        let state_code = match state.status {
            YouTubeStatus::Playing => "1",
            YouTubeStatus::Paused => "2",
            YouTubeStatus::Idle | YouTubeStatus::Browsing => "0",
        };
        let pos_str = state.position_secs.to_string();
        let dur_str = state.duration_secs.to_string();
        let vid_str = state.video_id.as_deref().unwrap_or("");
        let body = form_encode(&[
            ("count", "1"),
            ("ofs", "0"),
            ("req0__sc", "onStateChange"),
            ("req0_videoId", vid_str),
            ("req0_currentTime", &pos_str),
            ("req0_duration", &dur_str),
            ("req0_state", state_code),
        ]);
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
            .map_err(|e| format!("lounge post state error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("lounge post state HTTP {}", resp.status()));
        }
        Ok(())
    }
}

#[async_trait]
impl crate::music::YouTubeAudioStreamResolver for YouTubeService {
    async fn resolve_audio_stream(
        &self,
        video_id: &str,
    ) -> Result<crate::music::ResolvedAudioStream, String> {
        let streams = self.resolve_media_streams(video_id).await?;
        let audio_url = streams
            .muxed_url
            .or(streams.audio_url)
            .ok_or_else(|| format!("no audio stream resolved for YouTube video '{video_id}'"))?;
        Ok(crate::music::ResolvedAudioStream {
            audio_url,
            mime: None,
            duration_secs: streams.duration_secs,
        })
    }
}

struct InnertubePlayerProfile {
    client_name: &'static str,
    client_version: &'static str,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    android_sdk_version: Option<u32>,
    user_agent: &'static str,
}

const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[
    InnertubePlayerProfile {
        client_name: "IOS_PRODUCER",
        client_version: YOUTUBE_IOS_PRODUCER_CLIENT_VERSION,
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        android_sdk_version: None,
        user_agent: YOUTUBE_IOS_PRODUCER_UA,
    },
    InnertubePlayerProfile {
        client_name: "ANDROID",
        client_version: YOUTUBE_ANDROID_CLIENT_VERSION,
        device_make: "Google",
        device_model: "Pixel 8",
        os_name: "Android",
        os_version: "14",
        android_sdk_version: Some(34),
        user_agent: YOUTUBE_ANDROID_UA,
    },
    InnertubePlayerProfile {
        client_name: "ANDROID_VR",
        client_version: YOUTUBE_ANDROID_VR_CLIENT_VERSION,
        device_make: "Oculus",
        device_model: "Quest 3",
        os_name: "Android",
        os_version: "12L",
        android_sdk_version: Some(32),
        user_agent: YOUTUBE_ANDROID_VR_UA,
    },
    InnertubePlayerProfile {
        client_name: "IOS",
        client_version: YOUTUBE_IOS_CLIENT_VERSION,
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        android_sdk_version: None,
        user_agent: YOUTUBE_IOS_UA,
    },
];

fn parse_innertube_player_streams(
    val: &Value,
    user_agent: &str,
    policy: SsrfPolicy,
) -> Result<ResolvedYouTubeStreams, String> {
    let status = val
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status != "OK" {
        let reason = val
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or(status);
        return Err(format!("playabilityStatus={status} ({reason})"));
    }

    let title = val
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 160))
        .filter(|s| !s.is_empty());
    let duration_secs = val
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        });

    let mut best_video: Option<(i32, u64, String)> = None;
    let mut best_audio: Option<(i32, u64, String)> = None;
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
                let is_aac = mime.contains("audio/mp4") || mime.contains("mp4a");
                let tier_score = if is_aac { 20_000 } else { 10_000 };
                if best_audio
                    .as_ref()
                    .is_none_or(|(s, br, _)| (tier_score, bitrate) > (*s, *br))
                {
                    best_audio = Some((tier_score, bitrate, raw_url.to_string()));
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

    Ok(ResolvedYouTubeStreams {
        video_url: best_video.map(|(_, _, u)| u),
        audio_url: best_audio.map(|(_, _, u)| u),
        muxed_url: best_muxed.map(|(_, _, u)| u).or(hls_fallback),
        duration_secs,
        title,
        user_agent: Some(user_agent.to_string()),
    })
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
    client: &reqwest::Client,
    initial_url: &str,
    user_agent: Option<&str>,
    policy: SsrfPolicy,
) -> Result<(), String> {
    let mut current_url = validate_ssrf_url(initial_url, policy)
        .map_err(|e| format!("probe blocked URL: {e}"))?;
    let ua = user_agent.filter(|s| !s.is_empty()).unwrap_or("Mozilla/5.0");

    for hop in 0..=MAX_YOUTUBE_REDIRECTS {
        let resp = client
            .get(current_url.clone())
            .timeout(YOUTUBE_STREAM_PROBE_TIMEOUT)
            .header(reqwest::header::USER_AGENT, ua)
            .header(reqwest::header::RANGE, "bytes=0-")
            .send()
            .await
            .map_err(|e| format!("probe error: {}", e.without_url()))?;

        if resp.status().is_redirection() {
            if hop >= MAX_YOUTUBE_REDIRECTS {
                return Err(format!("probe exceeded {MAX_YOUTUBE_REDIRECTS} redirects"));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "probe redirect missing Location header".to_string())?;
            let next_url = current_url
                .join(loc)
                .map_err(|_| "probe invalid redirect Location".to_string())?;
            validate_parsed_ssrf_url(&next_url, policy)
                .map_err(|e| format!("probe blocked redirect target: {e}"))?;
            current_url = next_url;
            continue;
        }

        if resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::PARTIAL_CONTENT
        {
            return Ok(());
        }
        return Err(format!("stream probe HTTP {}", resp.status()));
    }
    Err("probe exceeded redirect budget".into())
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
        if validate_ssrf_url(trimmed, policy).is_ok() {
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
        muxed_url,
        duration_secs: None,
        title: None,
        user_agent: Some("Mozilla/5.0".to_string()),
    })
}

/// Persisted YouTube Lounge screen registration state (`<state_dir>/youtube-lounge.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeLoungeScreenCredentials {
    pub screen_id: String,
    pub lounge_token: String,
    pub pairing_code: Option<String>,
    pub expiration_unix_ms: Option<u64>,
}

/// Active BrowserChannel session state for YouTube Lounge long-polling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeLoungeBindSession {
    pub sid: String,
    pub gsessionid: String,
    pub next_aid: i64,
    pub rid: u64,
}

/// Decoded remote-control command arriving from a paired mobile YouTube app over Lounge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YouTubeLoungeCommand {
    SessionInit { sid: String },
    GSessionId { gsessionid: String },
    SetPlaylist {
        video_id: String,
        current_time_secs: u64,
        list_id: Option<String>,
    },
    Play,
    Pause,
    SeekTo { position_secs: u64 },
    StopVideo,
    Next,
    Previous,
    GetNowPlaying,
    Noop,
}

fn is_valid_lounge_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Parse YouTube BrowserChannel chunked frames (`<len>\n<json>` or standalone JSON arrays)
/// into `(next_aid, decoded_commands)`.
pub fn parse_lounge_payload(raw: &str) -> (i64, Vec<YouTubeLoungeCommand>) {
    let mut cmds = Vec::new();
    let mut next_aid = 0i64;
    let mut idx = 0usize;
    let bytes = raw.as_bytes();

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b'[' {
            let remaining = &raw[idx..];
            let mut de = serde_json::Deserializer::from_str(remaining).into_iter::<Value>();
            if let Some(Ok(val)) = de.next() {
                next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                let consumed = de.byte_offset();
                if consumed == 0 {
                    break;
                }
                idx += consumed;
                continue;
            }
        }
        if bytes[idx].is_ascii_digit() {
            if let Some(nl_rel) = raw[idx..].find('\n') {
                let len_str = raw[idx..idx + nl_rel].trim();
                let payload_start = idx + nl_rel + 1;
                if let Ok(frame_len) = len_str.parse::<usize>()
                    && frame_len > 0
                    && frame_len <= MAX_YOUTUBE_JSON_BYTES
                {
                    // YouTube BrowserChannel byte/char framing: try byte length slice, falling back to full remaining JSON parse.
                    let slice = raw
                        .get(payload_start..payload_start.saturating_add(frame_len))
                        .unwrap_or(&raw[payload_start..]);
                    if let Ok(val) = serde_json::from_str::<Value>(slice.trim()) {
                        next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                        idx = payload_start.saturating_add(frame_len).min(raw.len());
                        continue;
                    }
                    let mut de = serde_json::Deserializer::from_str(&raw[payload_start..])
                        .into_iter::<Value>();
                    if let Some(Ok(val)) = de.next() {
                        next_aid = collect_lounge_array(&val, next_aid, &mut cmds);
                        idx = payload_start + de.byte_offset().max(1);
                        continue;
                    }
                }
                idx = payload_start;
                continue;
            }
        }
        if let Some(nl_rel) = raw[idx..].find('\n') {
            idx += nl_rel + 1;
        } else {
            break;
        }
    }

    (next_aid, cmds)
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
            let vid = obj
                .get("videoId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| is_valid_youtube_video_id(v))?
                .to_string();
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
                video_id: vid,
                current_time_secs,
                list_id,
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
    async fn innertube_video_filter_and_one_continuation_fill_twelve_unique_cards() {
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
                    assert_eq!(body["params"], "EgIQAQ%3D%3D");
                    context = body["context"].clone();
                } else {
                    assert_eq!(body, serde_json::json!({"context": context, "continuation": "page2"}));
                }
                // The second page repeats one ID and offers another continuation.
                let range = if page == 0 { 0..7 } else { 6..16 };
                let mut items: Vec<_> = range.map(|i| serde_json::json!({
                    "videoRenderer": {
                        "videoId": format!("vid{i:08}"),
                        "title": {"simpleText": "Birds"},
                        "lengthText": {"simpleText": "1:23"}
                    }
                })).collect();
                items.push(serde_json::json!({"continuationItemRenderer": {
                    "continuationEndpoint": {"continuationCommand": {"token": "page2"}}
                }}));
                let payload = serde_json::json!({"contents": items}).to_string();
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let provider = HttpYouTubeInnertubeProvider::new(base, None).unwrap();
        let hits = provider.search("birds", 12).await.unwrap();
        assert_eq!(hits.len(), 12);
        server.await.unwrap();
        assert_eq!(hits.last().unwrap().video_id, "vid00000011");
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

    #[tokio::test]
    async fn resolve_media_streams_prefers_android_falls_back_to_ios_and_prefers_720p_h264() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let is_android_direct = req.contains("\"aNdRoId1234\"");
                    let is_split_only = req.contains("\"sPlItOnly12\"");
                    let body_json = if is_android_direct && req.contains("\"ANDROID\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Android Mix", "lengthSeconds": "90" },
                            "streamingData": {
                                "formats": [{
                                    "itag": 18,
                                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                    "height": 360,
                                    "bitrate": 400_000,
                                    "url": "https://rr1.googlevideo.com/android-muxed-18"
                                }]
                            }
                        })
                    } else if is_split_only && req.contains("\"ANDROID\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": { "title": "Split Audio", "lengthSeconds": "120" },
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
                    } else if req.contains("\"ANDROID\"") || req.contains("\"ANDROID_VR\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "Sign in required" }
                        })
                    } else if !is_android_direct && req.contains("\"IOS\"") {
                        serde_json::json!({
                            "playabilityStatus": { "status": "OK" },
                            "videoDetails": {
                                "title": "Duck Symphony",
                                "lengthSeconds": "245"
                            },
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

        let yt = YouTubeService::with_fixture()
            .with_innertube_base_url(&base_url)
            .unwrap();
        let resolved_android = yt.resolve_media_streams("aNdRoId1234").await.unwrap();
        assert_eq!(
            resolved_android.muxed_url.as_deref(),
            Some("https://rr1.googlevideo.com/android-muxed-18")
        );
        assert_eq!(resolved_android.user_agent.as_deref(), Some(YOUTUBE_ANDROID_UA));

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
        assert_eq!(resolved.user_agent.as_deref(), Some(YOUTUBE_IOS_UA));

        // YouTubeAudioStreamResolver prefers un-throttled muxed_url when available, else audio_url.
        let audio_muxed = crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(audio_muxed.audio_url, "https://rr1.googlevideo.com/muxed-360");
        assert_eq!(audio_muxed.duration_secs, Some(245));

        let audio_split = crate::music::YouTubeAudioStreamResolver::resolve_audio_stream(&yt, "sPlItOnly12")
            .await
            .unwrap();
        assert_eq!(audio_split.audio_url, "https://rr1.googlevideo.com/split-aac");
        assert_eq!(audio_split.duration_secs, Some(120));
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
                    list_id: Some("PL123".into()),
                },
                YouTubeLoungeCommand::SeekTo { position_secs: 42 },
                YouTubeLoungeCommand::Pause,
                YouTubeLoungeCommand::Play,
                YouTubeLoungeCommand::StopVideo,
            ]
        );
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
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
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
                        assert!(req.to_ascii_lowercase().contains("range: bytes=0-"));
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
        assert!(
            probe_stream_url(&yt.http, &format!("{base_url}/cdn-206"), None, loopback_policy)
                .await
                .is_ok()
        );
        assert!(
            probe_stream_url(&yt.http, &format!("{base_url}/cdn-200"), None, loopback_policy)
                .await
                .is_ok()
        );
        assert!(
            probe_stream_url(&yt.http, &format!("{base_url}/cdn-403"), None, loopback_policy)
                .await
                .is_err()
        );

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
                duration_secs: 1800,
                thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
            },
            YouTubeVideo {
                category: String::new(),
                video_id: "qkPasta0003".into(),
                title: "Pasta".into(),
                channel: "Kitchen".into(),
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
            yt.commit_video_playback_internal(video, 0, true);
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
                duration_secs: 185,
                thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
            },
            0,
            true,
        );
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

    #[tokio::test]
    async fn resolve_media_streams_rejects_403_split_falls_back_or_upgrades_cleanly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let reply = if first.starts_with("POST /youtubei/v1/player") {
                        let is_upgrade = req.contains("\"uPgRaDe720a\"");
                        let body = if req.contains("\"ANDROID\"") {
                            serde_json::json!({
                                "playabilityStatus": { "status": "OK" },
                                "videoDetails": { "title": "Android Mixed", "lengthSeconds": "100" },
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
                        } else if is_upgrade && req.contains("\"IOS\"") {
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
                        assert!(req.to_ascii_lowercase().contains("range: bytes=0-"));
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        assert!(req.to_ascii_lowercase().contains("range: bytes=0-"));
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

        // 1. 403 split + working m18 on ANDROID upgrades to working 720p split on IOS.
        let upgraded = yt.resolve_media_streams("uPgRaDe720a").await.unwrap();
        assert_eq!(upgraded.video_url.as_deref(), Some(format!("{base_url}/cdn-ok-v720").as_str()));
        assert_eq!(upgraded.audio_url.as_deref(), Some(format!("{base_url}/cdn-ok-a140").as_str()));

        // 2. When no working split profile exists, fallback muxed strips 403 split URLs.
        let muxed_only = yt.resolve_media_streams("mUxFallback").await.unwrap();
        assert!(muxed_only.video_url.is_none());
        assert!(muxed_only.audio_url.is_none());
        assert_eq!(muxed_only.muxed_url.as_deref(), Some(format!("{base_url}/cdn-ok-m18").as_str()));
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
}
