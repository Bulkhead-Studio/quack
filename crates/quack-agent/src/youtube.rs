// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube backend: catalog search, Google OAuth Device Flow / TV-code linking, and
//! single-mixer playback state machine (`youtube.search`, `youtube.play`, `youtube.control`).
//!
//! Design invariants:
//! - Pluggable `YouTubeCatalogProvider` (`FixtureYouTubeProvider` for offline/deterministic tests
//!   + `HttpInvidiousProvider` querying standard `/api/v1/search` with bounded timeouts & 16:9 thumbs).
//! - Google OAuth limited-input Device Flow (`https://oauth2.googleapis.com/device/code`) that
//!   **explicitly omits Google Calendar scopes** per `ETHOS.md` / `SECURITY.md`.
//! - Single-mixer speaker ownership: starting YouTube playback stops any active Sound playback,
//!   and `media.stop` stops both Sounds and YouTube.

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_GOOGLE_DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
pub const DEFAULT_GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const YOUTUBE_DEVICE_SCOPES: &str = "https://www.googleapis.com/auth/youtube.readonly";
pub const YOUTUBE_TV_URL: &str = "https://www.youtube.com/tv";
pub const DEFAULT_YOUTUBE_INNERTUBE_BASE_URL: &str = "https://www.youtube.com";
pub const DEFAULT_YOUTUBE_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_YOUTUBE_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_INNERTUBE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_INNERTUBE_JSON_DEPTH: usize = 48;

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

pub(crate) async fn read_bounded_json(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Value, String> {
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
    serde_json::from_slice(&buf).map_err(|e| format!("{label} JSON decode: {e}"))
}

/// Off-the-shelf Linux TV viewer backend reused by Quack (no custom video player).
/// - `WpeTv`: reuses Alfred's existing WPE WebKit viewer (`crates/quack/src/ui/webview/`)
///   pointed at `https://www.youtube.com/tv` (native TV-code pairing, search, browse, seek, cast).
/// - `CatTube`: wraps external CatTube TV client.
/// - `MpvYtDlp`: launches `mpv` with `yt-dlp` stream resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum YouTubeViewerBackend {
    #[default]
    WpeTv,
    CatTube,
    MpvYtDlp,
}

impl YouTubeViewerBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WpeTv => "wpe_tv",
            Self::CatTube => "cattube",
            Self::MpvYtDlp => "mpv_ytdlp",
        }
    }
}

/// One searchable/playable YouTube video with 16:9 thumbnail metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeVideo {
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

impl Default for FixtureYouTubeProvider {
    fn default() -> Self {
        Self {
            videos: vec![
                YouTubeVideo {
                    video_id: "dQw4w9WgXcQ".into(),
                    title: "Cozy Kitchen Jazz & Rain Ambience".into(),
                    channel: "Quack Lounge".into(),
                    duration_secs: 3600,
                    thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
                },
                YouTubeVideo {
                    video_id: "qkDuckSng01".into(),
                    title: "Five Little Ducks — Kids Sing-Along".into(),
                    channel: "Little Pond Music".into(),
                    duration_secs: 185,
                    thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
                },
                YouTubeVideo {
                    video_id: "qkLullaby02".into(),
                    title: "Gentle Piano Lullaby for Bedtime".into(),
                    channel: "Quiet Night Studio".into(),
                    duration_secs: 1800,
                    thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
                },
                YouTubeVideo {
                    video_id: "qkPasta0003".into(),
                    title: "10-Minute Weeknight Tomato Pasta".into(),
                    channel: "Everyday Kitchen".into(),
                    duration_secs: 612,
                    thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
                },
                YouTubeVideo {
                    video_id: "qkHeKids004".into(),
                    title: "שירי ילדים שמחים — ברווזונים".into(),
                    channel: "מוזיקה למשפחה".into(),
                    duration_secs: 240,
                    thumb_url: "https://i.ytimg.com/vi/qkHeKids004/hqdefault.jpg".into(),
                },
                YouTubeVideo {
                    video_id: "qkRuLull005".into(),
                    title: "Спокойная колыбельная для малышей".into(),
                    channel: "Тихий вечер".into(),
                    duration_secs: 900,
                    thumb_url: "https://i.ytimg.com/vi/qkRuLull005/hqdefault.jpg".into(),
                },
            ],
        }
    }
}

#[async_trait]
impl YouTubeCatalogProvider for FixtureYouTubeProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        let q = query.trim().to_lowercase();
        let limit = limit.clamp(1, 20);
        if q.is_empty() {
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
    let url = format!("{clean_base}/youtubei/v1/search?prettyPrint=false");
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250501.00.00",
                "hl": "en",
                "gl": "US"
            }
        },
        "query": q
    });
    let resp = client
        .post(&url)
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("youtube innertube search error: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("youtube innertube search HTTP {}", resp.status()));
    }
    let val = read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES, "youtube innertube search").await?;
    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    collect_innertube_videos_depth(&val, limit, 0, &mut seen, &mut out);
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

