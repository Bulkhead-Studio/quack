// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube backend: catalog search, Google OAuth Device Flow / TV-code linking, and
//! single-mixer playback state machine (`youtube.search`, `youtube.play`, `youtube.control`).
//!
//! Design invariants:
//! - Pluggable `YouTubeCatalogProvider` (`FixtureYouTubeProvider` for offline/deterministic tests
//!   + `HttpInvidiousProvider` querying standard `/api/v1/search` with bounded timeouts & 16:9 thumbs).
//! - Google OAuth limited-input Device Flow (`https://oauth2.googleapis.com/device/code`) that
//!   **explicitly omits Google Calendar scopes** per `docs/project-quack.md`.
//! - Single-mixer speaker ownership: starting YouTube playback stops any active Sound playback,
//!   and `media.stop` stops both Sounds and YouTube.

use std::fmt;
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
pub const DEFAULT_YOUTUBE_HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Off-the-shelf Linux TV viewer backend reused by Quack (no custom video player).
/// - `WpeTv`: reuses Alfred's existing WPE WebKit viewer (`crates/home-companion/src/ui/webview/`)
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
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<YouTubeVideo>, String>;
    async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String>;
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
                    video_id: "qkDuckSong01".into(),
                    title: "Five Little Ducks — Kids Sing-Along".into(),
                    channel: "Little Pond Music".into(),
                    duration_secs: 185,
                    thumb_url: "https://i.ytimg.com/vi/qkDuckSong01/hqdefault.jpg".into(),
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
        let items: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| format!("invidious search JSON decode: {e}"))?;
        let mut out = Vec::with_capacity(items.len().min(limit));
        for item in items {
            if let Some(video) = parse_invidious_video(&item) {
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
        if clean.is_empty()
            || !clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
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
        let item: Value = resp
            .json()
            .await
            .map_err(|e| format!("invidious video JSON decode: {e}"))?;
        Ok(parse_invidious_video(&item))
    }
}