fn pick_innertube_thumbnail(obj: &Value) -> Option<String> {
    let thumbs = obj.pointer("/thumbnail/thumbnails")?.as_array()?;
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
    let duration_secs = match obj.get("lengthText") {
        Some(lt) => {
            let raw_dur = extract_innertube_text(Some(lt));
            if raw_dur.trim().eq_ignore_ascii_case("LIVE") {
                return None;
            }
            parse_duration_hms_or_ms(&raw_dur)?
        }
        None => return None,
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
    let thumb_url = pick_innertube_thumbnail(obj)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    Some(YouTubeVideo {
        video_id,
        title,
        channel,
        duration_secs,
        thumb_url,
    })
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
            if let Some(renderer) = map.get("videoRenderer")
                && let Some(video) = parse_innertube_video_renderer(renderer)
                && seen.insert(video.video_id.clone())
            {
                out.push(video);
                if out.len() >= limit {
                    return;
                }
            }
            for (k, child) in map {
                if k == "videoRenderer" {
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
    /// Explicitly omits Calendar scopes per `ETHOS.md` / `SECURITY.md`.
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
}

impl Default for YouTubePlaybackState {
    fn default() -> Self {
        Self {
            status: YouTubeStatus::Idle,
            viewer_backend: YouTubeViewerBackend::WpeTv,
            viewer_url: None,
            video_id: None,
            title: None,
            channel: None,
            duration_secs: 0,
            position_secs: 0,
            thumb_url: None,
        }
    }
}

/// Unified YouTube service: WPE YouTube TV / CatTube / mpv_ytdlp wrapper, search, TV-code OAuth,
/// and single-mixer playback state.
pub struct YouTubeService {
    provider: Arc<dyn YouTubeCatalogProvider>,
    viewer_backend: YouTubeViewerBackend,
    viewer_ready: AtomicBool,
    playback: Mutex<YouTubePlaybackState>,
    launch_revision: AtomicU64,
    stop_revision: AtomicU64,
    last_results: Mutex<Vec<YouTubeVideo>>,
    device_link: Mutex<DeviceLink>,
    device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    http: reqwest::Client,
}

impl YouTubeService {
    pub fn new(
        provider: Arc<dyn YouTubeCatalogProvider>,
        device_flow_cfg: Option<YouTubeDeviceFlowConfig>,
    ) -> Result<Self, String> {
        Self::with_backend(provider, YouTubeViewerBackend::WpeTv, device_flow_cfg)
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
            last_results: Mutex::new(Vec::new()),
            device_link: Mutex::new(DeviceLink {
                state: YouTubeLinkState::Unlinked,
                device_code: None,
                generation: 0,
            }),
            device_flow_cfg,
            http,
        })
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

    /// Open YouTube TV (WPE WebKit `https://www.youtube.com/tv` or configured backend) for browsing.
    pub fn open(&self, query: Option<&str>) -> YouTubePlaybackState {
        let viewer_url = match query.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => format!("{YOUTUBE_TV_URL}#/search?q={}", pct_encode(q)),
            None => YOUTUBE_TV_URL.to_string(),
        };
        let mut pb = self.playback.lock().unwrap();
        pb.viewer_backend = self.viewer_backend;
        pb.viewer_url = Some(viewer_url);
        if pb.status == YouTubeStatus::Idle {
            pb.status = YouTubeStatus::Browsing;
        }
        self.launch_revision.fetch_add(1, Ordering::Relaxed);
        pb.clone()
    }

    pub fn launch_revision(&self) -> u64 {
        self.launch_revision.load(Ordering::Relaxed)
    }

    pub fn stop_revision(&self) -> u64 {
        self.stop_revision.load(Ordering::Relaxed)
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

    /// Update whether the local WPE YouTube TV viewer helper (`quack-web`) is connected.
    pub fn set_viewer_ready(&self, ready: bool) {
        self.viewer_ready.store(ready, Ordering::Release);
    }

    /// True when the local WPE YouTube TV viewer helper is ready (defaults `true` offline/headless).
    pub fn viewer_ready(&self) -> bool {
        self.viewer_ready.load(Ordering::Acquire)
    }

    /// Search videos and cache results for subsequent playback by `video_id`.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String> {
        let results = self.provider.search(query, limit.clamp(1, 20)).await?;
        *self.last_results.lock().unwrap() = results.clone();
        let mut pb = self.playback.lock().unwrap();
        if pb.status == YouTubeStatus::Idle {
            pb.status = YouTubeStatus::Browsing;
        }
        Ok(results)
    }

    /// Play a video by `video_id` or by searching `query` and picking the top result.
    pub async fn play(
        &self,
        video_id: Option<&str>,
        query: Option<&str>,
    ) -> Result<YouTubePlaybackState, String> {
        if self.viewer_backend == YouTubeViewerBackend::WpeTv && !self.viewer_ready() {
            return Err(
                "YouTube viewer helper (quack-web) is offline; cannot start playback right now."
                    .into(),
            );
        }
        let video = if let Some(vid) = video_id.map(str::trim).filter(|s| !s.is_empty()) {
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
                v
            } else if let Some(v) = self.provider.get_video(vid).await? {
                v
            } else {
                return Err(format!("YouTube video '{vid}' not found"));
            }
        } else if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let results = self.search(q, 5).await?;
            results
                .into_iter()
                .next()
                .ok_or_else(|| format!("no YouTube results for '{q}'"))?
        } else {
            return Err("youtube.play requires video_id or query".into());
        };

        let video_id = video.video_id.trim().to_string();
        if !is_valid_youtube_video_id(&video_id) {
            return Err(format!("invalid YouTube video_id '{video_id}'"));
        }
        let thumb_url = sanitize_youtube_thumb_url(&video.thumb_url)
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));

        let viewer_url = match self.viewer_backend {
            YouTubeViewerBackend::WpeTv | YouTubeViewerBackend::CatTube => {
                format!("{YOUTUBE_TV_URL}?v={video_id}")
            }
            YouTubeViewerBackend::MpvYtDlp => {
                format!("https://www.youtube.com/watch?v={video_id}")
            }
        };
        let mut pb = self.playback.lock().unwrap();
        *pb = YouTubePlaybackState {
            status: YouTubeStatus::Playing,
            viewer_backend: self.viewer_backend,
            viewer_url: Some(viewer_url),
            video_id: Some(video_id),
            title: Some(video.title),
            channel: Some(video.channel),
            duration_secs: video.duration_secs,
            position_secs: 0,
            thumb_url: Some(thumb_url),
        };
        self.launch_revision.fetch_add(1, Ordering::Relaxed);
        Ok(pb.clone())
    }

    /// Control active YouTube playback (`pause`, `resume`, `seek`, `stop`).
    pub fn control(
        &self,
        action: &str,
        position_secs: Option<i64>,
    ) -> Result<YouTubePlaybackState, String> {
        let mut pb = self.playback.lock().unwrap();
        match action.trim().to_ascii_lowercase().as_str() {
            "pause" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to pause".into());
                }
                pb.status = YouTubeStatus::Paused;
            }
            "resume" | "play" => {
                if pb.video_id.is_none() {
                    return Err("no active YouTube video to resume".into());
                }
                pb.status = YouTubeStatus::Playing;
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
            }
            "stop" => {
                *pb = YouTubePlaybackState {
                    viewer_backend: self.viewer_backend,
                    ..YouTubePlaybackState::default()
                };
                self.stop_revision.fetch_add(1, Ordering::Relaxed);
            }
            other => {
                return Err(format!(
                    "unsupported youtube.control action '{other}' (expected pause, resume, seek, stop)"
                ));
            }
        }
        Ok(pb.clone())
    }

    /// Stop any active YouTube playback (used by single-mixer speaker handoff & `media.stop`).
    /// Returns `true` if a video was playing or paused.
    pub fn stop(&self) -> bool {
        let mut pb = self.playback.lock().unwrap();
        self.stop_revision.fetch_add(1, Ordering::Relaxed);
        let was_active = matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        if pb.status != YouTubeStatus::Idle {
            *pb = YouTubePlaybackState {
                viewer_backend: self.viewer_backend,
                ..YouTubePlaybackState::default()
            };
        }
        was_active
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
    async fn wpe_tv_play_fails_truthfully_when_viewer_helper_offline() {
        let yt = YouTubeService::with_fixture();
        assert!(yt.viewer_ready());
        yt.set_viewer_ready(false);
        let err = yt
            .play(None, Some("lullaby"))
            .await
            .expect_err("offline WpeTv viewer helper must reject youtube.play");
        assert!(
            err.contains("quack-web") && err.contains("offline"),
            "unexpected error message: {err}"
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(yt.launch_revision(), 0);

        yt.set_viewer_ready(true);
        let ok = yt.play(None, Some("lullaby")).await.unwrap();
        assert_eq!(ok.status, YouTubeStatus::Playing);
        assert_eq!(yt.launch_revision(), 1);
    }
}