fn parse_invidious_video(item: &Value) -> Option<YouTubeVideo> {
    let video_id = item.get("videoId")?.as_str()?.trim().to_string();
    if video_id.is_empty() {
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
        let Some(url) = t.get("url").and_then(Value::as_str) else {
            continue;
        };
        let w = t.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = t.get("height").and_then(Value::as_u64).unwrap_or(0);
        let is_16_9 = w > 0 && h > 0 && ((w as f64 / h as f64) - (16.0 / 9.0)).abs() < 0.12;
        let score = if is_16_9 { 10_000 + w } else { w };
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, url.to_string()));
        }
    }
    best.map(|(_, u)| u)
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
    /// Explicitly omits Calendar scopes per `docs/project-quack.md`.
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
    playback: Mutex<YouTubePlaybackState>,
    last_results: Mutex<Vec<YouTubeVideo>>,
    link_state: Mutex<YouTubeLinkState>,
    pending_device_code: Mutex<Option<String>>,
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
            .build()
            .map_err(|e| format!("init youtube http client: {e}"))?;
        let mut initial_pb = YouTubePlaybackState::default();
        initial_pb.viewer_backend = viewer_backend;
        Ok(Self {
            provider,
            viewer_backend,
            playback: Mutex::new(initial_pb),
            last_results: Mutex::new(Vec::new()),
            link_state: Mutex::new(YouTubeLinkState::Unlinked),
            pending_device_code: Mutex::new(None),
            device_flow_cfg,
            http,
        })
    }

    pub fn with_fixture() -> Self {
        Self::new(Arc::new(FixtureYouTubeProvider::default()), None)
            .expect("fixture YouTubeService init")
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
        pb.clone()
    }

    pub fn playback_state(&self) -> YouTubePlaybackState {
        self.playback.lock().unwrap().clone()
    }

    pub fn link_state(&self) -> YouTubeLinkState {
        self.link_state.lock().unwrap().clone()
    }

    pub fn unlink(&self) -> YouTubeLinkState {
        *self.pending_device_code.lock().unwrap() = None;
        let mut s = self.link_state.lock().unwrap();
        *s = YouTubeLinkState::Unlinked;
        s.clone()
    }

    /// Initiate Google OAuth Device Flow / TV-code sign-in (`POST device_code_url`).
    pub async fn start_device_link(&self) -> Result<YouTubeLinkState, String> {
        let Some(cfg) = self.device_flow_cfg.as_ref() else {
            return Err("YouTube device-flow OAuth client is not configured".into());
        };
        cfg.validate()?;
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
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("device_code JSON decode: {e}"))?;
        let device_code = v
            .get("device_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "device_code response missing device_code".to_string())?
            .to_string();
        let user_code = sanitize_text(
            v.get("user_code")
                .and_then(Value::as_str)
                .ok_or_else(|| "device_code response missing user_code".to_string())?,
            32,
        );
        let verification_url = sanitize_text(
            v.get("verification_url")
                .or_else(|| v.get("verification_uri"))
                .and_then(Value::as_str)
                .ok_or_else(|| "device_code response missing verification_url".to_string())?,
            256,
        );
        let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(1800);
        let expires_at_unix = now_unix().saturating_add(expires_in);

        *self.pending_device_code.lock().unwrap() = Some(device_code);
        let next = YouTubeLinkState::PendingCode {
            user_code,
            verification_url,
            expires_at_unix,
        };
        *self.link_state.lock().unwrap() = next.clone();
        Ok(next)
    }

    /// Poll Google OAuth Device Flow token endpoint once (`POST token_url`).
    pub async fn poll_device_link(&self) -> Result<YouTubeLinkState, String> {
        let Some(cfg) = self.device_flow_cfg.as_ref() else {
            return Err("YouTube device-flow OAuth client is not configured".into());
        };
        let Some(device_code) = self.pending_device_code.lock().unwrap().clone() else {
            return Ok(self.link_state());
        };

        let mut pairs = vec![
            ("client_id", cfg.client_id.as_str()),
            ("device_code", device_code.as_str()),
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
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("device token JSON decode: {e}"))?;

        if let Some(err_code) = v.get("error").and_then(Value::as_str) {
            match err_code {
                "authorization_pending" | "slow_down" => {
                    return Ok(self.link_state());
                }
                "expired_token" | "access_denied" => {
                    self.unlink();
                    return Err(format!("YouTube device link failed: {err_code}"));
                }
                other => {
                    return Err(format!("YouTube device token error: {other}"));
                }
            }
        }
        if !status.is_success() {
            return Err(format!("device token poll HTTP {status}"));
        }

        // Verify an access_token was issued without ever logging or storing raw secret in state.
        let has_token = v
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_token {
            return Err("device token response missing access_token".into());
        }

        let account_label = sanitize_text(
            v.get("account_label")
                .or_else(|| v.get("email"))
                .and_then(Value::as_str)
                .unwrap_or("YouTube Account"),
            64,
        );
        *self.pending_device_code.lock().unwrap() = None;
        let linked = YouTubeLinkState::Linked { account_label };
        *self.link_state.lock().unwrap() = linked.clone();
        Ok(linked)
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
        let video = if let Some(vid) = video_id.map(str::trim).filter(|s| !s.is_empty()) {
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

        let viewer_url = match self.viewer_backend {
            YouTubeViewerBackend::WpeTv | YouTubeViewerBackend::CatTube => {
                format!("{YOUTUBE_TV_URL}#/watch?v={}", video.video_id)
            }
            YouTubeViewerBackend::MpvYtDlp => {
                format!("https://www.youtube.com/watch?v={}", video.video_id)
            }
        };
        let mut pb = self.playback.lock().unwrap();
        *pb = YouTubePlaybackState {
            status: YouTubeStatus::Playing,
            viewer_backend: self.viewer_backend,
            viewer_url: Some(viewer_url),
            video_id: Some(video.video_id),
            title: Some(video.title),
            channel: Some(video.channel),
            duration_secs: video.duration_secs,
            position_secs: 0,
            thumb_url: Some(video.thumb_url),
        };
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
                *pb = YouTubePlaybackState::default();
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
        let was_active = matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        if was_active {
            *pb = YouTubePlaybackState::default();
        }
        was_active
    }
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
}
