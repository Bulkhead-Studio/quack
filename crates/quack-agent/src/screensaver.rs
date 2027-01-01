// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Declarative multi-source Photos & Screensaver backend (`ARCHITECTURE.md`, `DECISIONS.md`).
//!
//! Supports:
//! - Direct zero-login **Google Photos Shared Albums** (`photos.app.goo.gl` / `photos.google.com/share/`
//!   HTML `AF_initDataCallback` parser), with strict HTTPS/host SSRF guards and bounded CDN fetches.
//! - Direct zero-login Apple **iCloud Shared Albums** (`webstream` + `HTTP 330` shard discovery +
//!   batched `webasseturls`), with strict token parsing, host-allowlist SSRF guards, decompression
//!   bomb protection, EXIF/GPS/IPTC stripping, focal-point saliency, and strict revocation sync.
//! - **Local Folder** photo albums (`.jpg`, `.jpeg`, `.png`, `.webp`).
//! - Open **HTTP Plugin** (`GET {endpoint}/v1/photos`) with optional `${ENV_VAR}` bearer auth.
//! - Ephemeral LAN QR setup server with one-time 128-bit nonce, 8 KiB body cap, and `0600`
//!   dynamic album persistence.
//! - Anti-pattern [`PhotoScheduler`] with "On This Day" priority round weaving, cycle-boundary
//!   non-repeat, multi-album alternation, orientation-aware Smart Diptych pairing, and non-repeating
//!   Ken Burns motion presets.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageReader, Rgb, RgbImage};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use crate::security::{constant_time_eq_str, is_loopback_host, sha256_hex};
use thiserror::Error;
use uuid::Uuid;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_IDLE_SECONDS: u32 = 60;
pub const DEFAULT_SLIDE_SECONDS: u32 = 18;
pub const DEFAULT_CACHE_BUDGET_MIB: u32 = 64;
pub const MIN_CACHE_BUDGET_MIB: u32 = 8;
pub const MAX_CACHE_BUDGET_MIB: u32 = 512;
pub const DEFAULT_POLL_MINUTES: u32 = 30;
pub const DEFAULT_MAX_LONG_EDGE: u32 = 1600;
pub const MAX_IMAGE_DIMENSION: u32 = 12_000;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ASSET_BYTES: usize = 10 * 1024 * 1024;
pub const ASSET_BATCH_CHUNK: usize = 32;
pub const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const ASSET_TIMEOUT: Duration = Duration::from_secs(20);
const QR_LINK_TTL_SECONDS: u64 = 300;
const QR_IMPORT_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_GOOGLE_REDIRECT_HOPS: usize = 5;
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(crate) const QR_LINK_PATH: &str = "/screensaver/link";
pub(crate) const QR_LINK_MAX_BODY_BYTES: usize = 8 * 1024;
pub const DEFAULT_SHAREDSTREAMS_HOST: &str = "p01-sharedstreams.icloud.com";
const SHOWN_FLUSH_BATCH: usize = 30;
const ESTIMATED_CACHED_PHOTO_BYTES: u64 = 140 * 1024;
const MAX_NEW_ARRIVAL_PREFETCH: usize = 8;

#[derive(Debug, Error)]
pub enum ScreensaverError {
    #[error("invalid environment variable placeholder")]
    InvalidPlaceholder,
    #[error("required environment secret is missing or empty")]
    MissingSecret,
    #[error("invalid iCloud shared album token or link")]
    InvalidToken,
    #[error("rejected untrusted host")]
    UntrustedHost,
    #[error("invalid screensaver source or URL: {0}")]
    InvalidSource(String),
    #[error("album not found: {0}")]
    AlbumNotFound(String),
    #[error("image rejected: {0}")]
    ImageRejected(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("storage error: {0}")]
    Storage(String),
}

impl ScreensaverError {
    fn kind_label(&self) -> &'static str {
        match self {
            Self::InvalidPlaceholder => "invalid_placeholder",
            Self::MissingSecret => "missing_secret",
            Self::InvalidToken => "invalid_token",
            Self::UntrustedHost => "untrusted_host",
            Self::InvalidSource(_) => "invalid_source",
            Self::AlbumNotFound(_) => "album_not_found",
            Self::ImageRejected(_) => "image_rejected",
            Self::Network(_) => "network",
            Self::Storage(_) => "storage",
        }
    }
}

const fn default_true() -> bool {
    true
}

const fn default_idle_seconds() -> u32 {
    DEFAULT_IDLE_SECONDS
}

const fn default_slide_seconds() -> u32 {
    DEFAULT_SLIDE_SECONDS
}

fn default_style() -> String {
    "memories".to_string()
}

fn default_album_mix() -> String {
    "alternate".to_string()
}

const fn default_cache_budget_mib() -> u32 {
    DEFAULT_CACHE_BUDGET_MIB
}

const fn default_priority_icloud() -> u32 {
    10
}

const fn default_priority_google_photos() -> u32 {
    15
}

const fn default_priority_local() -> u32 {
    20
}

const fn default_priority_plugin() -> u32 {
    30
}

const fn default_poll_minutes() -> u32 {
    DEFAULT_POLL_MINUTES
}

/// Declarative `[quack.screensaver]` configuration.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScreensaverConfig {
    pub enabled: bool,
    #[serde(default = "default_idle_seconds")]
    pub idle_seconds: u32,
    #[serde(default = "default_slide_seconds")]
    pub slide_seconds: u32,
    #[serde(default = "default_style")]
    pub style: String,
    #[serde(default = "default_album_mix")]
    pub album_mix: String,
    #[serde(default = "default_true")]
    pub show_clock: bool,
    #[serde(default = "default_true")]
    pub show_caption: bool,
    #[serde(default = "default_cache_budget_mib")]
    pub cache_budget_mib: u32,
    #[serde(default = "default_true")]
    pub respect_sleep_focus: bool,
    #[serde(default = "default_true")]
    pub on_this_day_priority: bool,
    #[serde(default)]
    pub sources: Vec<ScreensaverSourceConfig>,
}

impl Default for ScreensaverConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_seconds: DEFAULT_IDLE_SECONDS,
            slide_seconds: DEFAULT_SLIDE_SECONDS,
            style: default_style(),
            album_mix: default_album_mix(),
            show_clock: true,
            show_caption: true,
            cache_budget_mib: DEFAULT_CACHE_BUDGET_MIB,
            respect_sleep_focus: true,
            on_this_day_priority: true,
            sources: Vec::new(),
        }
    }
}

impl ScreensaverConfig {
    pub fn effective_cache_budget_mib(&self) -> u32 {
        self.cache_budget_mib
            .clamp(MIN_CACHE_BUDGET_MIB, MAX_CACHE_BUDGET_MIB)
    }

    pub fn effective_cache_budget_bytes(&self) -> u64 {
        u64::from(self.effective_cache_budget_mib()) * 1024 * 1024
    }
}

impl fmt::Debug for ScreensaverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScreensaverConfig")
            .field("enabled", &self.enabled)
            .field("idle_seconds", &self.idle_seconds)
            .field("slide_seconds", &self.slide_seconds)
            .field("style", &self.style)
            .field("album_mix", &self.album_mix)
            .field("show_clock", &self.show_clock)
            .field("show_caption", &self.show_caption)
            .field("cache_budget_mib", &self.effective_cache_budget_mib())
            .field("respect_sleep_focus", &self.respect_sleep_focus)
            .field("on_this_day_priority", &self.on_this_day_priority)
            .field("sources", &self.sources)
            .finish()
    }
}

/// Declarative `[[quack.screensaver.sources]]` entry.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScreensaverSourceConfig {
    IcloudSharedAlbum {
        id: String,
        label: String,
        token: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority_icloud")]
        priority: u32,
        #[serde(default = "default_poll_minutes")]
        poll_minutes: u32,
    },
    GooglePhotosSharedAlbum {
        id: String,
        label: String,
        share_url: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority_google_photos")]
        priority: u32,
        #[serde(default = "default_poll_minutes")]
        poll_minutes: u32,
    },
    LocalFolder {
        id: String,
        label: String,
        path: PathBuf,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority_local")]
        priority: u32,
    },
    HttpPlugin {
        id: String,
        label: String,
        endpoint: String,
        #[serde(default)]
        bearer_token: Option<String>,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority_plugin")]
        priority: u32,
        #[serde(default = "default_poll_minutes")]
        poll_minutes: u32,
    },
}

impl ScreensaverSourceConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::IcloudSharedAlbum { id, .. }
            | Self::GooglePhotosSharedAlbum { id, .. }
            | Self::LocalFolder { id, .. }
            | Self::HttpPlugin { id, .. } => id,
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::IcloudSharedAlbum { token: a, .. }, Self::IcloudSharedAlbum { token: b, .. })
            | (Self::GooglePhotosSharedAlbum { share_url: a, .. }, Self::GooglePhotosSharedAlbum { share_url: b, .. })
            | (Self::HttpPlugin { endpoint: a, .. }, Self::HttpPlugin { endpoint: b, .. }) => a == b,
            (Self::LocalFolder { path: a, .. }, Self::LocalFolder { path: b, .. }) => a == b,
            _ => false,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::IcloudSharedAlbum { label, .. }
            | Self::GooglePhotosSharedAlbum { label, .. }
            | Self::LocalFolder { label, .. }
            | Self::HttpPlugin { label, .. } => label,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::IcloudSharedAlbum { .. } => "icloud_shared_album",
            Self::GooglePhotosSharedAlbum { .. } => "google_photos_shared_album",
            Self::LocalFolder { .. } => "local_folder",
            Self::HttpPlugin { .. } => "http_plugin",
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::IcloudSharedAlbum { enabled, .. }
            | Self::GooglePhotosSharedAlbum { enabled, .. }
            | Self::LocalFolder { enabled, .. }
            | Self::HttpPlugin { enabled, .. } => *enabled,
        }
    }

    pub fn priority(&self) -> u32 {
        match self {
            Self::IcloudSharedAlbum { priority, .. }
            | Self::GooglePhotosSharedAlbum { priority, .. }
            | Self::LocalFolder { priority, .. }
            | Self::HttpPlugin { priority, .. } => *priority,
        }
    }
}

impl fmt::Debug for ScreensaverSourceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IcloudSharedAlbum {
                id,
                label,
                token: _,
                enabled,
                priority,
                poll_minutes,
            } => f
                .debug_struct("IcloudSharedAlbum")
                .field("id", id)
                .field("label", label)
                .field("token", &"<redacted>")
                .field("enabled", enabled)
                .field("priority", priority)
                .field("poll_minutes", poll_minutes)
                .finish(),
            Self::GooglePhotosSharedAlbum {
                id,
                label,
                share_url: _,
                enabled,
                priority,
                poll_minutes,
            } => f
                .debug_struct("GooglePhotosSharedAlbum")
                .field("id", id)
                .field("label", label)
                .field("share_url", &"<redacted>")
                .field("enabled", enabled)
                .field("priority", priority)
                .field("poll_minutes", poll_minutes)
                .finish(),
            Self::LocalFolder {
                id,
                label,
                path,
                enabled,
                priority,
            } => f
                .debug_struct("LocalFolder")
                .field("id", id)
                .field("label", label)
                .field("path", path)
                .field("enabled", enabled)
                .field("priority", priority)
                .finish(),
            Self::HttpPlugin {
                id,
                label,
                endpoint,
                bearer_token,
                enabled,
                priority,
                poll_minutes,
            } => f
                .debug_struct("HttpPlugin")
                .field("id", id)
                .field("label", label)
                .field("endpoint", endpoint)
                .field(
                    "bearer_token",
                    &bearer_token.as_ref().map(|_| "<redacted>"),
                )
                .field("enabled", enabled)
                .field("priority", priority)
                .field("poll_minutes", poll_minutes)
                .finish(),
        }
    }
}

/// Resolve an environment variable secret (`VAR_NAME` or `${VAR_NAME}`) without leaking its name or
/// value in errors or logs.
pub fn resolve_env_secret(var_name: &str) -> Result<String, ScreensaverError> {
    let trimmed = var_name.trim();
    let name = if trimmed.contains("${") {
        let rest = trimmed
            .strip_prefix("${")
            .ok_or(ScreensaverError::InvalidPlaceholder)?;
        let inner = rest
            .strip_suffix('}')
            .ok_or(ScreensaverError::InvalidPlaceholder)?;
        if inner.contains("${") || inner.contains('}') {
            return Err(ScreensaverError::InvalidPlaceholder);
        }
        inner
    } else {
        trimmed
    };

    let mut bytes = name.bytes();
    if !bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        || !bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(ScreensaverError::InvalidPlaceholder);
    }

    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or(ScreensaverError::MissingSecret)
}

fn resolve_secret_value(raw: &str) -> Result<String, ScreensaverError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ScreensaverError::MissingSecret);
    }
    if trimmed.contains("${") {
        resolve_env_secret(trimmed)
    } else {
        Ok(trimmed.to_string())
    }
}

const KNOWN_ICLOUD_HOSTS: &[&str] = &[
    "icloud.com",
    "www.icloud.com",
    "photos.icloud.com",
    "share.icloud.com",
];
const KNOWN_GOOGLE_PHOTOS_HOSTS: &[&str] = &["photos.app.goo.gl", "photos.google.com"];
const ICLOUD_PHOTOS_LINK_HELP: &str = "That is an iCloud Photos link, not a Shared Album. In Apple Photos, create a Shared Album, turn on Public Website, and paste its icloud.com/sharedalbum/ link.";
const GOOGLE_PRIVATE_ALBUM_HELP: &str = "That is a private Google Photos album link. Open the album in Google Photos, tap Share -> Create link, and paste the photos.app.goo.gl or /share/ link.";

fn is_invisible_bidi_or_format(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

fn strip_invisible_bidi(input: &str) -> String {
    input
        .chars()
        .filter(|c| !is_invisible_bidi_or_format(*c))
        .collect()
}

fn strip_matching_wrappers(mut s: &str) -> &str {
    loop {
        let next = if let Some(inner) = s.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
            inner
        } else if let Some(inner) = s.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            inner
        } else if let Some(inner) = s.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            inner
        } else if let Some(inner) = s.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            inner
        } else if let Some(inner) = s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
            inner
        } else {
            break;
        };
        s = next.trim();
    }
    s
}

fn strip_prose_token_punctuation(token: &str) -> &str {
    let mut s = token.trim_matches(|c| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\''));
    loop {
        if s.ends_with("..") {
            break;
        }
        if let Some(trimmed) = s
            .strip_suffix(',')
            .or_else(|| s.strip_suffix('!'))
            .or_else(|| s.strip_suffix('.'))
        {
            s = trimmed;
        } else {
            break;
        }
    }
    s
}

fn bare_allowlisted_host<'a>(candidate: &str, allowed_hosts: &[&'a str]) -> Option<&'a str> {
    let lower = candidate.to_ascii_lowercase();
    for &host in allowed_hosts {
        if lower
            .strip_prefix(host)
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return Some(host);
        }
    }
    None
}

fn is_url_like_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.contains("://")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("file:")
        || bare_allowlisted_host(token, KNOWN_ICLOUD_HOSTS).is_some()
        || bare_allowlisted_host(token, KNOWN_GOOGLE_PHOTOS_HOSTS).is_some()
}

/// Extract a single link or token candidate from user input, supporting share-sheet text wrapping
/// one URL while rejecting ambiguous multi-URL inputs and control characters.
fn extract_link_candidate(input: &str) -> Option<String> {
    let cleaned = strip_invisible_bidi(input);
    let trimmed = cleaned.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return None;
    }
    if !trimmed.chars().any(char::is_whitespace) {
        let unwrapped = strip_matching_wrappers(trimmed);
        return (!unwrapped.is_empty()).then(|| unwrapped.to_string());
    }
    let mut url_tokens: Vec<String> = Vec::new();
    for part in trimmed.split_whitespace() {
        let cleaned_part = strip_prose_token_punctuation(part);
        if !cleaned_part.is_empty() && is_url_like_token(cleaned_part) {
            url_tokens.push(cleaned_part.to_string());
        }
    }
    if url_tokens.len() == 1 {
        url_tokens.into_iter().next()
    } else {
        None
    }
}

fn is_bcp47_locale_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() == 2 {
        return bytes.iter().all(|b| b.is_ascii_alphabetic());
    }
    if let Some((lang, region)) = seg.split_once('-').or_else(|| seg.split_once('_')) {
        return lang.len() == 2
            && lang.bytes().all(|b| b.is_ascii_alphabetic())
            && (2..=4).contains(&region.len())
            && region.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    false
}

fn authority_has_userinfo(raw: &str) -> bool {
    raw.split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .is_some_and(|auth| auth.contains('@'))
}

/// Strictly parse an allowlisted share URL, normalizing missing scheme or `http://` -> `https://`
/// ONLY when the host is strictly in `allowed_hosts` with zero userinfo and zero explicit port.
fn parse_allowlisted_https_url(
    candidate: &str,
    allowed_hosts: &[&str],
) -> Result<(Url, String), ScreensaverError> {
    let trimmed = candidate.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(ScreensaverError::InvalidSource("invalid share URL".into()));
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else if bare_allowlisted_host(trimmed, allowed_hosts).is_some() {
        format!("https://{trimmed}")
    } else {
        return Err(ScreensaverError::InvalidSource("invalid share URL".into()));
    };
    if authority_has_explicit_port(&normalized) || authority_has_userinfo(&normalized) {
        return Err(ScreensaverError::UntrustedHost);
    }
    let mut url = Url::parse(&normalized)
        .map_err(|_| ScreensaverError::InvalidSource("invalid share URL".into()))?;
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return Err(ScreensaverError::UntrustedHost);
    }
    let host = url
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or(ScreensaverError::UntrustedHost)?;
    if !allowed_hosts.contains(&host.as_str()) {
        return Err(ScreensaverError::UntrustedHost);
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            url.set_scheme("https")
                .map_err(|_| ScreensaverError::UntrustedHost)?;
        }
        _ => return Err(ScreensaverError::UntrustedHost),
    }
    Ok((url, host))
}

fn is_valid_icloud_token(token: &str) -> bool {
    (10..=64).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Parse and strictly validate an iCloud Shared Album token or share URL.
///
/// Accepts:
/// - Bare token (`B0N59UlCqEPDuj` or `#B0N59UlCqEPDuj`)
/// - Legacy hash URL (`https://www.icloud.com/sharedalbum/#<TOKEN>`, optional locale prefix like
///   `/sharedalbum/en-us/#<TOKEN>` or `/sharedalbum/he-il/#<TOKEN>`, optional `;<photoGuid>` suffix)
/// - Post-2025 hashless URLs (`https://www.icloud.com/sharedalbum/<TOKEN>`,
///   `https://www.icloud.com/sharedalbum/en-gb/<TOKEN>`, and
///   `https://photos.icloud.com/shared/album/<TOKEN>`, optional trailing `/` or query string)
/// - Share-sheet prose containing one allowlisted iCloud URL, bare allowlisted host without scheme,
///   or `http://` upgraded to `https://` strictly for allowlisted Apple iCloud hosts.
pub fn parse_icloud_shared_album_token(input: &str) -> Result<String, ScreensaverError> {
    let candidate = extract_link_candidate(input).ok_or(ScreensaverError::InvalidToken)?;

    if !candidate.contains("://")
        && !candidate.contains('/')
        && !candidate.contains('?')
        && !candidate.contains(':')
        && !candidate.chars().any(char::is_whitespace)
    {
        let raw = candidate.strip_prefix('#').unwrap_or(&candidate);
        let tok = raw.split(';').next().unwrap_or("");
        return is_valid_icloud_token(tok)
            .then(|| tok.to_string())
            .ok_or(ScreensaverError::InvalidToken);
    }

    let (url, host) = parse_allowlisted_https_url(&candidate, KNOWN_ICLOUD_HOSTS)
        .map_err(|_| ScreensaverError::InvalidToken)?;

    if host == "share.icloud.com" {
        return Err(ScreensaverError::InvalidSource(
            ICLOUD_PHOTOS_LINK_HELP.into(),
        ));
    }

    let segments: Vec<&str> = url
        .path_segments()
        .ok_or(ScreensaverError::InvalidToken)?
        .filter(|s| !s.is_empty())
        .collect();

    fn extract_frag_token(frag: &str) -> &str {
        frag.split(['?', '&', ';'])
            .next()
            .unwrap_or("")
            .trim_matches('/')
    }

    let token = match host.as_str() {
        "www.icloud.com" | "icloud.com" => {
            let segs = if segments.len() >= 2 && is_bcp47_locale_segment(segments[0]) {
                &segments[1..]
            } else {
                &segments[..]
            };
            if segs.first().is_some_and(|s| s.eq_ignore_ascii_case("photos")) {
                return Err(ScreensaverError::InvalidSource(
                    ICLOUD_PHOTOS_LINK_HELP.into(),
                ));
            }
            if !segs
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("sharedalbum"))
            {
                return Err(ScreensaverError::InvalidToken);
            }
            let mut rest = &segs[1..];
            if rest.first().is_some_and(|s| is_bcp47_locale_segment(s)) {
                rest = &rest[1..];
            }
            if let Some(frag) = url.fragment().filter(|f| !f.trim().is_empty()) {
                if !rest.is_empty() {
                    return Err(ScreensaverError::InvalidToken);
                }
                extract_frag_token(frag)
            } else if rest.len() == 1 {
                rest[0].split(';').next().unwrap_or("")
            } else {
                return Err(ScreensaverError::InvalidToken);
            }
        }
        "photos.icloud.com" => {
            let segs = if segments.len() >= 2 && is_bcp47_locale_segment(segments[0]) {
                &segments[1..]
            } else {
                &segments[..]
            };
            if segs.len() == 3
                && segs[0].eq_ignore_ascii_case("shared")
                && segs[1].eq_ignore_ascii_case("album")
            {
                segs[2].split(';').next().unwrap_or("")
            } else if segs.len() == 2
                && segs[0].eq_ignore_ascii_case("shared")
                && segs[1].eq_ignore_ascii_case("album")
                && let Some(frag) = url.fragment().filter(|f| !f.trim().is_empty())
            {
                extract_frag_token(frag)
            } else {
                return Err(ScreensaverError::InvalidToken);
            }
        }
        _ => return Err(ScreensaverError::InvalidToken),
    };

    is_valid_icloud_token(token)
        .then(|| token.to_string())
        .ok_or(ScreensaverError::InvalidToken)
}

/// Strictly validate `X-Apple-MMe-Host` (`^p[0-9]{1,3}-sharedstreams\.icloud\.com$`).
pub fn validate_sharedstreams_host(host: &str) -> Result<String, ScreensaverError> {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Err(ScreensaverError::UntrustedHost);
    }
    let rest = lower
        .strip_prefix('p')
        .and_then(|s| s.strip_suffix("-sharedstreams.icloud.com"))
        .ok_or(ScreensaverError::UntrustedHost)?;
    if !(1..=3).contains(&rest.len()) || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ScreensaverError::UntrustedHost);
    }
    Ok(lower)
}

/// Strictly validate iCloud CDN hostnames (`*.icloud-content.com` or `*.apple-cloudkit.com`).
pub fn validate_icloud_cdn_host(host: &str) -> Result<String, ScreensaverError> {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.len() > 253
        || lower.starts_with('.')
        || lower.ends_with('.')
        || lower.contains("..")
        || lower
            .bytes()
            .any(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'))
    {
        return Err(ScreensaverError::UntrustedHost);
    }
    if lower.parse::<Ipv4Addr>().is_ok() {
        return Err(ScreensaverError::UntrustedHost);
    }
    let prefix = lower
        .strip_suffix(".icloud-content.com")
        .or_else(|| lower.strip_suffix(".apple-cloudkit.com"))
        .ok_or(ScreensaverError::UntrustedHost)?;
    if prefix.is_empty() {
        return Err(ScreensaverError::UntrustedHost);
    }
    for label in lower.split('.') {
        if label.is_empty()
            || label.len() > 63
            || !label.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
            || !label.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
        {
            return Err(ScreensaverError::UntrustedHost);
        }
    }
    Ok(lower)
}

fn authority_has_explicit_port(raw: &str) -> bool {
    raw.split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .is_some_and(|auth| {
            let host_part = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
            host_part.contains(':')
        })
}

fn is_valid_google_key_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Strictly parse and validate a Google Photos Shared Album link.
///
/// Accepts:
/// - `https://photos.app.goo.gl/<alnum_- key>` (optional trailing `/` or query string)
/// - `https://photos.google.com/share/<id>?key=<key>` (and optional `/u/<n>/share/<id>...`)
/// - Single-photo links inside a shared album (`/share/<id>/photo/<pid>?key=<key>` or
///   `/u/<n>/share/<id>/photo/<pid>?key=<key>`), normalized to `/share/<id>?key=<key>`
/// - Share-sheet text wrapping one link, bare allowlisted host, or `http://` upgraded to `https://`
///   strictly for allowlisted Google Photos hosts, with harmless fragments stripped.
///
/// Always returns a canonical `https://` URL without userinfo, explicit port, or fragment.
pub fn parse_google_photos_share_url(input: &str) -> Result<String, ScreensaverError> {
    let candidate = extract_link_candidate(input)
        .ok_or_else(|| ScreensaverError::InvalidSource("invalid Google Photos share URL".into()))?;
    let (mut url, host) = parse_allowlisted_https_url(&candidate, KNOWN_GOOGLE_PHOTOS_HOSTS)?;
    url.set_fragment(None);

    let segments: Vec<String> = url
        .path_segments()
        .ok_or_else(|| ScreensaverError::InvalidSource("invalid Google Photos path".into()))?
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty() || segments.iter().any(|s| s == ".." || s == ".") {
        return Err(ScreensaverError::InvalidSource(
            "Google Photos share URL must have a valid non-empty path".into(),
        ));
    }

    match host.as_str() {
        "photos.app.goo.gl" => {
            if segments.len() != 1 || !is_valid_google_key_segment(&segments[0]) {
                return Err(ScreensaverError::InvalidSource(
                    "photos.app.goo.gl link must have a single valid key segment".into(),
                ));
            }
            url.set_path(&format!("/{}", segments[0]));
        }
        "photos.google.com" => {
            let is_account_prefix = |s0: &str, s1: &str| {
                s0 == "u" && !s1.is_empty() && s1.bytes().all(|b| b.is_ascii_digit())
            };
            let (share_id, normalize_to_share_root) = match segments.as_slice() {
                [s0, id] if s0 == "share" => (id.as_str(), false),
                [s0, n, s2, id] if is_account_prefix(s0, n) && s2 == "share" => (id.as_str(), false),
                [s0, id, s2, pid] if s0 == "share" && s2 == "photo" => {
                    if !is_valid_google_key_segment(pid) {
                        return Err(ScreensaverError::InvalidSource(
                            "invalid Google Photos photo id".into(),
                        ));
                    }
                    (id.as_str(), true)
                }
                [s0, n, s2, id, s4, pid]
                    if is_account_prefix(s0, n) && s2 == "share" && s4 == "photo" =>
                {
                    if !is_valid_google_key_segment(pid) {
                        return Err(ScreensaverError::InvalidSource(
                            "invalid Google Photos photo id".into(),
                        ));
                    }
                    (id.as_str(), true)
                }
                [s0, ..] if s0 == "album" => {
                    return Err(ScreensaverError::InvalidSource(
                        GOOGLE_PRIVATE_ALBUM_HELP.into(),
                    ));
                }
                [s0, n, s2, ..] if is_account_prefix(s0, n) && s2 == "album" => {
                    return Err(ScreensaverError::InvalidSource(
                        GOOGLE_PRIVATE_ALBUM_HELP.into(),
                    ));
                }
                [s0, s1, ..] if s0 == "lr" && s1 == "album" => {
                    return Err(ScreensaverError::InvalidSource(
                        GOOGLE_PRIVATE_ALBUM_HELP.into(),
                    ));
                }
                _ => {
                    return Err(ScreensaverError::InvalidSource(
                        "photos.google.com share link must use /share/<id> or /u/<n>/share/<id>"
                            .into(),
                    ));
                }
            };
            if !is_valid_google_key_segment(share_id) {
                return Err(ScreensaverError::InvalidSource(
                    "invalid Google Photos share album id".into(),
                ));
            }
            for (k, v) in url.query_pairs() {
                if k == "key" && !is_valid_google_key_segment(&v) {
                    return Err(ScreensaverError::InvalidSource(
                        "invalid Google Photos share key parameter".into(),
                    ));
                }
            }
            if normalize_to_share_root {
                url.set_path(&format!("/share/{share_id}"));
            }
        }
        _ => return Err(ScreensaverError::UntrustedHost),
    }

    Ok(url.to_string())
}

/// Strictly validate a Google Photos CDN image URL (`https://lh[0-9].googleusercontent.com/...`).
///
/// Enforces `https` only, no userinfo, no custom/explicit port, no fragment, host strictly matching
/// `^lh[0-9]\.googleusercontent\.com$`, and a valid non-empty path without `..`.
pub fn validate_google_cdn_url(url_str: &str) -> Result<Url, ScreensaverError> {
    let trimmed = url_str.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(ScreensaverError::InvalidSource(
            "invalid or empty Google CDN URL".into(),
        ));
    }
    if authority_has_explicit_port(trimmed) {
        return Err(ScreensaverError::UntrustedHost);
    }
    let url = Url::parse(trimmed)
        .map_err(|_| ScreensaverError::InvalidSource("invalid Google CDN URL".into()))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return Err(ScreensaverError::UntrustedHost);
    }

    let host = url
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or(ScreensaverError::UntrustedHost)?;
    if host.parse::<Ipv4Addr>().is_ok() {
        return Err(ScreensaverError::UntrustedHost);
    }
    let valid_host = host.len() == "lh0.googleusercontent.com".len()
        && host.starts_with("lh")
        && host.as_bytes()[2].is_ascii_digit()
        && &host[3..] == ".googleusercontent.com";
    if !valid_host {
        return Err(ScreensaverError::UntrustedHost);
    }

    let path = url.path();
    if path.is_empty()
        || path == "/"
        || !path.starts_with('/')
        || path.contains("..")
        || path.contains('\\')
        || path.contains('@')
    {
        return Err(ScreensaverError::InvalidSource(
            "invalid Google CDN image path".into(),
        ));
    }
    let trimmed_path = path.trim_matches('/');
    if trimmed_path.is_empty()
        || trimmed_path == "pw"
        || trimmed_path == "p"
        || path.starts_with("/a/")
        || path.starts_with("/a-/")
    {
        return Err(ScreensaverError::InvalidSource(
            "Google CDN image path must reference a valid photo resource".into(),
        ));
    }

    Ok(url)
}

/// Inspect image header dimensions BEFORE decoding full pixels to reject decompression bombs.
pub fn validate_image_dimensions(bytes: &[u8]) -> Result<(u32, u32), ScreensaverError> {
    if bytes.is_empty() {
        return Err(ScreensaverError::ImageRejected("empty image payload".into()));
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| ScreensaverError::ImageRejected(format!("unrecognized image header: {e}")))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| ScreensaverError::ImageRejected(format!("invalid image header: {e}")))?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || (u64::from(width) * u64::from(height)) > MAX_IMAGE_PIXELS
    {
        return Err(ScreensaverError::ImageRejected(format!(
            "image dimensions {width}x{height} exceed safe bounds"
        )));
    }
    Ok((width, height))
}

pub const FOCAL_SOURCE_VISION_FACE: &str = "vision_face";
pub const FOCAL_SOURCE_VISION_ATTENTION: &str = "vision_attention";
pub const FOCAL_SOURCE_VISION_DEFAULT: &str = "vision_default";
pub const FOCAL_SOURCE_MANUAL: &str = "manual";
pub const FOCAL_SOURCE_SALIENCY: &str = "saliency";
pub const FOCAL_SOURCE_DEFAULT: &str = "default";

/// Clamp a finite normalized focal coordinate into `[0.0, 1.0]`; rejects `NaN` and infinities.
pub fn sanitize_focal_coord(raw: f32) -> Option<f32> {
    raw.is_finite().then(|| raw.clamp(0.0, 1.0))
}

/// Parse and clamp a normalized focal coordinate HTTP header (`X-Quack-Focal-X` / `X-Quack-Focal-Y`).
pub fn parse_focal_header(raw: &str) -> Option<f32> {
    raw.trim().parse::<f32>().ok().and_then(sanitize_focal_coord)
}

/// Allowlist canonical zero-PII focal-point provenance labels.
pub fn sanitize_focal_source(raw: Option<&str>) -> Option<String> {
    let token = raw?.trim().to_ascii_lowercase();
    match token.as_str() {
        FOCAL_SOURCE_VISION_FACE
        | FOCAL_SOURCE_VISION_ATTENTION
        | FOCAL_SOURCE_VISION_DEFAULT
        | FOCAL_SOURCE_MANUAL
        | FOCAL_SOURCE_SALIENCY
        | FOCAL_SOURCE_DEFAULT => Some(token),
        _ => None,
    }
}

/// Returns `true` for client-derived (Apple Vision) or explicit manual focal points that take
/// precedence over Rust luminance/edge saliency fallback.
pub fn is_client_authoritative_focal_source(source: &str) -> bool {
    matches!(
        source,
        FOCAL_SOURCE_VISION_FACE
            | FOCAL_SOURCE_VISION_ATTENTION
            | FOCAL_SOURCE_VISION_DEFAULT
            | FOCAL_SOURCE_MANUAL
    )
}

fn default_focal_y_for_dimensions(width: u32, height: u32) -> f32 {
    if height > width { 0.30 } else { 0.38 }
}

fn default_focal_source() -> String {
    FOCAL_SOURCE_DEFAULT.to_string()
}

fn resolve_asset_focal(asset: &PhotoAsset) -> Option<(f32, f32, String)> {
    let fx = asset.focal_x.and_then(sanitize_focal_coord)?;
    let fy = asset.focal_y.and_then(sanitize_focal_coord)?;
    let src = sanitize_focal_source(asset.focal_source.as_deref())
        .unwrap_or_else(|| FOCAL_SOURCE_MANUAL.to_string());
    Some((fx, fy, src))
}

/// Deterministic photo GUID used by [`LocalFolderPhotoProvider`] and metadata-only focal updates.
pub fn local_folder_photo_guid(album_id: &str, filename: &str, byte_len: u64) -> String {
    let guid_input = format!("{album_id}:{filename}:{byte_len}");
    format!("local-{}", &sha256_hex(guid_input.as_bytes())[..24])
}

/// Metadata-only focal point patch applied to an already-indexed photo in SQLite and live playback.
#[derive(Debug, Clone)]
pub struct PhotoFocalUpdate {
    pub guid: String,
    pub focal_x: f32,
    pub focal_y: f32,
    pub focal_source: String,
}

#[derive(Debug, Clone)]
pub struct ProcessedPhoto {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub focal_x: f32,
    pub focal_y: f32,
    pub sha256: String,
}

/// Validate size/dimensions, resize preserving aspect ratio, compute fast focal saliency, and
/// re-encode as a clean JPEG with zero EXIF/GPS/IPTC metadata.
pub fn process_and_strip_photo(
    raw_bytes: &[u8],
    max_long_edge: u32,
) -> Result<ProcessedPhoto, ScreensaverError> {
    if raw_bytes.len() > MAX_ASSET_BYTES {
        return Err(ScreensaverError::ImageRejected(format!(
            "asset exceeds {} byte limit",
            MAX_ASSET_BYTES
        )));
    }
    let _ = validate_image_dimensions(raw_bytes)?;
    let decoded = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| ScreensaverError::ImageRejected(format!("guess format: {e}")))?
        .decode()
        .map_err(|e| ScreensaverError::ImageRejected(format!("decode image: {e}")))?;

    let target_edge = if max_long_edge == 0 {
        DEFAULT_MAX_LONG_EDGE
    } else {
        max_long_edge
    };
    let resized: DynamicImage = if decoded.width().max(decoded.height()) > target_edge {
        decoded.resize(target_edge, target_edge, FilterType::Triangle)
    } else {
        decoded
    };
    let width = resized.width();
    let height = resized.height();
    let (focal_x, focal_y) = compute_focal_saliency(&resized);

    let rgb = resized.to_rgb8();
    let mut jpeg_bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg_bytes, 86)
        .encode(rgb.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|e| ScreensaverError::ImageRejected(format!("encode clean jpeg: {e}")))?;

    let sha256 = sha256_hex(&jpeg_bytes);
    Ok(ProcessedPhoto {
        jpeg_bytes,
        width,
        height,
        focal_x,
        focal_y,
        sha256,
    })
}

fn compute_focal_saliency(img: &DynamicImage) -> (f32, f32) {
    let is_portrait = img.height() > img.width();
    let default_fy = default_focal_y_for_dimensions(img.width(), img.height());
    let y_anchor = if is_portrait { 0.34_f64 } else { 0.40_f64 };

    let thumb = img.resize_exact(64, 64, FilterType::Triangle).to_rgb8();
    let luma = |x: u32, y: u32| -> f32 {
        let p = thumb.get_pixel(x, y).0;
        0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
    };
    let chroma_at = |x: u32, y: u32| -> f64 {
        let p = thumb.get_pixel(x, y).0;
        f64::from(p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]))
    };

    const INTERIOR_CELLS: f64 = 62.0 * 62.0;
    let mut chroma_sum = 0.0_f64;
    for y in 1..63_u32 {
        for x in 1..63_u32 {
            chroma_sum += chroma_at(x, y);
        }
    }
    let mean_chroma = chroma_sum / INTERIOR_CELLS;

    let mut edge_sum = 0.0_f64;
    let mut chroma_contrast_sum = 0.0_f64;
    let mut weight_sum = 0.0_f64;
    let mut wx_sum = 0.0_f64;
    let mut wy_sum = 0.0_f64;

    for y in 1..63_u32 {
        let ny = f64::from(y) / 63.0;
        // Favor upper-third headroom (y ~ 0.34 portrait, 0.40 landscape) so faces/heads stay framed.
        let y_bias = 1.0 + 0.28 * (-((ny - y_anchor).powi(2)) / 0.12).exp();
        for x in 1..63_u32 {
            let gx = (luma(x + 1, y) - luma(x - 1, y)).abs();
            let gy = (luma(x, y + 1) - luma(x, y - 1)).abs();
            let edge = f64::from(gx + gy);
            edge_sum += edge;

            let p = thumb.get_pixel(x, y).0;
            let r = p[0];
            let g = p[1];
            let b = p[2];
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let chroma_contrast = (f64::from(max_c - min_c) - mean_chroma).max(0.0) * 0.45;
            chroma_contrast_sum += chroma_contrast;
            let skin_bonus = if r > 95
                && g > 40
                && b > 20
                && r > g
                && r > b
                && (r - g) > 15
                && (max_c - min_c) > 15
            {
                if ny <= 0.72 { 32.0_f64 } else { 14.0_f64 }
            } else {
                0.0_f64
            };

            let nx = f64::from(x) / 63.0;
            // Mild additive center prior preserves strong off-center subjects near left/right edges.
            let x_bias = 1.0 + 0.14 * (-((nx - 0.50).powi(2)) / 0.20).exp();

            let signal = edge + chroma_contrast + skin_bonus;
            let w = signal * x_bias * y_bias;
            if w > 1.5 {
                weight_sum += w;
                wx_sum += w * nx;
                wy_sum += w * ny;
            }
        }
    }

    let mean_edge = edge_sum / INTERIOR_CELLS;
    let mean_chroma_contrast = chroma_contrast_sum / INTERIOR_CELLS;
    if weight_sum <= 1e-3 || (mean_edge < 2.5 && mean_chroma_contrast < 2.0) {
        return (0.5, default_fy);
    }
    let fx = (wx_sum / weight_sum).clamp(0.08, 0.92) as f32;
    let fy = (wy_sum / weight_sum).clamp(0.08, 0.92) as f32;
    (fx, fy)
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PhotoAsset {
    pub guid: String,
    pub checksum: String,
    pub caption: String,
    pub taken_at_epoch: i64,
    pub width: u32,
    pub height: u32,
    pub media_type: String,
    #[serde(default)]
    pub location_label: String,
    #[serde(default)]
    pub derivative_id: Option<String>,
    #[serde(default)]
    pub local_path: Option<PathBuf>,
    #[serde(default)]
    pub plugin_url: Option<String>,
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub focal_x: Option<f32>,
    #[serde(default)]
    pub focal_y: Option<f32>,
    #[serde(default)]
    pub focal_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoManifest {
    pub album_id: String,
    pub album_name: String,
    pub cursor: Option<String>,
    pub resolved_shard_host: Option<String>,
    pub assets: Vec<PhotoAsset>,
}

#[async_trait]
pub trait PhotoProvider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn label(&self) -> &str;
    fn priority(&self) -> u32;

    async fn sync_manifest(
        &self,
        cursor: Option<&str>,
    ) -> Result<PhotoManifest, ScreensaverError>;

    async fn fetch_asset(
        &self,
        asset: &PhotoAsset,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError>;

    async fn fetch_assets_batch(
        &self,
        assets: &[PhotoAsset],
        max_bytes: usize,
    ) -> Vec<(String, Result<Vec<u8>, ScreensaverError>)> {
        let mut results = Vec::with_capacity(assets.len());
        for asset in assets {
            let res = self.fetch_asset(asset, max_bytes).await;
            results.push((asset.guid.clone(), res));
        }
        results
    }
}

fn build_http_client(timeout: Duration) -> Client {
    ensure_rustls_crypto_provider();
    Client::builder()
        .redirect(Policy::none())
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| Client::new())
}

async fn read_response_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ScreensaverError> {
    if let Some(len) = response.content_length()
        && len > limit as u64
    {
        return Err(ScreensaverError::Network(format!(
            "response content-length {len} exceeds {limit} byte limit"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ScreensaverError::Network(format!("read response chunk: {e}")))?
    {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(ScreensaverError::Network(format!(
                "response body exceeds {limit} byte limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn deserialize_opt_u32_or_str<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Some(Value::String(s)) => s.trim().parse::<u32>().ok(),
        _ => None,
    })
}

fn deserialize_opt_u64_or_str<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
struct WebstreamDerivative {
    #[serde(default)]
    checksum: String,
    #[serde(default, deserialize_with = "deserialize_opt_u32_or_str")]
    width: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_u32_or_str")]
    height: Option<u32>,
    #[serde(default, rename = "fileSize", deserialize_with = "deserialize_opt_u64_or_str")]
    file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct WebstreamPhoto {
    #[serde(default, rename = "photoGuid")]
    photo_guid: String,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default, rename = "dateCreated")]
    date_created: Option<String>,
    #[serde(default, rename = "batchDateCreated")]
    batch_date_created: Option<String>,
    #[serde(default, rename = "mediaAssetType")]
    media_asset_type: Option<String>,
    #[serde(default)]
    derivatives: BTreeMap<String, WebstreamDerivative>,
}

#[derive(Debug, Deserialize)]
struct WebstreamResponse {
    #[serde(default, rename = "streamName")]
    stream_name: Option<String>,
    #[serde(default, rename = "streamCtag")]
    stream_ctag: Option<String>,
    #[serde(default)]
    photos: Vec<WebstreamPhoto>,
}

#[derive(Debug, Deserialize)]
struct WebassetLocation {
    #[serde(default)]
    hosts: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct WebassetItem {
    #[serde(default)]
    url_location: String,
    #[serde(default)]
    url_path: String,
}

#[derive(Debug, Deserialize)]
struct WebassetResponse {
    #[serde(default)]
    locations: HashMap<String, WebassetLocation>,
    #[serde(default)]
    items: HashMap<String, WebassetItem>,
}

fn is_unsupported_derivative_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    (lower.len() >= 2
        && lower.ends_with('p')
        && lower[..lower.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit()))
        || lower.contains("video")
        || lower.contains("mpeg")
        || lower.contains("mov")
        || lower.contains("mp4")
        || lower.contains("m4v")
        || lower.contains("hevc")
        || lower.contains("heic")
        || lower.contains("heif")
        || lower.contains("avif")
        || lower.contains("livephoto")
}

fn select_image_derivative(photo: &WebstreamPhoto) -> Option<(String, &WebstreamDerivative)> {
    let is_video_asset = photo
        .media_asset_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("video"));

    let base_candidates: Vec<(&String, &WebstreamDerivative)> = photo
        .derivatives
        .iter()
        .filter(|(k, d)| {
            if d.checksum.trim().is_empty() {
                return false;
            }
            if is_unsupported_derivative_key(k) {
                return false;
            }
            if is_video_asset {
                let kl = k.to_ascii_lowercase();
                let is_poster_key =
                    kl.contains("poster") || kl.bytes().all(|b| b.is_ascii_digit());
                if !is_poster_key {
                    return false;
                }
            }
            true
        })
        .collect();

    if base_candidates.is_empty() {
        return None;
    }

    let mut candidates: Vec<(&String, &WebstreamDerivative)> = base_candidates
        .iter()
        .copied()
        .filter(|(_, d)| d.width.unwrap_or(0) > 0 && d.height.unwrap_or(0) > 0)
        .collect();

    if candidates.is_empty() {
        // Fallback when Apple omits width/height metadata on derivatives: prefer numeric JPEG keys.
        let mut unsized_candidates = base_candidates;
        unsized_candidates.sort_by_key(|(k, d)| {
            let is_numeric = !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit());
            (!is_numeric, d.file_size.unwrap_or(u64::MAX))
        });
        let (k, d) = unsized_candidates[0];
        return Some((k.clone(), d));
    }

    // Prefer smallest image derivative with max(w, h) >= 1280, preferring numeric JPEG keys.
    let mut hi_res: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|(_, d)| d.width.unwrap_or(0).max(d.height.unwrap_or(0)) >= 1280)
        .collect();
    if !hi_res.is_empty() {
        hi_res.sort_by_key(|(k, d)| {
            let is_numeric = !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit());
            let w = d.width.unwrap_or(0);
            let h = d.height.unwrap_or(0);
            (
                !is_numeric,
                w.max(h),
                u64::from(w) * u64::from(h),
                d.file_size.unwrap_or(u64::MAX),
            )
        });
        let (k, d) = hi_res[0];
        return Some((k.clone(), d));
    }

    // Fallback: largest image derivative available (prefer numeric JPEG keys on ties).
    candidates.sort_by_key(|(k, d)| {
        let is_numeric = !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit());
        let w = d.width.unwrap_or(0);
        let h = d.height.unwrap_or(0);
        (w.max(h), u64::from(w) * u64::from(h), is_numeric)
    });
    let (k, d) = candidates.pop()?;
    Some((k.clone(), d))
}

fn parse_icloud_timestamp(raw: Option<&str>) -> i64 {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// Direct zero-login Apple iCloud Shared Album provider (`sharedstreams` web API).
pub struct IcloudSharedAlbumProvider {
    id: String,
    label: String,
    token_raw: String,
    priority: u32,
    shard_host: Mutex<String>,
    base_url_override: Option<String>,
    manifest_client: Client,
    asset_client: Client,
}

impl fmt::Debug for IcloudSharedAlbumProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IcloudSharedAlbumProvider")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("token", &"<redacted>")
            .field("priority", &self.priority)
            .field("has_base_url_override", &self.base_url_override.is_some())
            .finish()
    }
}

impl IcloudSharedAlbumProvider {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        token_or_env: impl Into<String>,
        priority: u32,
        cached_shard_host: Option<&str>,
        base_url_override: Option<String>,
    ) -> Result<Self, ScreensaverError> {
        let initial_host = match cached_shard_host {
            Some(h) if !h.trim().is_empty() => validate_sharedstreams_host(h)?,
            _ => DEFAULT_SHAREDSTREAMS_HOST.to_string(),
        };
        Ok(Self {
            id: id.into(),
            label: label.into(),
            token_raw: token_or_env.into(),
            priority,
            shard_host: Mutex::new(initial_host),
            base_url_override,
            manifest_client: build_http_client(MANIFEST_TIMEOUT),
            asset_client: build_http_client(ASSET_TIMEOUT),
        })
    }

    fn resolve_token(&self) -> Result<String, ScreensaverError> {
        let secret = resolve_secret_value(&self.token_raw)?;
        parse_icloud_shared_album_token(&secret)
    }

    fn endpoint_url(&self, shard_host: &str, token: &str, path: &str) -> Result<Url, ScreensaverError> {
        let suffix = format!("/{token}/sharedstreams/{path}");
        if let Some(base) = &self.base_url_override {
            let base_url = Url::parse(base)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock base url".into()))?;
            base_url
                .join(&suffix)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock path".into()))
        } else {
            let valid_host = validate_sharedstreams_host(shard_host)?;
            Url::parse(&format!("https://{valid_host}{suffix}"))
                .map_err(|_| ScreensaverError::UntrustedHost)
        }
    }

    async fn post_sharedstreams(
        &self,
        token: &str,
        endpoint_name: &str,
        body: &Value,
    ) -> Result<(Vec<u8>, String), ScreensaverError> {
        let payload = serde_json::to_string(body)
            .map_err(|e| ScreensaverError::Network(format!("encode sharedstreams body: {e}")))?;
        for attempt in 0..3 {
            let current_host = self.shard_host.lock().unwrap().clone();
            let url = self.endpoint_url(&current_host, token, endpoint_name)?;
            let resp = self
                .manifest_client
                .post(url)
                .header("Origin", "https://www.icloud.com")
                .header("Referer", "https://www.icloud.com/")
                .header("Accept", "application/json")
                .header("Accept-Encoding", "identity")
                .header("Content-Type", "text/plain")
                .body(payload.clone())
                .send()
                .await
                .map_err(|e| {
                    ScreensaverError::Network(format!(
                        "sharedstreams request failed: {}",
                        e.without_url()
                    ))
                })?;

            if resp.status().as_u16() == 330 && attempt < 2 {
                let header_host = resp
                    .headers()
                    .get("x-apple-mme-host")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body_bytes = read_response_limited(resp, 16 * 1024).await.unwrap_or_default();
                let body_host = serde_json::from_slice::<Value>(&body_bytes)
                    .ok()
                    .and_then(|v| {
                        v.get("X-Apple-MMe-Host")
                            .or_else(|| v.get("x-apple-mme-host"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                let next_host = header_host
                    .or(body_host)
                    .ok_or(ScreensaverError::UntrustedHost)?;
                let validated = validate_sharedstreams_host(&next_host)?;
                *self.shard_host.lock().unwrap() = validated;
                continue;
            }

            if !resp.status().is_success() {
                let code = resp.status().as_u16();
                if matches!(code, 401 | 403 | 404) {
                    return Err(ScreensaverError::Network(format!(
                        "sharedstreams {endpoint_name} HTTP {code} (album not found or Public Website is turned off in iCloud Shared Album settings)"
                    )));
                }
                return Err(ScreensaverError::Network(format!(
                    "sharedstreams {endpoint_name} HTTP {code}"
                )));
            }
            let bytes = read_response_limited(resp, MAX_MANIFEST_BYTES).await?;
            let resolved = self.shard_host.lock().unwrap().clone();
            return Ok((bytes, resolved));
        }

        Err(ScreensaverError::Network(
            "sharedstreams exceeded HTTP 330 redirect limit".into(),
        ))
    }

    async fn fetch_webasseturls_chunk(
        &self,
        token: &str,
        chunk: &[PhotoAsset],
    ) -> Result<WebassetResponse, ScreensaverError> {
        let guids: Vec<&str> = chunk.iter().map(|a| a.guid.as_str()).collect();
        let body = json!({ "photoGuids": guids });
        let (bytes, _) = self.post_sharedstreams(token, "webasseturls", &body).await?;
        serde_json::from_slice::<WebassetResponse>(&bytes)
            .map_err(|e| ScreensaverError::Network(format!("parse webasseturls json: {e}")))
    }

    async fn download_cdn_item(
        &self,
        resp_meta: &WebassetResponse,
        checksum: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError> {
        let item = resp_meta
            .items
            .get(checksum)
            .ok_or_else(|| ScreensaverError::Network("missing checksum in webasseturls".into()))?;
        let raw_host = resp_meta
            .locations
            .get(&item.url_location)
            .and_then(|loc| loc.hosts.first())
            .map(String::as_str)
            .unwrap_or(item.url_location.as_str());

        let valid_cdn_host = validate_icloud_cdn_host(raw_host)?;
        if !item.url_path.starts_with('/') || item.url_path.contains('@') {
            return Err(ScreensaverError::UntrustedHost);
        }

        let target_url = if let Some(base) = &self.base_url_override {
            let base_url = Url::parse(base)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock base url".into()))?;
            base_url
                .join(&item.url_path)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock cdn path".into()))?
        } else {
            Url::parse(&format!("https://{valid_cdn_host}{}", item.url_path))
                .map_err(|_| ScreensaverError::UntrustedHost)?
        };

        let resp = self
            .asset_client
            .get(target_url)
            .send()
            .await
            .map_err(|e| ScreensaverError::Network(format!("cdn download failed: {}", e.without_url())))?;
        if !resp.status().is_success() {
            return Err(ScreensaverError::Network(format!(
                "cdn download HTTP {}",
                resp.status().as_u16()
            )));
        }
        read_response_limited(resp, max_bytes.min(MAX_ASSET_BYTES)).await
    }
}

#[async_trait]
impl PhotoProvider for IcloudSharedAlbumProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "icloud_shared_album"
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    async fn sync_manifest(
        &self,
        cursor: Option<&str>,
    ) -> Result<PhotoManifest, ScreensaverError> {
        let token = self.resolve_token()?;
        let body = json!({ "streamCtag": cursor });
        let (bytes, resolved_host) = self.post_sharedstreams(&token, "webstream", &body).await?;
        let parsed: WebstreamResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ScreensaverError::Network(format!("parse webstream json: {e}")))?;

        let mut assets = Vec::new();
        for photo in &parsed.photos {
            if photo.photo_guid.trim().is_empty() {
                continue;
            }
            let Some((deriv_key, deriv)) = select_image_derivative(photo) else {
                continue;
            };
            let caption = sanitize_text(photo.caption.as_deref().unwrap_or(""), 240)
                .trim()
                .to_string();
            let taken_at = parse_icloud_timestamp(
                photo
                    .date_created
                    .as_deref()
                    .or(photo.batch_date_created.as_deref()),
            );
            assets.push(PhotoAsset {
                guid: photo.photo_guid.clone(),
                checksum: deriv.checksum.clone(),
                caption,
                taken_at_epoch: taken_at,
                width: deriv.width.unwrap_or(0),
                height: deriv.height.unwrap_or(0),
                media_type: "image".to_string(),
                location_label: String::new(),
                derivative_id: Some(deriv_key),
                local_path: None,
                plugin_url: None,
                people: Vec::new(),
                focal_x: None,
                focal_y: None,
                focal_source: None,
            });
        }

        let album_name = parsed
            .stream_name
            .as_deref()
            .map(|s| sanitize_text(s, 96).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.label.clone());

        Ok(PhotoManifest {
            album_id: self.id.clone(),
            album_name,
            cursor: parsed.stream_ctag,
            resolved_shard_host: Some(resolved_host),
            assets,
        })
    }

    async fn fetch_asset(
        &self,
        asset: &PhotoAsset,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError> {
        let token = self.resolve_token()?;
        let meta = self
            .fetch_webasseturls_chunk(&token, std::slice::from_ref(asset))
            .await?;
        self.download_cdn_item(&meta, &asset.checksum, max_bytes).await
    }

    async fn fetch_assets_batch(
        &self,
        assets: &[PhotoAsset],
        max_bytes: usize,
    ) -> Vec<(String, Result<Vec<u8>, ScreensaverError>)> {
        let token = match self.resolve_token() {
            Ok(t) => t,
            Err(_e) => {
                return assets
                    .iter()
                    .map(|a| (a.guid.clone(), Err(ScreensaverError::InvalidToken)))
                    .collect();
            }
        };

        let mut out = Vec::with_capacity(assets.len());
        for chunk in assets.chunks(ASSET_BATCH_CHUNK) {
            match self.fetch_webasseturls_chunk(&token, chunk).await {
                Ok(meta) => {
                    for asset in chunk {
                        let res = self.download_cdn_item(&meta, &asset.checksum, max_bytes).await;
                        out.push((asset.guid.clone(), res));
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    for asset in chunk {
                        out.push((asset.guid.clone(), Err(ScreensaverError::Network(msg.clone()))));
                    }
                }
            }
        }
        out
    }
}

/// Parsed photo item extracted from a Google Photos Shared Album page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleSharedPhotoEntry {
    pub guid: String,
    pub base_url: String,
    pub width: u32,
    pub height: u32,
    pub taken_at_epoch: i64,
    pub caption: String,
}

fn strip_google_cdn_size_suffix(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw).trim();
    if let Some(slash_pos) = without_query.rfind('/') {
        let (prefix, last_seg) = without_query.split_at(slash_pos + 1);
        if let Some(eq_pos) = last_seg.find('=') {
            return format!("{prefix}{}", &last_seg[..eq_pos]);
        }
    }
    without_query.to_string()
}

fn is_google_photo_candidate_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return false;
    }
    let Ok(url) = Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let path = url.path();
    if path.is_empty() || path == "/" || path.contains("..") || path.contains('\\') {
        return false;
    }
    if host.ends_with(".googleusercontent.com") {
        // Ignore user avatar/profile icons (/a/ or /a-/).
        return !path.starts_with("/a/") && !path.starts_with("/a-/");
    }
    matches!(host.as_str(), "127.0.0.1" | "localhost")
}

fn extract_creation_epoch_from_slice(items: &[Value]) -> i64 {
    for val in items {
        if let Some(ms) = val.as_i64()
            && ms > 1_000_000_000_000
        {
            return ms / 1000;
        }
    }
    0
}

fn extract_balanced_json_slice(s: &str) -> Option<&str> {
    let open = s.as_bytes().first().copied()?;
    let close = match open {
        b'[' => b']',
        b'{' => b'}',
        _ => return None,
    };
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            c if c == open => depth += 1,
            c if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_google_entries_from_value(
    val: &Value,
    seen_guids: &mut HashSet<String>,
    seen_paths: &mut HashSet<String>,
    out: &mut Vec<GoogleSharedPhotoEntry>,
) {
    match val {
        Value::Array(arr) => {
            // Shape 1: ["<UID>", ["https://lh<N>.googleusercontent.com/pw/<TOKEN>", <W>, <H>, ...], <CREATION_MS>, ...]
            if arr.len() >= 2
                && let Some(uid) = arr[0].as_str().map(str::trim)
                && !uid.is_empty()
                && !uid.contains("://")
                && !uid.starts_with('/')
                && let Some(media) = arr[1].as_array()
                && let Some(raw_url) = media.first().and_then(Value::as_str)
                && is_google_photo_candidate_url(raw_url)
            {
                let base_url = strip_google_cdn_size_suffix(raw_url);
                let url_path = Url::parse(&base_url)
                    .map(|u| u.path().to_string())
                    .unwrap_or_else(|_| base_url.clone());
                let width = media
                    .get(1)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let height = media
                    .get(2)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let taken_at_epoch = arr
                    .get(2..arr.len().min(6))
                    .map(extract_creation_epoch_from_slice)
                    .unwrap_or(0);
                if seen_guids.insert(uid.to_string()) && seen_paths.insert(url_path) {
                    out.push(GoogleSharedPhotoEntry {
                        guid: uid.to_string(),
                        base_url,
                        width,
                        height,
                        taken_at_epoch,
                        caption: String::new(),
                    });
                }
                return;
            }

            // Shape 2a: [["https://lh<N>.googleusercontent.com/pw/<TOKEN>", <W>, <H>], <CREATION_MS>, ...]
            if arr.len() >= 2
                && let Some(media) = arr[0].as_array()
                && let Some(raw_url) = media.first().and_then(Value::as_str)
                && is_google_photo_candidate_url(raw_url)
            {
                let base_url = strip_google_cdn_size_suffix(raw_url);
                let url_path = Url::parse(&base_url)
                    .map(|u| u.path().to_string())
                    .unwrap_or_else(|_| base_url.clone());
                let guid = format!("gp-{}", &sha256_hex(url_path.as_bytes())[..24]);
                let width = media
                    .get(1)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let height = media
                    .get(2)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let taken_at_epoch = arr
                    .get(1..arr.len().min(6))
                    .map(extract_creation_epoch_from_slice)
                    .unwrap_or(0);
                if seen_guids.insert(guid.clone()) && seen_paths.insert(url_path) {
                    out.push(GoogleSharedPhotoEntry {
                        guid,
                        base_url,
                        width,
                        height,
                        taken_at_epoch,
                        caption: String::new(),
                    });
                }
                return;
            }

            // Shape 2b: ["https://lh<N>.googleusercontent.com/pw/<TOKEN>", <W>, <H>, ...] (omitted UID)
            if let Some(raw_url) = arr.first().and_then(Value::as_str)
                && is_google_photo_candidate_url(raw_url)
            {
                let base_url = strip_google_cdn_size_suffix(raw_url);
                let url_path = Url::parse(&base_url)
                    .map(|u| u.path().to_string())
                    .unwrap_or_else(|_| base_url.clone());
                let guid = format!("gp-{}", &sha256_hex(url_path.as_bytes())[..24]);
                let width = arr
                    .get(1)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let height = arr
                    .get(2)
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let taken_at_epoch = arr
                    .get(3..arr.len().min(7))
                    .map(extract_creation_epoch_from_slice)
                    .unwrap_or(0);
                if seen_guids.insert(guid.clone()) && seen_paths.insert(url_path) {
                    out.push(GoogleSharedPhotoEntry {
                        guid,
                        base_url,
                        width,
                        height,
                        taken_at_epoch,
                        caption: String::new(),
                    });
                }
                return;
            }

            for item in arr {
                collect_google_entries_from_value(item, seen_guids, seen_paths, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_google_entries_from_value(v, seen_guids, seen_paths, out);
            }
        }
        _ => {}
    }
}

/// Pure-Rust `AF_initDataCallback` / embedded JSON parser for Google Photos Shared Album HTML.
pub fn parse_google_photos_share_html(html: &str) -> Vec<GoogleSharedPhotoEntry> {
    const MAX_AF_CALLBACK_BLOCKS: usize = 64;
    const MAX_FALLBACK_ARRAY_PROBES: usize = 128;
    const MAX_PARSE_SCAN_BYTES: usize = MAX_MANIFEST_BYTES * 2;

    let mut entries = Vec::new();
    let mut seen_guids = HashSet::new();
    let mut seen_paths = HashSet::new();

    // 1. Primary path: scan AF_initDataCallback(...) blocks and parse their `data:` JSON payloads.
    let mut search_from = 0usize;
    let mut callback_blocks = 0usize;
    let mut bytes_scanned = 0usize;
    while let Some(rel) = html[search_from..].find("AF_initDataCallback(") {
        callback_blocks += 1;
        if callback_blocks > MAX_AF_CALLBACK_BLOCKS || bytes_scanned > MAX_PARSE_SCAN_BYTES {
            break;
        }
        let block_start = search_from + rel + "AF_initDataCallback(".len();
        let tail = &html[block_start..];
        let mut cursor = 0usize;
        let mut parsed_block = false;
        let mut next_search_from = block_start;
        while let Some(data_rel) = tail[cursor..].find("data") {
            let after_key = &tail[cursor + data_rel + 4..];
            let trimmed_key = after_key.trim_start_matches(['"', '\'']).trim_start();
            if let Some(after_colon) = trimmed_key.strip_prefix(':') {
                let mut rhs = after_colon.trim_start();
                if let Some(fn_rest) = rhs.strip_prefix("function")
                    && let Some(ret_pos) = fn_rest.find("return")
                    && ret_pos < 64
                {
                    rhs = fn_rest[ret_pos + "return".len()..].trim_start();
                }
                if rhs.starts_with('[') || rhs.starts_with('{') {
                    if let Some(json_slice) = extract_balanced_json_slice(rhs) {
                        bytes_scanned = bytes_scanned.saturating_add(json_slice.len());
                        if let Ok(val) = serde_json::from_str::<Value>(json_slice) {
                            collect_google_entries_from_value(
                                &val,
                                &mut seen_guids,
                                &mut seen_paths,
                                &mut entries,
                            );
                            parsed_block = true;
                            let offset = (json_slice.as_ptr() as usize)
                                .saturating_sub(html.as_ptr() as usize);
                            next_search_from =
                                offset.saturating_add(json_slice.len()).max(block_start);
                            break;
                        }
                    } else {
                        bytes_scanned = bytes_scanned.saturating_add(rhs.len());
                        break;
                    }
                }
            }
            cursor += data_rel + 4;
            if cursor > 512 || bytes_scanned > MAX_PARSE_SCAN_BYTES {
                break;
            }
        }
        if !parsed_block
            && bytes_scanned <= MAX_PARSE_SCAN_BYTES
            && let Some(arr_pos) = tail.find('[')
            && arr_pos < 256
        {
            let slice = &tail[arr_pos..];
            if let Some(json_slice) = extract_balanced_json_slice(slice) {
                bytes_scanned = bytes_scanned.saturating_add(json_slice.len());
                if let Ok(val) = serde_json::from_str::<Value>(json_slice) {
                    collect_google_entries_from_value(
                        &val,
                        &mut seen_guids,
                        &mut seen_paths,
                        &mut entries,
                    );
                    next_search_from =
                        block_start.saturating_add(arr_pos).saturating_add(json_slice.len());
                }
            } else {
                bytes_scanned = bytes_scanned.saturating_add(slice.len());
            }
        }
        search_from = next_search_from;
    }

    // 2. Fallback: scan embedded top-level JSON arrays if no AF_initDataCallback entries matched.
    if entries.is_empty() {
        let mut idx = 0usize;
        let mut probes = 0usize;
        let mut fallback_scanned = 0usize;
        while let Some(rel) = html[idx..].find('[') {
            probes += 1;
            if probes > MAX_FALLBACK_ARRAY_PROBES || fallback_scanned > MAX_PARSE_SCAN_BYTES {
                break;
            }
            let pos = idx + rel;
            if let Some(json_slice) = extract_balanced_json_slice(&html[pos..]) {
                fallback_scanned = fallback_scanned.saturating_add(json_slice.len());
                if (json_slice.contains("googleusercontent.com")
                    || json_slice.contains("/pw/")
                    || json_slice.contains("/p/"))
                    && let Ok(val) = serde_json::from_str::<Value>(json_slice)
                {
                    collect_google_entries_from_value(
                        &val,
                        &mut seen_guids,
                        &mut seen_paths,
                        &mut entries,
                    );
                }
                idx = pos + json_slice.len();
            } else {
                // Unclosed bracket to EOF: stop scanning remaining tails to avoid O(N^2) CPU DoS.
                break;
            }
        }
    }

    entries
}

fn unescape_basic_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

fn extract_html_attr<'a>(tag: &'a str, attr_name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&needle) {
        let pos = from + rel;
        if pos > 0 && !tag.as_bytes()[pos - 1].is_ascii_whitespace() {
            from = pos + needle.len();
            continue;
        }
        let val_start = pos + needle.len();
        let rest = &tag[val_start..];
        let quote = rest.as_bytes().first().copied()?;
        if quote == b'"' || quote == b'\'' {
            let inner = &rest[1..];
            if let Some(end) = inner.find(quote as char) {
                return Some(&inner[..end]);
            }
        }
        return None;
    }
    None
}

fn extract_og_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<meta") {
        let start = from + rel;
        let Some(end_rel) = html[start..].find('>') else {
            break;
        };
        let tag = &html[start..=start + end_rel];
        if extract_html_attr(tag, "property")
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("og:title"))
            && let Some(content) = extract_html_attr(tag, "content")
        {
            let decoded = unescape_basic_html_entities(content);
            let clean = sanitize_text(&decoded, 96).trim().to_string();
            if !clean.is_empty() {
                return Some(clean);
            }
        }
        from = start + end_rel + 1;
    }
    None
}

/// Direct zero-login Google Photos Shared Album provider (`AF_initDataCallback` HTML parser).
pub struct GooglePhotosSharedAlbumProvider {
    id: String,
    label: String,
    share_url_raw: String,
    priority: u32,
    base_url_override: Option<String>,
    manifest_client: Client,
    asset_client: Client,
}

impl fmt::Debug for GooglePhotosSharedAlbumProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GooglePhotosSharedAlbumProvider")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("share_url", &"<redacted>")
            .field("priority", &self.priority)
            .field("has_base_url_override", &self.base_url_override.is_some())
            .finish()
    }
}

impl GooglePhotosSharedAlbumProvider {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        share_url_or_env: impl Into<String>,
        priority: u32,
        base_url_override: Option<String>,
    ) -> Result<Self, ScreensaverError> {
        Ok(Self {
            id: id.into(),
            label: label.into(),
            share_url_raw: share_url_or_env.into(),
            priority,
            base_url_override,
            manifest_client: build_http_client(MANIFEST_TIMEOUT),
            asset_client: build_http_client(ASSET_TIMEOUT),
        })
    }

    fn resolve_initial_url(&self) -> Result<Url, ScreensaverError> {
        let resolved = resolve_secret_value(&self.share_url_raw)?;
        if let Some(base) = &self.base_url_override {
            let base_url = Url::parse(base)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock base url".into()))?;
            let normalized = parse_google_photos_share_url(&resolved).unwrap_or(resolved);
            if let Ok(parsed) = Url::parse(&normalized) {
                let mut rel = parsed.path().to_string();
                if let Some(q) = parsed.query() {
                    rel.push('?');
                    rel.push_str(q);
                }
                base_url
                    .join(&rel)
                    .map_err(|_| ScreensaverError::InvalidSource("invalid mock share path".into()))
            } else {
                base_url
                    .join(normalized.trim_start_matches('/'))
                    .map_err(|_| ScreensaverError::InvalidSource("invalid mock share path".into()))
            }
        } else {
            let valid = parse_google_photos_share_url(&resolved)?;
            Url::parse(&valid).map_err(|_| ScreensaverError::UntrustedHost)
        }
    }

    fn validate_redirect_url(&self, current: &Url, location: &str) -> Result<Url, ScreensaverError> {
        let mut resolved = current
            .join(location.trim())
            .map_err(|_| ScreensaverError::UntrustedHost)?;
        resolved.set_fragment(None);
        if let Some(host) = resolved.host_str().map(str::to_ascii_lowercase) {
            if host == "accounts.google.com" {
                return Err(ScreensaverError::InvalidSource(
                    "Google Photos redirected to sign-in — make sure link sharing is enabled (Share -> Create link)".into(),
                ));
            }
            if host == "consent.google.com" {
                return Err(ScreensaverError::InvalidSource(
                    "Google Photos redirected to a consent page; verify the album is publicly shared".into(),
                ));
            }
        }
        if let Some(base) = &self.base_url_override {
            let base_url = Url::parse(base)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock base url".into()))?;
            if resolved.host_str() == base_url.host_str() && resolved.port() == base_url.port() {
                return Ok(resolved);
            }
            let validated = parse_google_photos_share_url(resolved.as_str())?;
            let gp_url = Url::parse(&validated).map_err(|_| ScreensaverError::UntrustedHost)?;
            let mut rel = gp_url.path().to_string();
            if let Some(q) = gp_url.query() {
                rel.push('?');
                rel.push_str(q);
            }
            base_url
                .join(&rel)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock redirect path".into()))
        } else {
            let validated = parse_google_photos_share_url(resolved.as_str())?;
            Url::parse(&validated).map_err(|_| ScreensaverError::UntrustedHost)
        }
    }

    fn resolve_cdn_fetch_url(&self, raw_url: &str) -> Result<Url, ScreensaverError> {
        if let Some(base) = &self.base_url_override {
            let base_url = Url::parse(base)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock base url".into()))?;
            let parsed = Url::parse(raw_url)
                .map_err(|_| ScreensaverError::InvalidSource("invalid Google CDN URL".into()))?;
            if parsed.host_str() == base_url.host_str() && parsed.port() == base_url.port() {
                return Ok(parsed);
            }
            let _ = validate_google_cdn_url(raw_url)?;
            let mut rel = parsed.path().to_string();
            if let Some(q) = parsed.query() {
                rel.push('?');
                rel.push_str(q);
            }
            base_url
                .join(&rel)
                .map_err(|_| ScreensaverError::InvalidSource("invalid mock cdn path".into()))
        } else {
            validate_google_cdn_url(raw_url)
        }
    }
}

#[async_trait]
impl PhotoProvider for GooglePhotosSharedAlbumProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "google_photos_shared_album"
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    async fn sync_manifest(
        &self,
        _cursor: Option<&str>,
    ) -> Result<PhotoManifest, ScreensaverError> {
        let mut current_url = self.resolve_initial_url()?;
        let mut html_bytes: Option<Vec<u8>> = None;

        for hop in 0..=MAX_GOOGLE_REDIRECT_HOPS {
            let resp = self
                .manifest_client
                .get(current_url.clone())
                .header("User-Agent", BROWSER_USER_AGENT)
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Accept-Encoding", "identity")
                .send()
                .await
                .map_err(|e| {
                    ScreensaverError::Network(format!(
                        "google photos share request failed: {}",
                        e.without_url()
                    ))
                })?;

            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_GOOGLE_REDIRECT_HOPS {
                    return Err(ScreensaverError::Network(
                        "google photos share exceeded redirect limit".into(),
                    ));
                }
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        ScreensaverError::Network(
                            "google photos redirect missing location header".into(),
                        )
                    })?;
                current_url = self.validate_redirect_url(&current_url, loc)?;
                continue;
            }

            if !status.is_success() {
                let code = status.as_u16();
                if matches!(code, 401 | 403 | 404) {
                    return Err(ScreensaverError::Network(format!(
                        "google photos share HTTP {code} (album not found or link sharing is off)"
                    )));
                }
                return Err(ScreensaverError::Network(format!(
                    "google photos share HTTP {code}"
                )));
            }
            html_bytes = Some(read_response_limited(resp, MAX_MANIFEST_BYTES).await?);
            break;
        }

        let bytes = html_bytes.ok_or_else(|| {
            ScreensaverError::Network("google photos share did not produce response body".into())
        })?;
        let html = String::from_utf8_lossy(&bytes).into_owned();
        let album_name = extract_og_title(&html).unwrap_or_else(|| self.label.clone());
        let parsed_entries = tokio::task::spawn_blocking(move || parse_google_photos_share_html(&html))
            .await
            .map_err(|e| ScreensaverError::Network(format!("google photos html parser worker: {e}")))?;

        let mut assets = Vec::with_capacity(parsed_entries.len());
        let mut seen_guids = HashSet::new();
        for entry in parsed_entries {
            if !seen_guids.insert(entry.guid.clone()) {
                continue;
            }
            if self.base_url_override.is_none() && validate_google_cdn_url(&entry.base_url).is_err()
            {
                continue;
            }
            let url_path = Url::parse(&entry.base_url)
                .map(|u| u.path().to_string())
                .unwrap_or_else(|_| entry.base_url.clone());
            let checksum =
                sha256_hex(format!("{}:{}", entry.guid, url_path).as_bytes())[..32].to_string();
            let caption = sanitize_text(&entry.caption, 240).trim().to_string();
            assets.push(PhotoAsset {
                guid: entry.guid,
                checksum,
                caption,
                taken_at_epoch: entry.taken_at_epoch,
                width: entry.width,
                height: entry.height,
                media_type: "image".to_string(),
                location_label: String::new(),
                derivative_id: None,
                local_path: None,
                plugin_url: Some(format!("{}=w1600-h1600", entry.base_url)),
                people: Vec::new(),
                focal_x: None,
                focal_y: None,
                focal_source: None,
            });
        }

        Ok(PhotoManifest {
            album_id: self.id.clone(),
            album_name,
            cursor: None,
            resolved_shard_host: None,
            assets,
        })
    }

    async fn fetch_asset(
        &self,
        asset: &PhotoAsset,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError> {
        let raw_url = asset.plugin_url.as_deref().ok_or_else(|| {
            ScreensaverError::InvalidSource("google photos asset missing remote url".into())
        })?;
        let target_url = self.resolve_cdn_fetch_url(raw_url)?;
        let resp = self
            .asset_client
            .get(target_url)
            .send()
            .await
            .map_err(|e| {
                ScreensaverError::Network(format!("google cdn download failed: {}", e.without_url()))
            })?;
        if !resp.status().is_success() {
            return Err(ScreensaverError::Network(format!(
                "google cdn download HTTP {}",
                resp.status().as_u16()
            )));
        }
        read_response_limited(resp, max_bytes.min(MAX_ASSET_BYTES)).await
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct LocalPhotoMeta {
    #[serde(default)]
    pub(crate) location: Option<String>,
    #[serde(default)]
    pub(crate) location_label: Option<String>,
    #[serde(default)]
    pub(crate) city: Option<String>,
    #[serde(default)]
    pub(crate) country: Option<String>,
    #[serde(default)]
    pub(crate) taken_at_epoch: Option<i64>,
    #[serde(default)]
    pub(crate) caption: Option<String>,
    #[serde(default)]
    pub(crate) people: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focal_x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focal_y: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) focal_source: Option<String>,
}

pub(crate) fn resolve_meta_location(
    location: Option<&str>,
    location_label: Option<&str>,
    city: Option<&str>,
    country: Option<&str>,
) -> String {
    let raw = location
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            location_label
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            let c = city.map(str::trim).unwrap_or("");
            let co = country.map(str::trim).unwrap_or("");
            match (c.is_empty(), co.is_empty()) {
                (false, false) => format!("{c}, {co}"),
                (false, true) => c.to_string(),
                (true, false) => co.to_string(),
                (true, true) => String::new(),
            }
        });
    sanitize_coarse_location(&raw)
}

fn sibling_photo_meta_candidates(file_path: &Path) -> [PathBuf; 2] {
    let appended = PathBuf::from(format!("{}.json", file_path.display()));
    [appended, file_path.with_extension("json")]
}

fn has_sibling_photo_meta_file(file_path: &Path) -> bool {
    sibling_photo_meta_candidates(file_path)
        .into_iter()
        .any(|candidate| candidate.is_file())
}

fn read_sibling_photo_meta(file_path: &Path) -> Option<LocalPhotoMeta> {
    for candidate in sibling_photo_meta_candidates(file_path) {
        if candidate.is_file()
            && let Ok(raw) = std::fs::read_to_string(&candidate)
            && let Ok(parsed) = serde_json::from_str::<LocalPhotoMeta>(&raw)
        {
            return Some(parsed);
        }
    }
    None
}

fn is_uuid_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return false;
    }
    for (idx, &b) in bytes[..36].iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if !matches!(b, b'-' | b'_' | b' ') {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    bytes.len() == 36 || matches!(bytes[36], b'_' | b'-' | b' ' | b'.')
}

fn is_camera_autoname(s: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "MVIMG", "DCIM", "DSCF", "DSCN", "PANO", "IMG", "DSC", "PXL", "VID", "MVI",
    ];
    let Some(prefix) = PREFIXES.iter().find(|p| {
        s.len() > p.len()
            && s.is_char_boundary(p.len())
            && s[..p.len()].eq_ignore_ascii_case(p)
    }) else {
        return false;
    };
    let rest = &s[prefix.len()..];
    let Some(&first) = rest.as_bytes().first() else {
        return false;
    };
    if first.is_ascii_digit() {
        return true;
    }
    if matches!(first, b'_' | b'-' | b' ' | b'.') {
        let after_sep = rest.trim_start_matches(['_', '-', ' ', '.']);
        let b = after_sep.as_bytes();
        if b.is_empty() || !b.iter().any(|c| c.is_ascii_digit()) {
            return false;
        }
        return b[0].is_ascii_digit()
            || (matches!(b[0], b'E' | b'e') && b.get(1).is_some_and(u8::is_ascii_digit));
    }
    false
}

/// Returns `true` when `stem` is an opaque machine-generated identifier (hex hash >= 16 chars,
/// UUID, camera auto-name such as `IMG_8668` / `DSC_0042` / `PXL_...` / `VID_...` / `DCIM_...`,
/// or pure digits) that should never be displayed as a photo caption on screen.
pub fn is_opaque_filename_stem(stem: &str) -> bool {
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.bytes().any(|b| b.is_ascii_digit())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b' '))
    {
        return true;
    }
    if trimmed.len() >= 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if is_uuid_prefix(trimmed) {
        return true;
    }
    is_camera_autoname(trimmed)
}

fn sanitize_loaded_caption(raw: String) -> String {
    if is_opaque_filename_stem(&raw) {
        String::new()
    } else {
        raw
    }
}

/// Local filesystem folder photo album provider.
#[derive(Debug, Clone)]
pub struct LocalFolderPhotoProvider {
    id: String,
    label: String,
    path: PathBuf,
    priority: u32,
}

impl LocalFolderPhotoProvider {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        path: PathBuf,
        priority: u32,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            path,
            priority,
        }
    }

    pub fn scan_sync(&self) -> Result<PhotoManifest, ScreensaverError> {
        if !self.path.exists() {
            return Err(ScreensaverError::InvalidSource(format!(
                "local folder does not exist: {}",
                self.path.display()
            )));
        }
        let folder_meta: HashMap<String, LocalPhotoMeta> = {
            let meta_path = self.path.join("metadata.json");
            std::fs::read_to_string(&meta_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<HashMap<String, LocalPhotoMeta>>(&raw).ok())
                .unwrap_or_default()
        };
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&self.path)
            .map_err(|e| ScreensaverError::Storage(format!("read folder {}: {e}", self.path.display())))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "jpg" | "jpeg" | "png" | "webp"
                            )
                        })
            })
            .collect();
        entries.sort();

        let mut assets = Vec::new();
        for file_path in entries {
            let meta = match std::fs::metadata(&file_path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.len() as usize > MAX_ASSET_BYTES || meta.len() == 0 {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file_path) else {
                continue;
            };
            let Ok((width, height)) = validate_image_dimensions(&bytes) else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let name = file_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("photo")
                .to_string();
            let raw_stem = file_path
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let has_sibling_meta = has_sibling_photo_meta_file(&file_path);
            let sibling_meta = read_sibling_photo_meta(&file_path);
            let json_meta = sibling_meta.as_ref().or_else(|| folder_meta.get(&name));
            let caption = json_meta
                .and_then(|m| m.caption.as_deref())
                .map(|c| sanitize_text(c, 240).trim().to_string())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| {
                    if has_sibling_meta || is_opaque_filename_stem(raw_stem) {
                        String::new()
                    } else {
                        sanitize_text(&raw_stem.replace(['_', '-'], " "), 240)
                            .trim()
                            .to_string()
                    }
                });
            let taken_at_epoch = json_meta
                .and_then(|m| m.taken_at_epoch)
                .filter(|&t| t > 0)
                .unwrap_or(mtime);
            let location_label = json_meta
                .map(|m| {
                    resolve_meta_location(
                        m.location.as_deref(),
                        m.location_label.as_deref(),
                        m.city.as_deref(),
                        m.country.as_deref(),
                    )
                })
                .unwrap_or_default();
            let people = json_meta
                .map(|m| sanitize_people_list(&m.people))
                .unwrap_or_default();
            let (focal_x, focal_y, focal_source) = match json_meta.and_then(|m| {
                let fx = m.focal_x.and_then(sanitize_focal_coord)?;
                let fy = m.focal_y.and_then(sanitize_focal_coord)?;
                let src = sanitize_focal_source(m.focal_source.as_deref())
                    .unwrap_or_else(|| FOCAL_SOURCE_SALIENCY.to_string());
                Some((fx, fy, src))
            }) {
                Some((fx, fy, src)) => (Some(fx), Some(fy), Some(src)),
                None => (None, None, None),
            };
            let guid = local_folder_photo_guid(&self.id, &name, meta.len());
            let csum_input = format!("{}:{}:{}", name, meta.len(), mtime);
            let checksum = sha256_hex(csum_input.as_bytes())[..32].to_string();
            assets.push(PhotoAsset {
                guid,
                checksum,
                caption,
                taken_at_epoch,
                width,
                height,
                media_type: "image".to_string(),
                location_label,
                derivative_id: None,
                local_path: Some(file_path),
                plugin_url: None,
                people,
                focal_x,
                focal_y,
                focal_source,
            });
        }

        Ok(PhotoManifest {
            album_id: self.id.clone(),
            album_name: self.label.clone(),
            cursor: None,
            resolved_shard_host: None,
            assets,
        })
    }
}

#[async_trait]
impl PhotoProvider for LocalFolderPhotoProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "local_folder"
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    async fn sync_manifest(
        &self,
        _cursor: Option<&str>,
    ) -> Result<PhotoManifest, ScreensaverError> {
        let clone = self.clone();
        tokio::task::spawn_blocking(move || clone.scan_sync())
            .await
            .map_err(|e| ScreensaverError::Storage(format!("scan task join: {e}")))?
    }

    async fn fetch_asset(
        &self,
        asset: &PhotoAsset,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError> {
        let Some(path) = asset.local_path.clone() else {
            return Err(ScreensaverError::InvalidSource(
                "local asset missing path".into(),
            ));
        };
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| ScreensaverError::Storage(format!("read {}: {e}", path.display())))?;
        if bytes.len() > max_bytes.min(MAX_ASSET_BYTES) {
            return Err(ScreensaverError::ImageRejected(
                "local image exceeds max byte limit".into(),
            ));
        }
        Ok(bytes)
    }
}

#[derive(Debug, Deserialize)]
struct PluginPhotoEntry {
    guid: String,
    #[serde(default)]
    checksum: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    taken_at_epoch: i64,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    url: String,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    location_label: Option<String>,
    #[serde(default)]
    city: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    people: Vec<String>,
    #[serde(default)]
    focal_x: Option<f32>,
    #[serde(default)]
    focal_y: Option<f32>,
    #[serde(default)]
    focal_source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PluginManifestResponse {
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    photos: Vec<PluginPhotoEntry>,
}

fn url_is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(is_loopback_host)
}

fn same_http_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

fn validate_plugin_url(url: &Url, allow_loopback: bool) -> Result<(), ScreensaverError> {
    if url.as_str().contains("${")
        || url.as_str().contains("$%7B")
        || url.as_str().contains("$%7b")
    {
        return Err(ScreensaverError::InvalidSource(
            "environment variable placeholders are forbidden in URLs".into(),
        ));
    }
    let policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpAndHttps,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: true,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: true,
    };
    crate::security::validate_parsed_ssrf_url(url, policy)
        .map_err(|e| ScreensaverError::InvalidSource(e.to_string()))
}

/// Open pluggable HTTP photo provider contract (`GET {endpoint}/v1/photos`).
pub struct HttpPluginPhotoProvider {
    id: String,
    label: String,
    endpoint: String,
    bearer_token: Option<String>,
    priority: u32,
    manifest_client: Client,
    asset_client: Client,
}

impl fmt::Debug for HttpPluginPhotoProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpPluginPhotoProvider")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("endpoint", &self.endpoint)
            .field(
                "has_bearer_token",
                &self.bearer_token.as_ref().is_some_and(|s| !s.is_empty()),
            )
            .field("priority", &self.priority)
            .finish()
    }
}

impl HttpPluginPhotoProvider {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        endpoint: impl Into<String>,
        bearer_token: Option<String>,
        priority: u32,
    ) -> Result<Self, ScreensaverError> {
        let ep = endpoint.into();
        if ep.contains("${") {
            return Err(ScreensaverError::InvalidSource(
                "environment variable placeholders are forbidden in URLs".into(),
            ));
        }
        let url = Url::parse(ep.trim())
            .map_err(|_| ScreensaverError::InvalidSource("invalid http plugin endpoint".into()))?;
        validate_plugin_url(&url, true)?;
        Ok(Self {
            id: id.into(),
            label: label.into(),
            endpoint: ep.trim().trim_end_matches('/').to_string(),
            bearer_token,
            priority,
            manifest_client: build_http_client(MANIFEST_TIMEOUT),
            asset_client: build_http_client(ASSET_TIMEOUT),
        })
    }

    fn resolve_bearer(&self) -> Result<Option<String>, ScreensaverError> {
        match self.bearer_token.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Ok(Some(resolve_secret_value(raw)?)),
            _ => Ok(None),
        }
    }
}

#[async_trait]
impl PhotoProvider for HttpPluginPhotoProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "http_plugin"
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    async fn sync_manifest(
        &self,
        cursor: Option<&str>,
    ) -> Result<PhotoManifest, ScreensaverError> {
        let url_str = format!("{}/v1/photos", self.endpoint);
        let mut url = Url::parse(&url_str)
            .map_err(|_| ScreensaverError::InvalidSource("invalid plugin manifest url".into()))?;
        if let Some(c) = cursor.filter(|s| !s.is_empty()) {
            url.query_pairs_mut().append_pair("cursor", c);
        }
        let mut req = self.manifest_client.get(url);
        if let Some(tok) = self.resolve_bearer()? {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ScreensaverError::Network(format!("plugin manifest request: {}", e.without_url())))?;
        if !resp.status().is_success() {
            return Err(ScreensaverError::Network(format!(
                "plugin manifest HTTP {}",
                resp.status().as_u16()
            )));
        }
        let bytes = read_response_limited(resp, MAX_MANIFEST_BYTES).await?;
        let parsed: PluginManifestResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ScreensaverError::Network(format!("parse plugin json: {e}")))?;

        let assets = parsed
            .photos
            .into_iter()
            .filter(|p| !p.guid.trim().is_empty() && !p.url.trim().is_empty())
            .map(|p| {
                let checksum = if p.checksum.trim().is_empty() {
                    sha256_hex(format!("{}:{}", p.guid, p.url).as_bytes())[..24].to_string()
                } else {
                    p.checksum
                };
                let location_label = resolve_meta_location(
                    p.location.as_deref(),
                    p.location_label.as_deref(),
                    p.city.as_deref(),
                    p.country.as_deref(),
                );
                let (focal_x, focal_y, focal_source) = match (
                    p.focal_x.and_then(sanitize_focal_coord),
                    p.focal_y.and_then(sanitize_focal_coord),
                ) {
                    (Some(fx), Some(fy)) => (
                        Some(fx),
                        Some(fy),
                        Some(
                            sanitize_focal_source(p.focal_source.as_deref())
                                .unwrap_or_else(|| FOCAL_SOURCE_MANUAL.to_string()),
                        ),
                    ),
                    _ => (None, None, None),
                };
                PhotoAsset {
                    guid: p.guid,
                    checksum,
                    caption: sanitize_text(&p.caption, 240).trim().to_string(),
                    taken_at_epoch: p.taken_at_epoch,
                    width: p.width,
                    height: p.height,
                    media_type: "image".to_string(),
                    location_label,
                    derivative_id: None,
                    local_path: None,
                    plugin_url: Some(p.url),
                    people: sanitize_people_list(&p.people),
                    focal_x,
                    focal_y,
                    focal_source,
                }
            })
            .collect();

        Ok(PhotoManifest {
            album_id: self.id.clone(),
            album_name: parsed
                .album_name
                .map(|s| sanitize_text(&s, 96).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.label.clone()),
            cursor: parsed.cursor,
            resolved_shard_host: None,
            assets,
        })
    }

    async fn fetch_asset(
        &self,
        asset: &PhotoAsset,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ScreensaverError> {
        let endpoint_url = Url::parse(&self.endpoint)
            .map_err(|_| ScreensaverError::InvalidSource("invalid plugin endpoint".into()))?;
        let endpoint_is_loopback = url_is_loopback(&endpoint_url);
        let raw_url = asset
            .plugin_url
            .as_deref()
            .ok_or_else(|| ScreensaverError::InvalidSource("plugin asset missing url".into()))?;
        if raw_url.contains("${") {
            return Err(ScreensaverError::InvalidSource(
                "environment variable placeholders are forbidden in URLs".into(),
            ));
        }
        let url = Url::parse(raw_url)
            .map_err(|_| ScreensaverError::InvalidSource("invalid plugin asset url".into()))?;
        validate_plugin_url(&url, endpoint_is_loopback)?;
        let same_origin = same_http_origin(&url, &endpoint_url);
        let mut req = self.asset_client.get(url);
        if same_origin && let Some(tok) = self.resolve_bearer()? {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ScreensaverError::Network(format!("plugin asset request: {}", e.without_url())))?;
        if !resp.status().is_success() {
            return Err(ScreensaverError::Network(format!(
                "plugin asset HTTP {}",
                resp.status().as_u16()
            )));
        }
        read_response_limited(resp, max_bytes.min(MAX_ASSET_BYTES)).await
    }
}

/// Programmatically render 2 synthetic demo albums (`demo-landscapes` 16:10 + `demo-portraits` 3:4)
/// as real JPEG files so Smart Diptych pairing and Ken Burns are verifiable without network.
pub fn create_demo_albums(cache_dir: &Path) -> Result<Vec<ScreensaverSourceConfig>, ScreensaverError> {
    let demo_root = cache_dir.join("demo");
    let landscapes_dir = demo_root.join("demo-landscapes");
    let portraits_dir = demo_root.join("demo-portraits");
    std::fs::create_dir_all(&landscapes_dir)
        .map_err(|e| ScreensaverError::Storage(format!("create demo landscapes dir: {e}")))?;
    std::fs::create_dir_all(&portraits_dir)
        .map_err(|e| ScreensaverError::Storage(format!("create demo portraits dir: {e}")))?;

    let landscape_specs: [(&str, [u8; 3], [u8; 3], [u8; 3], f32, f32, &str, i64); 4] = [
        ("Alpine_Golden_Hour.jpg", [25, 32, 68], [235, 148, 64], [18, 22, 34], 0.62, 0.38, "Zermatt, Switzerland", demo_epoch_years_ago(2)),
        ("Coastal_Twilight.jpg", [12, 24, 52], [44, 134, 152], [10, 20, 32], 0.35, 0.45, "Amalfi, Italy", demo_epoch_months_ago(8)),
        ("Starry_Desert_Dunes.jpg", [8, 10, 26], [62, 46, 84], [126, 86, 52], 0.50, 0.35, "Wadi Rum, Jordan", demo_epoch_months_ago(11)),
        ("Misty_Cedar_Ridge.jpg", [24, 48, 44], [116, 154, 142], [16, 32, 28], 0.42, 0.52, "Olympic Peninsula, USA", demo_epoch_months_ago(16)),
    ];

    let mut landscape_meta = serde_json::Map::new();
    for (idx, (filename, top, horizon, ground, fx, fy, loc, taken_at)) in landscape_specs.iter().enumerate() {
        let path = landscapes_dir.join(filename);
        if !path.exists() {
            write_synthetic_scene_jpeg(&path, 1280, 800, *top, *horizon, *ground, *fx, *fy, idx as u32)?;
        }
        if *filename == "Alpine_Golden_Hour.jpg" {
            set_demo_file_years_ago(&path, 2);
        }
        landscape_meta.insert(
            (*filename).to_string(),
            json!({
                "location": *loc,
                "taken_at_epoch": *taken_at,
            }),
        );
    }
    std::fs::write(
        landscapes_dir.join("metadata.json"),
        serde_json::to_vec_pretty(&landscape_meta)
            .map_err(|e| ScreensaverError::Storage(format!("serialize demo landscapes meta: {e}")))?,
    )
    .map_err(|e| ScreensaverError::Storage(format!("write demo landscapes meta: {e}")))?;

    let portrait_specs: [(&str, [u8; 3], [u8; 3], [u8; 3], f32, f32, &str, i64); 4] = [
        ("Botanical_Gold.jpg", [14, 20, 18], [52, 76, 58], [224, 176, 86], 0.50, 0.42, "Kyoto, Japan", demo_epoch_months_ago(14)),
        ("Terracotta_Portrait_Study.jpg", [38, 22, 20], [176, 94, 62], [232, 186, 142], 0.48, 0.36, "Lisbon, Portugal", demo_epoch_years_ago(4)),
        ("Rainy_Window_Bokeh.jpg", [14, 22, 38], [34, 58, 92], [236, 178, 78], 0.55, 0.48, "London, UK", demo_epoch_months_ago(6)),
        ("Midnight_Lantern.jpg", [6, 8, 16], [24, 28, 46], [246, 198, 96], 0.50, 0.44, "Taipei, Taiwan", demo_epoch_months_ago(19)),
    ];

    let mut portrait_meta = serde_json::Map::new();
    for (idx, (filename, top, mid, accent, fx, fy, loc, taken_at)) in portrait_specs.iter().enumerate() {
        let path = portraits_dir.join(filename);
        if !path.exists() {
            write_synthetic_scene_jpeg(&path, 900, 1200, *top, *mid, *accent, *fx, *fy, (idx + 10) as u32)?;
        }
        if *filename == "Terracotta_Portrait_Study.jpg" {
            set_demo_file_years_ago(&path, 4);
        }
        portrait_meta.insert(
            (*filename).to_string(),
            json!({
                "location": *loc,
                "taken_at_epoch": *taken_at,
            }),
        );
    }
    std::fs::write(
        portraits_dir.join("metadata.json"),
        serde_json::to_vec_pretty(&portrait_meta)
            .map_err(|e| ScreensaverError::Storage(format!("serialize demo portraits meta: {e}")))?,
    )
    .map_err(|e| ScreensaverError::Storage(format!("write demo portraits meta: {e}")))?;

    Ok(vec![
        ScreensaverSourceConfig::LocalFolder {
            id: "demo-landscapes".to_string(),
            label: "Landscapes".to_string(),
            path: landscapes_dir,
            enabled: true,
            priority: 10,
        },
        ScreensaverSourceConfig::LocalFolder {
            id: "demo-portraits".to_string(),
            label: "Portraits".to_string(),
            path: portraits_dir,
            enabled: true,
            priority: 20,
        },
    ])
}

#[allow(clippy::too_many_arguments)]
fn write_synthetic_scene_jpeg(
    path: &Path,
    width: u32,
    height: u32,
    top: [u8; 3],
    mid: [u8; 3],
    accent: [u8; 3],
    focal_x: f32,
    focal_y: f32,
    variant: u32,
) -> Result<(), ScreensaverError> {
    let mut img = RgbImage::new(width, height);
    let wf = width as f32;
    let hf = height as f32;
    let cx = focal_x * wf;
    let cy = focal_y * hf;
    let sun_r = wf.min(hf) * 0.14;

    for y in 0..height {
        let ny = y as f32 / hf;
        let ridge = 0.58 + 0.08 * ((y as f32 * 0.01) + variant as f32).sin();
        for x in 0..width {
            let nx = x as f32 / wf;
            let wave = 0.58 + 0.09 * (nx * 6.5 + variant as f32 * 1.1).sin()
                + 0.04 * (nx * 14.0).cos();
            let mut rgb = if ny < wave {
                let t = (ny / wave).clamp(0.0, 1.0);
                [
                    lerp_u8(top[0], mid[0], t),
                    lerp_u8(top[1], mid[1], t),
                    lerp_u8(top[2], mid[2], t),
                ]
            } else {
                let t = ((ny - wave) / (1.0 - wave).max(0.01)).clamp(0.0, 1.0);
                [
                    lerp_u8(mid[0], accent[0], t * 0.65),
                    lerp_u8(mid[1], accent[1], t * 0.65),
                    lerp_u8(mid[2], accent[2], t * 0.65),
                ]
            };

            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < sun_r * 1.9 {
                let glow = (1.0 - dist / (sun_r * 1.9)).powf(2.0);
                let core = if dist < sun_r * 0.65 { 0.85 } else { glow * 0.55 };
                rgb[0] = lerp_u8(rgb[0], accent[0].max(220), core);
                rgb[1] = lerp_u8(rgb[1], accent[1].max(180), core);
                rgb[2] = lerp_u8(rgb[2], accent[2].max(95), core);
            }

            if ny > ridge && variant % 2 == 1 {
                let shade = 0.72;
                rgb[0] = (f32::from(rgb[0]) * shade) as u8;
                rgb[1] = (f32::from(rgb[1]) * shade) as u8;
                rgb[2] = (f32::from(rgb[2]) * shade) as u8;
            }
            img.put_pixel(x, y, Rgb(rgb));
        }
    }

    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 85)
        .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|e| ScreensaverError::Storage(format!("encode demo jpeg: {e}")))?;
    std::fs::write(path, bytes)
        .map_err(|e| ScreensaverError::Storage(format!("write demo jpeg {}: {e}", path.display())))?;
    Ok(())
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn today_ymd() -> (i32, u32, u32) {
    let today = Local::now().date_naive();
    (today.year(), today.month(), today.day())
}

fn tomorrow_ymd() -> (i32, u32, u32) {
    let today = Local::now().date_naive();
    let tomorrow = today.succ_opt().unwrap_or(today);
    (tomorrow.year(), tomorrow.month(), tomorrow.day())
}

fn demo_epoch_years_ago(years_ago: i32) -> i64 {
    let today = Local::now().date_naive();
    let target_year = today.year() - years_ago;
    let Some(date) = NaiveDate::from_ymd_opt(target_year, today.month(), today.day())
        .or_else(|| NaiveDate::from_ymd_opt(target_year, 2, 28))
    else {
        return 0;
    };
    date.and_hms_opt(12, 0, 0)
        .map(|naive_dt| Utc.from_utc_datetime(&naive_dt).timestamp())
        .unwrap_or(0)
}

fn demo_epoch_months_ago(months_ago: u32) -> i64 {
    let today = Local::now().date_naive();
    let total_months = today.year() * 12 + (today.month() as i32 - 1) - (months_ago as i32);
    let target_year = total_months.div_euclid(12);
    let target_month = (total_months.rem_euclid(12) + 1) as u32;
    // Shift day away from today.day() so regular demo photos never accidentally trigger On This Day.
    let target_day = ((today.day() + 11) % 27) + 1;
    let Some(date) = NaiveDate::from_ymd_opt(target_year, target_month, target_day)
        .or_else(|| NaiveDate::from_ymd_opt(target_year, target_month, 15))
    else {
        return 0;
    };
    date.and_hms_opt(12, 0, 0)
        .map(|naive_dt| Utc.from_utc_datetime(&naive_dt).timestamp())
        .unwrap_or(0)
}

fn set_demo_file_years_ago(path: &Path, years_ago: i32) {
    let ts = demo_epoch_years_ago(years_ago);
    let Ok(secs) = u64::try_from(ts) else {
        return;
    };
    let target_time = UNIX_EPOCH + Duration::from_secs(secs);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(target_time);
    }
}

/// Compute how many years ago a photo was taken if its UTC date matches `ref_ymd` (`(year, month, day)`)
/// from a prior year, including Feb 29 -> Feb 28 fallback in non-leap years.
pub fn compute_on_this_day_years_ago(taken_at_epoch: i64, ref_ymd: (i32, u32, u32)) -> Option<u32> {
    if taken_at_epoch <= 0 {
        return None;
    }
    let photo_date = DateTime::from_timestamp(taken_at_epoch, 0)?.date_naive();
    let (py, pm, pd) = (photo_date.year(), photo_date.month(), photo_date.day());
    let (ry, rm, rd) = ref_ymd;
    if py >= ry {
        return None;
    }
    let exact_match = (pm, pd) == (rm, rd);
    let leap_day_fallback = (pm, pd) == (2, 29) && (rm, rd) == (2, 28) && !is_leap_year(ry);
    if exact_match || leap_day_fallback {
        u32::try_from(ry - py).ok()
    } else {
        None
    }
}

/// Format an "On This Day" memory badge string for display on the slide overlay.
pub fn format_memory_badge(years_ago: Option<u32>) -> String {
    match years_ago {
        Some(1) => "1 year ago today".to_string(),
        Some(n) if n > 1 => format!("{n} years ago today"),
        _ => String::new(),
    }
}

fn looks_like_raw_coordinates(s: &str) -> bool {
    let parts: Vec<&str> = s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() == 2
        && parts.iter().all(|p| {
            let core = p.trim_end_matches(|c: char| {
                matches!(c, '°' | 'n' | 'N' | 's' | 'S' | 'e' | 'E' | 'w' | 'W')
            });
            !core.is_empty() && core.parse::<f64>().is_ok()
        })
    {
        return true;
    }
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    has_digit
        && (s.contains('°') || s.contains('.'))
        && s.chars().all(|c| {
            c.is_ascii_digit()
                || matches!(
                    c,
                    '.' | ','
                        | '+'
                        | '-'
                        | '°'
                        | '\''
                        | '"'
                        | ' '
                        | '\t'
                        | 'N'
                        | 'S'
                        | 'E'
                        | 'W'
                        | 'n'
                        | 's'
                        | 'e'
                        | 'w'
                )
        })
}

/// Sanitize a coarse location label (e.g., `"Zermatt, Switzerland"`), trimming, stripping control
/// characters, capping at 48 characters, and rejecting raw GPS coordinate strings.
pub fn sanitize_coarse_location(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = stripped.trim();
    if trimmed.is_empty() || looks_like_raw_coordinates(trimmed) {
        return String::new();
    }
    let clean = sanitize_text(trimmed, 48).trim().to_string();
    if clean.chars().count() > 48 {
        let mut s: String = clean.chars().take(47).collect();
        s.push('…');
        s
    } else {
        clean
    }
}

fn sanitize_person_name(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|c| !is_invisible_or_ctrl(*c)).collect();
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let clean = sanitize_text(trimmed, 48).trim().to_string();
    if clean.chars().count() > 48 {
        let mut s: String = clean.chars().take(47).collect();
        s.push('…');
        s
    } else {
        clean
    }
}

fn is_invisible_or_ctrl(c: char) -> bool {
    c.is_control()
}

fn sanitize_people_list(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw {
        let clean = sanitize_person_name(entry);
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
        }
    }
    out
}

/// Format the subtle bottom-right screensaver subtitle whisper:
/// `"City, Country · Mon YYYY"`, `"City, Country · Album"`, `"Mon YYYY · Album"`, or whichever
/// single non-empty field is available.
pub fn format_slide_subtitle(location_label: &str, taken_at_epoch: i64, album_label: &str) -> String {
    let loc = sanitize_coarse_location(location_label);
    let mon_yr = if taken_at_epoch > 0 {
        DateTime::from_timestamp(taken_at_epoch, 0)
            .map(|dt| dt.format("%b %Y").to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let album = sanitize_text(album_label, 48).trim().to_string();

    match (!loc.is_empty(), !mon_yr.is_empty(), !album.is_empty()) {
        (true, true, _) => format!("{loc} · {mon_yr}"),
        (true, false, true) => format!("{loc} · {album}"),
        (false, true, true) => format!("{mon_yr} · {album}"),
        (true, false, false) => loc,
        (false, true, false) => mon_yr,
        (false, false, true) => album,
        (false, false, false) => String::new(),
    }
}

/// Non-repeating Ken Burns pan/zoom trajectory biased toward the photo's focal point.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KenBurnsMotion {
    pub start_scale: f32,
    pub end_scale: f32,
    pub start_x: f32,
    pub end_x: f32,
    pub start_y: f32,
    pub end_y: f32,
    pub preset_index: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlidePhoto {
    pub album_id: String,
    pub album_label: String,
    pub guid: String,
    pub caption: String,
    pub taken_at_epoch: i64,
    pub width: u32,
    pub height: u32,
    pub focal_x: f32,
    pub focal_y: f32,
    #[serde(default = "default_focal_source")]
    pub focal_source: String,
    pub asset_path: PathBuf,
    pub motion: KenBurnsMotion,
    #[serde(default)]
    pub memory_badge: String,
    #[serde(default)]
    pub location_label: String,
    #[serde(default)]
    pub people: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlidePresentation {
    pub layout: String,
    pub primary: SlidePhoto,
    pub secondary: Option<SlidePhoto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FocalCoverageSummary {
    pub total: usize,
    pub vision_face: usize,
    pub vision_attention: usize,
    pub vision_default: usize,
    pub manual: usize,
    pub saliency: usize,
    pub default: usize,
}

#[derive(Debug, Clone)]
pub struct ScheduledPhotoCandidate {
    pub album_id: String,
    pub album_label: String,
    pub guid: String,
    pub caption: String,
    pub taken_at_epoch: i64,
    pub width: u32,
    pub height: u32,
    pub focal_x: f32,
    pub focal_y: f32,
    pub focal_source: String,
    pub asset_path: PathBuf,
    pub years_ago: Option<u32>,
    pub location_label: String,
    pub people: Vec<String>,
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn from_entropy() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        let uuid_bits = Uuid::new_v4().as_u128();
        let seed = nanos ^ (uuid_bits as u64) ^ ((uuid_bits >> 64) as u64);
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() % (upper as u64)) as usize
        }
    }
}

/// Anti-pattern photo scheduler:
/// - "On This Day" priority round weaving (starts each round with a matching anniversary memory
///   and weaves memories every ~3rd slide without trapping playback in a small loop).
/// - Non-repetitive Fisher-Yates shuffle bag with cycle-boundary anti-repeat (`min(3, n/2)`).
/// - Multi-album `"alternate"` mode preventing >2 consecutive items from the same album.
/// - Orientation-aware Smart Diptych pairing (landscape screen pairs portrait photos; portrait
///   screen keeps portrait/square full-bleed and pairs landscapes only in `diptych` style).
/// - Non-repeating Ken Burns motion presets biased toward focal saliency.
const MAX_HISTORY_SLIDES: usize = 50;

pub struct PhotoScheduler {
    rng: SplitMix64,
    pool: Vec<ScheduledPhotoCandidate>,
    album_mix: String,
    on_this_day_priority: bool,
    ref_ymd_override: Option<(i32, u32, u32)>,
    queue: VecDeque<usize>,
    prev_tail_guids: Vec<String>,
    recent_albums: VecDeque<String>,
    last_motion_preset: Option<usize>,
    history: Vec<SlidePresentation>,
    history_index: Option<usize>,
    upcoming: Option<(bool, String, SlidePresentation)>,
}

impl Default for PhotoScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl PhotoScheduler {
    pub fn new() -> Self {
        Self::with_rng(SplitMix64::from_entropy())
    }

    pub fn with_seed(seed: u64) -> Self {
        Self::with_rng(SplitMix64(seed | 1))
    }

    fn with_rng(rng: SplitMix64) -> Self {
        Self {
            rng,
            pool: Vec::new(),
            album_mix: "alternate".to_string(),
            on_this_day_priority: true,
            ref_ymd_override: None,
            queue: VecDeque::new(),
            prev_tail_guids: Vec::new(),
            recent_albums: VecDeque::new(),
            last_motion_preset: None,
            history: Vec::new(),
            history_index: None,
            upcoming: None,
        }
    }

    pub fn pool_len(&self) -> usize {
        self.pool.len()
    }

    pub fn on_this_day_count(&self) -> usize {
        if !self.on_this_day_priority {
            return 0;
        }
        self.pool.iter().filter(|p| p.years_ago.is_some()).count()
    }

    pub fn current_presentation(&self) -> Option<&SlidePresentation> {
        self.history_index.and_then(|idx| self.history.get(idx))
    }

    pub fn rebuild(
        &mut self,
        photos: Vec<ScheduledPhotoCandidate>,
        selected_albums: &[String],
        hidden_guids: &HashSet<String>,
        album_mix: &str,
    ) {
        self.rebuild_with_options(
            photos,
            selected_albums,
            hidden_guids,
            album_mix,
            self.on_this_day_priority,
            self.ref_ymd_override,
        );
    }

    pub fn rebuild_with_options(
        &mut self,
        photos: Vec<ScheduledPhotoCandidate>,
        selected_albums: &[String],
        hidden_guids: &HashSet<String>,
        album_mix: &str,
        on_this_day_priority: bool,
        ref_ymd: Option<(i32, u32, u32)>,
    ) {
        self.upcoming = None;
        let preserved_current = self.current_presentation().cloned();
        let selected_set: HashSet<&str> = selected_albums.iter().map(String::as_str).collect();
        let target_ymd = ref_ymd.unwrap_or_else(today_ymd);
        self.on_this_day_priority = on_this_day_priority;
        self.ref_ymd_override = ref_ymd;
        self.pool = photos
            .into_iter()
            .filter(|p| {
                !hidden_guids.contains(&p.guid)
                    && (selected_set.is_empty() || selected_set.contains(p.album_id.as_str()))
            })
            .map(|mut p| {
                p.years_ago = if on_this_day_priority {
                    compute_on_this_day_years_ago(p.taken_at_epoch, target_ymd)
                } else {
                    None
                };
                p
            })
            .collect();
        self.album_mix = if album_mix.eq_ignore_ascii_case("shuffle") {
            "shuffle".to_string()
        } else {
            "alternate".to_string()
        };
        self.queue.clear();
        self.prev_tail_guids.clear();
        self.recent_albums.clear();
        self.history.clear();
        self.history_index = None;
        if let Some(mut cur) = preserved_current
            && let Some((primary_years_ago, primary_fx, primary_fy, primary_fsrc)) = self
                .pool
                .iter()
                .find(|p| p.guid == cur.primary.guid)
                .map(|p| (p.years_ago, p.focal_x, p.focal_y, p.focal_source.clone()))
        {
            let secondary_info = match cur.secondary.as_ref() {
                Some(sec) => self
                    .pool
                    .iter()
                    .find(|p| p.guid == sec.guid)
                    .map(|p| Some((p.years_ago, p.focal_x, p.focal_y, p.focal_source.clone()))),
                None => Some(None),
            };
            if let Some(sec_opt) = secondary_info {
                if let (Some(sec), Some((sec_years_ago, sec_fx, sec_fy, sec_fsrc))) =
                    (cur.secondary.as_mut(), sec_opt)
                {
                    sec.memory_badge = if self.on_this_day_priority {
                        format_memory_badge(sec_years_ago)
                    } else {
                        String::new()
                    };
                    let sec_shifted = (sec.focal_x - sec_fx).abs() > 1e-3
                        || (sec.focal_y - sec_fy).abs() > 1e-3;
                    sec.focal_x = sec_fx;
                    sec.focal_y = sec_fy;
                    sec.focal_source = sec_fsrc;
                    if sec_shifted {
                        sec.motion = self.next_ken_burns_motion(sec.focal_x, sec.focal_y);
                    }
                }
                cur.primary.memory_badge = if self.on_this_day_priority {
                    format_memory_badge(primary_years_ago)
                } else {
                    String::new()
                };
                let primary_shifted = (cur.primary.focal_x - primary_fx).abs() > 1e-3
                    || (cur.primary.focal_y - primary_fy).abs() > 1e-3;
                cur.primary.focal_x = primary_fx;
                cur.primary.focal_y = primary_fy;
                cur.primary.focal_source = primary_fsrc;
                if primary_shifted {
                    cur.primary.motion =
                        self.next_ken_burns_motion(cur.primary.focal_x, cur.primary.focal_y);
                }
                self.history.push(cur);
                self.history_index = Some(0);
            }
        }
    }

    fn shuffle_bag(rng: &mut SplitMix64, bag: &mut [usize]) {
        for i in (1..bag.len()).rev() {
            let j = rng.gen_range(i + 1);
            bag.swap(i, j);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_next_from_bag(
        rng: &mut SplitMix64,
        pool: &[ScheduledPhotoCandidate],
        bag: &mut Vec<usize>,
        pos: usize,
        boundary_k: usize,
        prev_tail_guids: &[String],
        alternate_mode: bool,
        a1: Option<&str>,
        a2: Option<&str>,
    ) -> usize {
        let mut rem_counts: HashMap<&str, usize> = HashMap::new();
        for &idx in bag.iter() {
            *rem_counts.entry(pool[idx].album_id.as_str()).or_insert(0) += 1;
        }
        let total_rem = bag.len();

        let boundary_filtered: Vec<usize> = if pos < boundary_k && !prev_tail_guids.is_empty() {
            let filtered: Vec<usize> = bag
                .iter()
                .copied()
                .filter(|&idx| !prev_tail_guids.contains(&pool[idx].guid))
                .collect();
            if filtered.is_empty() {
                bag.clone()
            } else {
                filtered
            }
        } else {
            bag.clone()
        };

        let streak_blocked_album = match (a1, a2) {
            (Some(x), Some(y)) if x == y => Some(x),
            _ => None,
        };

        let non_streak: Vec<usize> = if alternate_mode {
            let filtered: Vec<usize> = boundary_filtered
                .iter()
                .copied()
                .filter(|&idx| Some(pool[idx].album_id.as_str()) != streak_blocked_album)
                .collect();
            if filtered.is_empty() {
                boundary_filtered
            } else {
                filtered
            }
        } else {
            boundary_filtered
        };

        let chosen_idx = if alternate_mode {
            let forced_album = rem_counts
                .iter()
                .filter(|(alb, _)| Some(**alb) != streak_blocked_album)
                .find(|(_, cnt)| {
                    let others = total_rem.saturating_sub(**cnt);
                    **cnt > 2 * others
                })
                .map(|(alb, _)| *alb);

            let pool_for_pick: Vec<usize> = if let Some(forced) = forced_album {
                let v: Vec<usize> = non_streak
                    .iter()
                    .copied()
                    .filter(|&idx| pool[idx].album_id == forced)
                    .collect();
                if v.is_empty() { non_streak } else { v }
            } else if let Some(prev_alb) = a1 {
                let diff_alb: Vec<usize> = non_streak
                    .iter()
                    .copied()
                    .filter(|&idx| pool[idx].album_id != prev_alb)
                    .collect();
                if diff_alb.is_empty() {
                    non_streak
                } else {
                    diff_alb
                }
            } else {
                non_streak
            };

            let pick_pos = rng.gen_range(pool_for_pick.len());
            pool_for_pick[pick_pos]
        } else {
            let pick_pos = rng.gen_range(non_streak.len());
            non_streak[pick_pos]
        };

        if let Some(pos_in_bag) = bag.iter().position(|&x| x == chosen_idx) {
            bag.remove(pos_in_bag);
        }
        chosen_idx
    }

    fn refill_queue(&mut self) {
        let n = self.pool.len();
        if n == 0 {
            return;
        }
        let boundary_k = 3usize.min(n / 2);
        let distinct_albums: HashSet<&str> =
            self.pool.iter().map(|p| p.album_id.as_str()).collect();
        let multi_album = distinct_albums.len() >= 2;
        let alternate_mode = multi_album && self.album_mix == "alternate";

        let mut otd_bag: Vec<usize> = Vec::new();
        let mut reg_bag: Vec<usize> = Vec::new();
        if self.on_this_day_priority {
            for (idx, cand) in self.pool.iter().enumerate() {
                if cand.years_ago.is_some() {
                    otd_bag.push(idx);
                } else {
                    reg_bag.push(idx);
                }
            }
        } else {
            reg_bag = (0..n).collect();
        }
        let weave_otd = self.on_this_day_priority && !otd_bag.is_empty() && !reg_bag.is_empty();
        if weave_otd {
            Self::shuffle_bag(&mut self.rng, &mut otd_bag);
            Self::shuffle_bag(&mut self.rng, &mut reg_bag);
        } else {
            otd_bag.append(&mut reg_bag);
            Self::shuffle_bag(&mut self.rng, &mut otd_bag);
        }

        let mut ordered = Vec::with_capacity(n);
        let mut a1: Option<String> = self.recent_albums.back().cloned();
        let mut a2: Option<String> = if self.recent_albums.len() >= 2 {
            self.recent_albums.get(self.recent_albums.len() - 2).cloned()
        } else {
            None
        };

        for pos in 0..n {
            let chosen_idx = if weave_otd {
                let use_otd = !otd_bag.is_empty() && (pos % 3 == 0 || reg_bag.is_empty());
                let target_bag = if use_otd { &mut otd_bag } else { &mut reg_bag };
                Self::pick_next_from_bag(
                    &mut self.rng,
                    &self.pool,
                    target_bag,
                    pos,
                    boundary_k,
                    &self.prev_tail_guids,
                    alternate_mode,
                    a1.as_deref(),
                    a2.as_deref(),
                )
            } else {
                Self::pick_next_from_bag(
                    &mut self.rng,
                    &self.pool,
                    &mut otd_bag,
                    pos,
                    boundary_k,
                    &self.prev_tail_guids,
                    alternate_mode,
                    a1.as_deref(),
                    a2.as_deref(),
                )
            };

            let alb = self.pool[chosen_idx].album_id.clone();
            a2 = a1;
            a1 = Some(alb.clone());
            self.recent_albums.push_back(alb);
            while self.recent_albums.len() > 4 {
                self.recent_albums.pop_front();
            }
            ordered.push(chosen_idx);
        }

        self.prev_tail_guids = ordered
            .iter()
            .rev()
            .take(boundary_k)
            .map(|&idx| self.pool[idx].guid.clone())
            .collect();
        self.queue.extend(ordered);
    }

    fn peek_next_index(&mut self, portrait_screen: bool, style: &str) -> Option<usize> {
        if self.pool.is_empty() {
            return None;
        }
        if self.queue.is_empty() {
            self.refill_queue();
        }
        // In portrait mode (when not forced into diptych), prefer pulling a portrait/square photo
        // near the head of the queue so portrait displays stay naturally full-bleed.
        if portrait_screen && style != "diptych" && self.queue.len() > 1 {
            if let Some(front_idx) = self.queue.front().copied()
                && is_landscape_candidate(&self.pool[front_idx])
            {
                let front_is_otd = self.pool[front_idx].years_ago.is_some();
                let look_limit = self.queue.len().min(4);
                if front_is_otd {
                    if let Some(pos) = (1..look_limit).find(|&i| {
                        let c = &self.pool[self.queue[i]];
                        c.years_ago.is_some() && !is_landscape_candidate(c)
                    }) {
                        return self.queue.get(pos).copied();
                    }
                } else if let Some(pos) =
                    (1..look_limit).find(|&i| !is_landscape_candidate(&self.pool[self.queue[i]]))
                {
                    return self.queue.get(pos).copied();
                }
            }
        }
        self.queue.front().copied()
    }

    fn diptych_partner(
        &self,
        primary: &ScheduledPhotoCandidate,
        want_portrait: bool,
        want_landscape: bool,
    ) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        let mut best: Option<(usize, u8, u8, i64)> = None;
        for (q_pos, &cand_idx) in self.queue.iter().enumerate() {
            let cand = &self.pool[cand_idx];
            if cand.guid == primary.guid {
                continue;
            }
            if want_portrait && !is_portrait_candidate(cand) {
                continue;
            }
            if want_landscape && !is_landscape_candidate(cand) {
                continue;
            }
            let otd_rank: u8 = if primary.years_ago.is_some() {
                if cand.years_ago.is_some() { 0 } else { 1 }
            } else {
                0
            };
            let same_album_rank = if cand.album_id == primary.album_id { 0 } else { 1 };
            let date_diff = (cand.taken_at_epoch - primary.taken_at_epoch).abs();
            let replace = match best {
                None => true,
                Some((_, b_otd, b_alb, b_diff)) => {
                    (otd_rank, same_album_rank, date_diff) < (b_otd, b_alb, b_diff)
                }
            };
            if replace {
                best = Some((q_pos, otd_rank, same_album_rank, date_diff));
            }
        }
        best.map(|(pos, _, _, _)| self.queue[pos])
    }

    fn compute_ken_burns_motion(
        rng: &mut SplitMix64,
        last_motion_preset: &mut Option<usize>,
        focal_x: f32,
        focal_y: f32,
    ) -> KenBurnsMotion {
        const NUM_PRESETS: usize = 6;
        let mut idx = rng.gen_range(NUM_PRESETS);
        if Some(idx) == *last_motion_preset {
            idx = (idx + 1 + rng.gen_range(NUM_PRESETS - 1)) % NUM_PRESETS;
        }
        *last_motion_preset = Some(idx);

        let fx = focal_x.clamp(0.15, 0.85);
        let fy = focal_y.clamp(0.15, 0.85);
        let ox = (0.5 + (0.5 - fx) * 0.45).clamp(0.2, 0.8);
        let oy = (0.5 + (0.5 - fy) * 0.45).clamp(0.2, 0.8);

        match idx {
            0 => KenBurnsMotion {
                start_scale: 1.0,
                end_scale: 1.12,
                start_x: 0.5,
                end_x: fx,
                start_y: 0.5,
                end_y: fy,
                preset_index: 0,
            },
            1 => KenBurnsMotion {
                start_scale: 1.12,
                end_scale: 1.0,
                start_x: fx,
                end_x: 0.5,
                start_y: fy,
                end_y: 0.5,
                preset_index: 1,
            },
            2 => KenBurnsMotion {
                start_scale: 1.04,
                end_scale: 1.11,
                start_x: (ox - 0.08).clamp(0.15, 0.85),
                end_x: fx,
                start_y: (oy - 0.05).clamp(0.15, 0.85),
                end_y: fy,
                preset_index: 2,
            },
            3 => KenBurnsMotion {
                start_scale: 1.05,
                end_scale: 1.12,
                start_x: (ox + 0.08).clamp(0.15, 0.85),
                end_x: fx,
                start_y: (oy + 0.05).clamp(0.15, 0.85),
                end_y: fy,
                preset_index: 3,
            },
            4 => KenBurnsMotion {
                start_scale: 1.10,
                end_scale: 1.02,
                start_x: fx,
                end_x: (ox + 0.06).clamp(0.15, 0.85),
                start_y: fy,
                end_y: (oy - 0.04).clamp(0.15, 0.85),
                preset_index: 4,
            },
            _ => KenBurnsMotion {
                start_scale: 1.02,
                end_scale: 1.10,
                start_x: (ox - 0.06).clamp(0.15, 0.85),
                end_x: fx,
                start_y: (oy + 0.06).clamp(0.15, 0.85),
                end_y: fy,
                preset_index: 5,
            },
        }
    }

    fn next_ken_burns_motion(&mut self, focal_x: f32, focal_y: f32) -> KenBurnsMotion {
        Self::compute_ken_burns_motion(
            &mut self.rng,
            &mut self.last_motion_preset,
            focal_x,
            focal_y,
        )
    }

    fn to_slide_photo(&mut self, cand: &ScheduledPhotoCandidate) -> SlidePhoto {
        let motion = self.next_ken_burns_motion(cand.focal_x, cand.focal_y);
        let memory_badge = if self.on_this_day_priority {
            format_memory_badge(cand.years_ago)
        } else {
            String::new()
        };
        SlidePhoto {
            album_id: cand.album_id.clone(),
            album_label: cand.album_label.clone(),
            guid: cand.guid.clone(),
            caption: cand.caption.clone(),
            taken_at_epoch: cand.taken_at_epoch,
            width: cand.width,
            height: cand.height,
            focal_x: cand.focal_x,
            focal_y: cand.focal_y,
            focal_source: cand.focal_source.clone(),
            asset_path: cand.asset_path.clone(),
            motion,
            memory_badge,
            location_label: cand.location_label.clone(),
            people: cand.people.clone(),
        }
    }

    fn build_presentation_from_primary(
        &mut self,
        primary_cand: ScheduledPhotoCandidate,
        portrait_screen: bool,
        norm_style: &str,
    ) -> SlidePresentation {
        let secondary_cand = if !portrait_screen {
            if norm_style == "diptych" {
                let want_p = is_portrait_candidate(&primary_cand);
                self.diptych_partner(&primary_cand, want_p, false)
                    .or_else(|| self.diptych_partner(&primary_cand, false, false))
                    .map(|i| self.pool[i].clone())
            } else if norm_style == "memories" && is_portrait_candidate(&primary_cand) {
                self.diptych_partner(&primary_cand, true, false)
                    .map(|i| self.pool[i].clone())
            } else {
                None
            }
        } else if norm_style == "diptych" && is_landscape_candidate(&primary_cand) {
            self.diptych_partner(&primary_cand, false, true)
                .map(|i| self.pool[i].clone())
        } else {
            None
        };

        let primary = self.to_slide_photo(&primary_cand);
        let secondary = secondary_cand.as_ref().map(|c| self.to_slide_photo(c));
        let layout = if secondary.is_some() {
            "diptych".to_string()
        } else {
            "single".to_string()
        };
        SlidePresentation { layout, primary, secondary }
    }

    fn commit_presentation(&mut self, pres: SlidePresentation) -> SlidePresentation {
        // Reserve the actual photos only on commit. Discarding lookahead on rotation,
        // style change or stop must never skip either half of a pair in the shuffle bag.
        for photo in std::iter::once(&pres.primary).chain(pres.secondary.as_ref()) {
            if let Some(pos) = self.queue.iter().position(|&i| {
                self.pool[i].album_id == photo.album_id && self.pool[i].guid == photo.guid
            }) {
                self.queue.remove(pos);
            }
        }
        self.history.push(pres.clone());
        if self.history.len() > MAX_HISTORY_SLIDES {
            self.history.remove(0);
        }
        self.history_index = Some(self.history.len() - 1);
        pres
    }

    fn draw_presentation(&mut self, portrait: bool, style: &str) -> Option<SlidePresentation> {
        let idx = self.peek_next_index(portrait, style)?;
        Some(self.build_presentation_from_primary(self.pool[idx].clone(), portrait, style))
    }

    pub fn peek_prev_presentation(&self) -> Option<SlidePresentation> {
        self.history_index
            .filter(|&i| i > 0)
            .and_then(|i| self.history.get(i - 1).cloned())
    }

    pub fn ensure_next_presentation(
        &mut self,
        portrait_screen: bool,
        default_style: &str,
    ) -> Option<SlidePresentation> {
        let style = default_style.trim().to_ascii_lowercase();
        if self.upcoming.as_ref().is_some_and(|(portrait, st, _)| {
            *portrait != portrait_screen || *st != style
        }) {
            self.upcoming = None;
        }
        if let Some(next) = self.history_index.and_then(|i| self.history.get(i + 1)) {
            return Some(next.clone());
        }
        if self.upcoming.is_none() {
            let pres = self.draw_presentation(portrait_screen, &style)?;
            self.upcoming = Some((portrait_screen, style, pres));
        }
        self.upcoming.as_ref().map(|(_, _, pres)| pres.clone())
    }

    pub fn next_presentation(
        &mut self,
        portrait_screen: bool,
        style: &str,
    ) -> Option<SlidePresentation> {
        if let Some(pos) = self.history_index
            && pos + 1 < self.history.len()
        {
            self.history_index = Some(pos + 1);
            return self.history.get(pos + 1).cloned();
        }
        let style = style.trim().to_ascii_lowercase();
        let next = match self.upcoming.take() {
            Some((portrait, st, pres)) if portrait == portrait_screen && st == style => pres,
            _ => self.draw_presentation(portrait_screen, &style)?,
        };
        Some(self.commit_presentation(next))
    }

    pub fn present_guid(
        &mut self,
        guid: &str,
        portrait_screen: bool,
        style: &str,
    ) -> Option<SlidePresentation> {
        let Some(primary_idx) = self.pool.iter().position(|c| c.guid == guid) else {
            return self.next_presentation(portrait_screen, style);
        };
        self.upcoming = None;
        let primary_cand = self.pool[primary_idx].clone();
        let norm_style = style.trim().to_ascii_lowercase();
        let pres = self.build_presentation_from_primary(primary_cand, portrait_screen, &norm_style);
        Some(self.commit_presentation(pres))
    }

    pub fn prev_presentation(&mut self) -> Option<SlidePresentation> {
        let pos = self.history_index?;
        if pos == 0 {
            return self.history.first().cloned();
        }
        self.history_index = Some(pos - 1);
        self.history.get(pos - 1).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_cached_photo(
        &mut self,
        album_id: &str,
        guid: &str,
        asset_path: &Path,
        width: u32,
        height: u32,
        focal_x: f32,
        focal_y: f32,
        focal_source: &str,
    ) {
        if self.upcoming.as_ref().is_some_and(|(_, _, pres)| {
            std::iter::once(&pres.primary).chain(pres.secondary.as_ref())
                .any(|p| p.album_id == album_id && p.guid == guid)
        }) {
            self.upcoming = None;
        }
        for cand in &mut self.pool {
            if cand.album_id == album_id && cand.guid == guid {
                cand.asset_path = asset_path.to_path_buf();
                cand.width = width;
                cand.height = height;
                cand.focal_x = focal_x;
                cand.focal_y = focal_y;
                cand.focal_source = focal_source.to_string();
            }
        }
        for pres in &mut self.history {
            if pres.primary.album_id == album_id && pres.primary.guid == guid {
                let shifted = (pres.primary.focal_x - focal_x).abs() > 1e-3
                    || (pres.primary.focal_y - focal_y).abs() > 1e-3;
                pres.primary.asset_path = asset_path.to_path_buf();
                pres.primary.width = width;
                pres.primary.height = height;
                pres.primary.focal_x = focal_x;
                pres.primary.focal_y = focal_y;
                pres.primary.focal_source = focal_source.to_string();
                if shifted {
                    pres.primary.motion = Self::compute_ken_burns_motion(
                        &mut self.rng,
                        &mut self.last_motion_preset,
                        focal_x,
                        focal_y,
                    );
                }
            }
            if let Some(sec) = &mut pres.secondary
                && sec.album_id == album_id
                && sec.guid == guid
            {
                let shifted = (sec.focal_x - focal_x).abs() > 1e-3
                    || (sec.focal_y - focal_y).abs() > 1e-3;
                sec.asset_path = asset_path.to_path_buf();
                sec.width = width;
                sec.height = height;
                sec.focal_x = focal_x;
                sec.focal_y = focal_y;
                sec.focal_source = focal_source.to_string();
                if shifted {
                    sec.motion = Self::compute_ken_burns_motion(
                        &mut self.rng,
                        &mut self.last_motion_preset,
                        focal_x,
                        focal_y,
                    );
                }
            }
        }
    }

    /// Update focal coordinates and provenance in-place across the scheduler pool and all live
    /// history slides (including `history[0]` / current presentation), recomputing Ken Burns
    /// motion whenever a slide's focal point shifts by `> 1e-3`.
    pub fn update_photo_focal(
        &mut self,
        album_id: &str,
        guid: &str,
        focal_x: f32,
        focal_y: f32,
        focal_source: &str,
    ) -> bool {
        self.upcoming = None;
        let mut updated = false;
        for cand in &mut self.pool {
            if cand.album_id == album_id && cand.guid == guid {
                cand.focal_x = focal_x;
                cand.focal_y = focal_y;
                cand.focal_source = focal_source.to_string();
                updated = true;
            }
        }
        for pres in &mut self.history {
            if pres.primary.album_id == album_id && pres.primary.guid == guid {
                let shifted = (pres.primary.focal_x - focal_x).abs() > 1e-3
                    || (pres.primary.focal_y - focal_y).abs() > 1e-3;
                pres.primary.focal_x = focal_x;
                pres.primary.focal_y = focal_y;
                pres.primary.focal_source = focal_source.to_string();
                if shifted {
                    pres.primary.motion = Self::compute_ken_burns_motion(
                        &mut self.rng,
                        &mut self.last_motion_preset,
                        focal_x,
                        focal_y,
                    );
                }
                updated = true;
            }
            if let Some(sec) = &mut pres.secondary
                && sec.album_id == album_id
                && sec.guid == guid
            {
                let shifted = (sec.focal_x - focal_x).abs() > 1e-3
                    || (sec.focal_y - focal_y).abs() > 1e-3;
                sec.focal_x = focal_x;
                sec.focal_y = focal_y;
                sec.focal_source = focal_source.to_string();
                if shifted {
                    sec.motion = Self::compute_ken_burns_motion(
                        &mut self.rng,
                        &mut self.last_motion_preset,
                        focal_x,
                        focal_y,
                    );
                }
                updated = true;
            }
        }
        updated
    }

    pub fn replace_current_presentation(&mut self, pres: SlidePresentation) {
        if let Some(idx) = self.history_index
            && idx < self.history.len()
        {
            if self.history[idx] != pres {
                self.upcoming = None;
                self.history[idx] = pres;
            }
        }
    }
}

fn is_portrait_candidate(c: &ScheduledPhotoCandidate) -> bool {
    let aspect = (c.width as f32) / (c.height.max(1) as f32);
    aspect < 0.85
}

fn is_landscape_candidate(c: &ScheduledPhotoCandidate) -> bool {
    let aspect = (c.width as f32) / (c.height.max(1) as f32);
    aspect > 1.15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumSummary {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: u32,
    pub photo_count: usize,
    pub cached_count: usize,
    pub last_sync_epoch: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct QrLinkSession {
    pub session_id: String,
    pub url: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QrImportState {
    Pending,
    Committing,
    Linked,
}

struct QrSessionHandle {
    info: QrLinkSession,
    deadline: std::time::Instant,
    import: QrImportState,
}

const MAX_LAST_HIDDEN_BATCHES: usize = 20;

// The peer re-encodes the JPEG, so only the original managed filename survives
// across albums and cache eviction. Keep per-album GUIDs for sync and revocation.
fn managed_photo_sha(album_id: &str, local_path: Option<&str>) -> Option<String> {
    if !album_id.starts_with("companion_") && !album_id.starts_with("linked_") {
        return None;
    }
    let sha = Path::new(local_path?).file_name()?.to_str()?.strip_suffix(".jpg")?;
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

struct RotationCandidates {
    photos: Vec<(i64, ScheduledPhotoCandidate)>,
    managed: HashMap<String, String>,
}

impl RotationCandidates {
    // Prefer a ready companion copy. If its original and cache are both gone,
    // even an uncached peer copy can still hydrate from the linked folder.
    fn preference(photo: &ScheduledPhotoCandidate) -> u8 {
        let companion = photo.album_id.starts_with("companion_");
        let ready = !photo.asset_path.as_os_str().is_empty();
        match (companion, ready) {
            (true, true) => 3,
            (false, true) => 2,
            (false, false) => 1,
            (true, false) => 0,
        }
    }

    fn select(&mut self, albums: &[String]) {
        let selected: HashSet<_> = albums.iter().collect();
        let mut by_sha = HashMap::<&str, usize>::new();
        let mut distinct: Vec<(i64, ScheduledPhotoCandidate)> = Vec::new();
        let mut duplicates = 0usize;
        for (shown, photo) in self.photos.drain(..) {
            if !selected.is_empty() && !selected.contains(&photo.album_id) {
                continue;
            }
            if let Some(sha) = self.managed.get(&photo.guid) {
                if let Some(&index) = by_sha.get(sha.as_str()) {
                    let (last_shown, current) = &mut distinct[index];
                    *last_shown = (*last_shown).max(shown);
                    if Self::preference(&photo) > Self::preference(current) {
                        *current = photo;
                    }
                    duplicates += 1;
                    continue;
                }
                by_sha.insert(sha, distinct.len());
            }
            distinct.push((shown, photo));
        }
        if duplicates > 0 {
            tracing::info!(
                event = "screensaver_rotation_deduplicated",
                duplicates,
                distinct = distinct.len(),
                "grouped matching managed photos for playback"
            );
        }
        self.photos = distinct;
    }
}

struct PlaybackState {
    active: bool,
    paused: bool,
    style_override: Option<String>,
    selected_albums: Vec<String>,
    scheduler: PhotoScheduler,
    managed: HashMap<String, String>,
    last_hidden_stack: Vec<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedDynamicAlbums {
    albums: Vec<ScreensaverSourceConfig>,
}

/// Persistent SQLite + `0600` dynamic album store + LRU cache + QR setup + scheduler service.
pub struct ScreensaverService {
    config: ScreensaverConfig,
    albums_file: PathBuf,
    assets_dir: PathBuf,
    db: Mutex<Connection>,
    dynamic_albums: Mutex<Vec<ScreensaverSourceConfig>>,
    demo_sources: Vec<ScreensaverSourceConfig>,
    playback: Mutex<PlaybackState>,
    qr_session: Mutex<Option<QrSessionHandle>>,
    qr_import: tokio::sync::Mutex<()>,
    mock_overrides: Mutex<HashMap<String, String>>,
    dirty_shown: Mutex<HashMap<(String, String), i64>>,
    cache_budget_bytes_override: Mutex<Option<u64>>,
    on_this_day_priority: Mutex<bool>,
}

impl fmt::Debug for ScreensaverService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScreensaverService")
            .field("config", &self.config)
            .field("albums_file", &self.albums_file)
            .field("assets_dir", &self.assets_dir)
            .finish()
    }
}

impl ScreensaverService {
    pub fn new(
        config: ScreensaverConfig,
        state_dir: &Path,
        cache_dir: &Path,
        demo_fixtures: bool,
    ) -> Result<Self, ScreensaverError> {
        std::fs::create_dir_all(state_dir)
            .map_err(|e| ScreensaverError::Storage(format!("create state dir: {e}")))?;
        let assets_dir = cache_dir.join("assets");
        std::fs::create_dir_all(&assets_dir)
            .map_err(|e| ScreensaverError::Storage(format!("create assets dir: {e}")))?;

        let db_path = cache_dir.join("photos_cache.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| ScreensaverError::Storage(format!("open photos_cache.db: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS albums (
                 album_id TEXT PRIMARY KEY,
                 label TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 priority INTEGER NOT NULL DEFAULT 10,
                 stream_ctag TEXT,
                 resolved_shard_host TEXT,
                 last_sync_epoch INTEGER,
                 last_error TEXT
             );
             CREATE TABLE IF NOT EXISTS photos (
                 album_id TEXT NOT NULL,
                 guid TEXT NOT NULL,
                 checksum TEXT NOT NULL,
                 caption TEXT NOT NULL,
                 taken_at_epoch INTEGER NOT NULL,
                 width INTEGER NOT NULL,
                 height INTEGER NOT NULL,
                 focal_x REAL NOT NULL DEFAULT 0.5,
                 focal_y REAL NOT NULL DEFAULT 0.5,
                 focal_source TEXT NOT NULL DEFAULT 'default',
                 asset_sha256 TEXT,
                 cached_bytes INTEGER NOT NULL DEFAULT 0,
                 last_shown_epoch INTEGER NOT NULL DEFAULT 0,
                 cached_at_epoch INTEGER NOT NULL DEFAULT 0,
                 derivative_key TEXT,
                 remote_url TEXT,
                 local_path TEXT,
                 location_label TEXT NOT NULL DEFAULT '',
                 people_json TEXT NOT NULL DEFAULT '[]',
                 PRIMARY KEY (album_id, guid)
             );
             CREATE TABLE IF NOT EXISTS hidden_guids (
                 guid TEXT PRIMARY KEY,
                 hidden_at_epoch INTEGER NOT NULL,
                 source_sha256 TEXT
             );
             CREATE TABLE IF NOT EXISTS hidden_people (
                 person_key TEXT PRIMARY KEY,
                 display_name TEXT NOT NULL,
                 hidden_at_epoch INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS metadata (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )
        .map_err(|e| ScreensaverError::Storage(format!("init photos_cache schema: {e}")))?;

        {
            let mut existing_cols = HashSet::new();
            let mut stmt = conn
                .prepare("PRAGMA table_info(photos)")
                .map_err(|e| ScreensaverError::Storage(format!("inspect photos schema: {e}")))?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(|e| ScreensaverError::Storage(format!("map photos schema: {e}")))?;
            for col in cols.flatten() {
                existing_cols.insert(col);
            }
            for (col, ty) in [
                ("derivative_key", "TEXT"),
                ("remote_url", "TEXT"),
                ("local_path", "TEXT"),
                ("location_label", "TEXT NOT NULL DEFAULT ''"),
                ("people_json", "TEXT NOT NULL DEFAULT '[]'"),
                ("focal_source", "TEXT NOT NULL DEFAULT 'default'"),
            ] {
                if !existing_cols.contains(col) {
                    conn.execute(
                        &format!("ALTER TABLE photos ADD COLUMN {col} {ty}"),
                        [],
                    )
                    .map_err(|e| {
                        ScreensaverError::Storage(format!("migrate photos.{col}: {e}"))
                    })?;
                }
            }
        }

        // WHY: a rollback must still recognize every original GUID. Add the shared
        // identity alongside it so a hide can also survive removal of that album.
        let has_source: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('hidden_guids') WHERE name='source_sha256')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ScreensaverError::Storage(format!("inspect hidden photos: {e}")))?;
        if !has_source {
            conn.execute("ALTER TABLE hidden_guids ADD COLUMN source_sha256 TEXT", [])
                .map_err(|e| ScreensaverError::Storage(format!("migrate hidden photos: {e}")))?;
        }

        let albums_file = state_dir.join("screensaver-albums.json");
        let dynamic_albums = load_dynamic_albums(&albums_file)?;
        let demo_sources = if demo_fixtures {
            create_demo_albums(cache_dir)?
        } else {
            Vec::new()
        };

        let selected_albums: Vec<String> = conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'selected_albums'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| ScreensaverError::Storage(format!("read selected_albums: {e}")))?
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default();

        let service = Self {
            config: config.clone(),
            albums_file,
            assets_dir,
            db: Mutex::new(conn),
            dynamic_albums: Mutex::new(dynamic_albums),
            demo_sources,
            playback: Mutex::new(PlaybackState {
                active: false,
                paused: false,
                style_override: None,
                selected_albums,
                scheduler: PhotoScheduler::new(),
                managed: HashMap::new(),
                last_hidden_stack: Vec::new(),
            }),
            qr_session: Mutex::new(None),
            qr_import: tokio::sync::Mutex::new(()),
            mock_overrides: Mutex::new(HashMap::new()),
            dirty_shown: Mutex::new(HashMap::new()),
            cache_budget_bytes_override: Mutex::new(None),
            on_this_day_priority: Mutex::new(config.on_this_day_priority),
        };

        service.sync_album_metadata_rows()?;
        if demo_fixtures {
            let _ = service.sync_local_sources_blocking();
        }
        service.rebuild_scheduler(&config.album_mix)?;
        Ok(service)
    }

    pub fn config(&self) -> &ScreensaverConfig {
        &self.config
    }

    pub fn effective_cache_budget_bytes(&self) -> u64 {
        self.cache_budget_bytes_override
            .lock()
            .unwrap()
            .unwrap_or_else(|| self.config.effective_cache_budget_bytes())
    }

    #[cfg(test)]
    pub(crate) fn set_cache_budget_bytes_override(&self, bytes: u64) {
        *self.cache_budget_bytes_override.lock().unwrap() = Some(bytes);
    }

    #[cfg(test)]
    pub(crate) fn set_mock_base_url(&self, album_id: &str, base_url: impl Into<String>) {
        self.mock_overrides
            .lock()
            .unwrap()
            .insert(album_id.to_string(), base_url.into());
    }

    pub fn all_sources(&self) -> Vec<ScreensaverSourceConfig> {
        let mut combined = Vec::new();
        let mut seen = BTreeSet::new();
        for src in &self.config.sources {
            if seen.insert(src.id().to_string()) {
                combined.push(src.clone());
            }
        }
        for src in self.dynamic_albums.lock().unwrap().iter() {
            if seen.insert(src.id().to_string()) {
                combined.push(src.clone());
            }
        }
        for src in &self.demo_sources {
            if seen.insert(src.id().to_string()) {
                combined.push(src.clone());
            }
        }
        combined.sort_by(|a, b| a.priority().cmp(&b.priority()).then(a.id().cmp(b.id())));
        combined
    }

    fn sync_album_metadata_rows(&self) -> Result<(), ScreensaverError> {
        let sources = self.all_sources();
        let db = self.db.lock().unwrap();
        for src in &sources {
            db.execute(
                "INSERT INTO albums (album_id, label, kind, enabled, priority)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(album_id) DO UPDATE SET
                   label = excluded.label,
                   kind = excluded.kind,
                   enabled = excluded.enabled,
                   priority = excluded.priority",
                params![
                    src.id(),
                    src.label(),
                    src.kind(),
                    i64::from(src.enabled()),
                    i64::from(src.priority()),
                ],
            )
            .map_err(|e| ScreensaverError::Storage(format!("upsert album row: {e}")))?;
        }
        Ok(())
    }

    fn sync_local_sources_blocking(&self) -> Result<(), ScreensaverError> {
        for src in self.all_sources() {
            if !src.enabled() {
                continue;
            }
            if let ScreensaverSourceConfig::LocalFolder {
                id,
                label,
                path,
                priority,
                ..
            } = src
            {
                let provider = LocalFolderPhotoProvider::new(id, label, path, priority);
                if let Ok(manifest) = provider.scan_sync() {
                    let existing = self.existing_checksums_for_album(provider.id())?;
                    let mut fetched = Vec::new();
                    for asset in &manifest.assets {
                        if existing.get(&asset.guid).is_some_and(|(cs, has_file)| cs == &asset.checksum && *has_file) {
                            continue;
                        }
                        if let Some(p) = &asset.local_path
                            && let Ok(bytes) = std::fs::read(p)
                            && let Ok(processed) = process_and_strip_photo(&bytes, DEFAULT_MAX_LONG_EDGE)
                        {
                            fetched.push((asset.guid.clone(), processed));
                        }
                    }
                    self.commit_manifest_and_assets(&manifest, fetched)?;
                }
            }
        }
        Ok(())
    }

    fn existing_checksums_for_album(
        &self,
        album_id: &str,
    ) -> Result<HashMap<String, (String, bool)>, ScreensaverError> {
        let db = self.db.lock().unwrap();
        let mut stmt = db
            .prepare("SELECT guid, checksum, asset_sha256 FROM photos WHERE album_id = ?1")
            .map_err(|e| ScreensaverError::Storage(format!("query existing checksums: {e}")))?;
        let rows = stmt
            .query_map(params![album_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| ScreensaverError::Storage(format!("map existing checksums: {e}")))?;
        let mut map = HashMap::new();
        for row in rows.flatten() {
            let has_file = row
                .2
                .as_deref()
                .is_some_and(|sha| self.assets_dir.join(format!("{sha}.jpg")).exists());
            map.insert(row.0, (row.1, has_file));
        }
        Ok(map)
    }

    fn build_provider(
        &self,
        src: &ScreensaverSourceConfig,
        cached_shard_host: Option<&str>,
    ) -> Result<Arc<dyn PhotoProvider>, ScreensaverError> {
        match src {
            ScreensaverSourceConfig::IcloudSharedAlbum {
                id,
                label,
                token,
                priority,
                ..
            } => {
                let overrides = self.mock_overrides.lock().unwrap();
                let mock = overrides.get(id).cloned();
                #[cfg(test)]
                let mock = mock.or_else(|| overrides.get(token).cloned());
                Ok(Arc::new(IcloudSharedAlbumProvider::new(
                    id.clone(),
                    label.clone(),
                    token.clone(),
                    *priority,
                    cached_shard_host,
                    mock,
                )?))
            }
            ScreensaverSourceConfig::GooglePhotosSharedAlbum {
                id,
                label,
                share_url,
                priority,
                ..
            } => {
                let overrides = self.mock_overrides.lock().unwrap();
                let mock = overrides.get(id).cloned();
                #[cfg(test)]
                let mock = mock.or_else(|| overrides.get(share_url).cloned());
                Ok(Arc::new(GooglePhotosSharedAlbumProvider::new(
                    id.clone(),
                    label.clone(),
                    share_url.clone(),
                    *priority,
                    mock,
                )?))
            }
            ScreensaverSourceConfig::LocalFolder {
                id,
                label,
                path,
                priority,
                ..
            } => Ok(Arc::new(LocalFolderPhotoProvider::new(
                id.clone(),
                label.clone(),
                path.clone(),
                *priority,
            ))),
            ScreensaverSourceConfig::HttpPlugin {
                id,
                label,
                endpoint,
                bearer_token,
                priority,
                ..
            } => Ok(Arc::new(HttpPluginPhotoProvider::new(
                id.clone(),
                label.clone(),
                endpoint.clone(),
                bearer_token.clone(),
                *priority,
            )?)),
        }
    }

    pub async fn sync_album(&self, album_id: &str) -> Result<AlbumSummary, ScreensaverError> {
        self.sync_album_inner(album_id, true).await
    }

    async fn sync_album_inner(
        &self,
        album_id: &str,
        rebuild_scheduler: bool,
    ) -> Result<AlbumSummary, ScreensaverError> {
        let src = self
            .all_sources()
            .into_iter()
            .find(|s| s.id() == album_id)
            .ok_or_else(|| ScreensaverError::AlbumNotFound(album_id.to_string()))?;

        let (cursor, shard_host) = {
            let db = self.db.lock().unwrap();
            db.query_row(
                "SELECT stream_ctag, resolved_shard_host FROM albums WHERE album_id = ?1",
                params![album_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(|e| ScreensaverError::Storage(format!("read album cursor: {e}")))?
            .unwrap_or((None, None))
        };

        let provider = self.build_provider(&src, shard_host.as_deref())?;
        let manifest = match provider.sync_manifest(cursor.as_deref()).await {
            Ok(m) => m,
            Err(err) => {
                let msg = err.to_string();
                let db = self.db.lock().unwrap();
                let _ = db.execute(
                    "UPDATE albums SET last_error = ?2 WHERE album_id = ?1",
                    params![album_id, msg],
                );
                return Err(err);
            }
        };

        let existing = self.existing_checksums_for_album(album_id)?;
        let missing_assets: Vec<PhotoAsset> = manifest
            .assets
            .iter()
            .filter(|a| {
                !existing
                    .get(&a.guid)
                    .is_some_and(|(cs, has_file)| cs == &a.checksum && *has_file)
            })
            .cloned()
            .collect();

        let budget = self.effective_cache_budget_bytes();
        let enabled_count = self
            .all_sources()
            .into_iter()
            .filter(|s| s.enabled())
            .count()
            .max(1) as u64;
        let fair_share = (budget / enabled_count).max(1);
        let (album_cached_bytes, album_cached_count): (u64, u64) = {
            let db = self.db.lock().unwrap();
            db.query_row(
                "SELECT COALESCE(SUM(cached_bytes), 0), COUNT(*)
                 FROM photos
                 WHERE album_id = ?1 AND asset_sha256 IS NOT NULL",
                params![album_id],
                |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?.max(0) as u64)),
            )
            .unwrap_or((0, 0))
        };

        let otd_enabled = *self.on_this_day_priority.lock().unwrap();
        let today = today_ymd();
        let tomorrow = tomorrow_ymd();
        let mut otd_new_today: Vec<PhotoAsset> = Vec::new();
        let mut otd_evicted_today: Vec<PhotoAsset> = Vec::new();
        let mut otd_new_tomorrow: Vec<PhotoAsset> = Vec::new();
        let mut otd_evicted_tomorrow: Vec<PhotoAsset> = Vec::new();
        let mut brand_new: Vec<PhotoAsset> = Vec::new();
        let mut evicted_or_deferred: Vec<PhotoAsset> = Vec::new();
        for asset in missing_assets {
            let is_existing = existing.contains_key(&asset.guid);
            if otd_enabled
                && compute_on_this_day_years_ago(asset.taken_at_epoch, today).is_some()
            {
                if is_existing {
                    otd_evicted_today.push(asset);
                } else {
                    otd_new_today.push(asset);
                }
            } else if otd_enabled
                && compute_on_this_day_years_ago(asset.taken_at_epoch, tomorrow).is_some()
            {
                if is_existing {
                    otd_evicted_tomorrow.push(asset);
                } else {
                    otd_new_tomorrow.push(asset);
                }
            } else if is_existing {
                evicted_or_deferred.push(asset);
            } else {
                brand_new.push(asset);
            }
        }
        otd_new_today.sort_by(|a, b| b.taken_at_epoch.cmp(&a.taken_at_epoch));
        otd_new_tomorrow.sort_by(|a, b| b.taken_at_epoch.cmp(&a.taken_at_epoch));
        brand_new.sort_by(|a, b| b.taken_at_epoch.cmp(&a.taken_at_epoch));

        let headroom = fair_share.saturating_sub(album_cached_bytes);
        let avg_photo_bytes = if album_cached_count > 0 {
            album_cached_bytes / album_cached_count
        } else {
            0
        };
        let est_photo_bytes = ESTIMATED_CACHED_PHOTO_BYTES.max(avg_photo_bytes);

        let mut assets_to_fetch = Vec::new();
        if album_cached_bytes >= fair_share
            || (album_cached_bytes > 0 && headroom < est_photo_bytes)
        {
            let mut prioritized_new = otd_new_today;
            prioritized_new.extend(otd_new_tomorrow);
            prioritized_new.extend(brand_new);
            assets_to_fetch.extend(prioritized_new.into_iter().take(MAX_NEW_ARRIVAL_PREFETCH));
        } else {
            let slots = (headroom / ESTIMATED_CACHED_PHOTO_BYTES).max(1) as usize;
            let mut prioritized: Vec<PhotoAsset> = Vec::new();
            prioritized.extend(otd_new_today);
            prioritized.extend(otd_evicted_today);
            prioritized.extend(otd_new_tomorrow);
            prioritized.extend(otd_evicted_tomorrow);
            prioritized.extend(brand_new);
            let prio_take = slots.min(prioritized.len());
            assets_to_fetch.extend(prioritized.into_iter().take(prio_take));
            let rem_slots = slots.saturating_sub(prio_take);
            if rem_slots > 0 && !evicted_or_deferred.is_empty() {
                let total = evicted_or_deferred.len();
                if total <= rem_slots {
                    assets_to_fetch.extend(evicted_or_deferred);
                } else {
                    for k in 0..rem_slots {
                        let idx = (k * total) / rem_slots;
                        assets_to_fetch.push(evicted_or_deferred[idx].clone());
                    }
                }
            }
        }

        let mut processed_assets = Vec::new();
        if !assets_to_fetch.is_empty() {
            let downloads = provider
                .fetch_assets_batch(&assets_to_fetch, MAX_ASSET_BYTES)
                .await;
            for (guid, res) in downloads {
                match res {
                    Ok(raw_bytes) => {
                        let processed = tokio::task::spawn_blocking(move || {
                            process_and_strip_photo(&raw_bytes, DEFAULT_MAX_LONG_EDGE)
                        })
                        .await
                        .map_err(|e| ScreensaverError::Storage(format!("image worker join: {e}")))?;
                        match processed {
                            Ok(p) => processed_assets.push((guid, p)),
                            Err(e) => {
                                tracing::warn!(album_id, guid = %guid, error = %e, "rejected screensaver asset");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(album_id, guid = %guid, error = %e, "failed fetching screensaver asset");
                    }
                }
            }
        }

        let still_same_source = self
            .all_sources()
            .into_iter()
            .any(|s| s.id() == album_id && s.same_source(&src));
        if !still_same_source {
            return Err(ScreensaverError::AlbumNotFound(album_id.to_string()));
        }

        self.commit_manifest_and_assets(&manifest, processed_assets)?;
        self.enforce_cache_budget()?;
        if rebuild_scheduler {
            self.rebuild_scheduler(&self.config.album_mix)?;
        }

        self.list_albums()?
            .into_iter()
            .find(|a| a.id == album_id)
            .ok_or_else(|| ScreensaverError::AlbumNotFound(album_id.to_string()))
    }

    pub async fn sync_all(&self) -> Result<Vec<AlbumSummary>, ScreensaverError> {
        let sources: Vec<String> = self
            .all_sources()
            .into_iter()
            .filter(|s| s.enabled())
            .map(|s| s.id().to_string())
            .collect();
        let mut any_synced = false;
        for id in sources {
            if self.sync_album_inner(&id, false).await.is_ok() {
                any_synced = true;
            }
        }
        if any_synced {
            self.rebuild_scheduler(&self.config.album_mix)?;
        }
        self.list_albums()
    }

    fn commit_manifest_and_assets(
        &self,
        manifest: &PhotoManifest,
        processed: Vec<(String, ProcessedPhoto)>,
    ) -> Result<(), ScreensaverError> {
        let now = now_epoch();
        let processed_map: HashMap<String, ProcessedPhoto> = processed.into_iter().collect();
        for p in processed_map.values() {
            let path = self.assets_dir.join(format!("{}.jpg", p.sha256));
            if !path.exists() {
                let tmp = self.assets_dir.join(format!("{}.jpg.tmp", p.sha256));
                std::fs::write(&tmp, &p.jpeg_bytes)
                    .map_err(|e| ScreensaverError::Storage(format!("write cached asset: {e}")))?;
                std::fs::rename(&tmp, &path)
                    .map_err(|e| ScreensaverError::Storage(format!("rename cached asset: {e}")))?;
            }
        }

        let live_guids: HashSet<&str> = manifest.assets.iter().map(|a| a.guid.as_str()).collect();
        let mut stale_shas = Vec::new();

        {
            let mut db = self.db.lock().unwrap();
            let tx = db
                .transaction()
                .map_err(|e| ScreensaverError::Storage(format!("begin sync tx: {e}")))?;

            tx.execute(
                "UPDATE albums SET label = ?2, stream_ctag = ?3, resolved_shard_host = COALESCE(?4, resolved_shard_host), last_sync_epoch = ?5, last_error = NULL WHERE album_id = ?1",
                params![
                    manifest.album_id,
                    manifest.album_name,
                    manifest.cursor,
                    manifest.resolved_shard_host,
                    now,
                ],
            )
            .map_err(|e| ScreensaverError::Storage(format!("update album metadata: {e}")))?;

            // Strict revocation sync: identify any cached guids absent from the new manifest.
            {
                let mut stmt = tx
                    .prepare("SELECT guid, asset_sha256 FROM photos WHERE album_id = ?1")
                    .map_err(|e| ScreensaverError::Storage(format!("select album guids: {e}")))?;
                let existing_rows: Vec<(String, Option<String>)> = stmt
                    .query_map(params![manifest.album_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| ScreensaverError::Storage(format!("map album guids: {e}")))?
                    .filter_map(Result::ok)
                    .collect();
                for (guid, sha) in existing_rows {
                    if !live_guids.contains(guid.as_str()) {
                        tx.execute(
                            "DELETE FROM photos WHERE album_id = ?1 AND guid = ?2",
                            params![manifest.album_id, guid],
                        )
                        .map_err(|e| ScreensaverError::Storage(format!("revoke photo row: {e}")))?;
                        if let Some(s) = sha {
                            stale_shas.push(s);
                        }
                    }
                }
            }

            for asset in &manifest.assets {
                let prev: Option<(String, Option<String>, u64, i64, f32, f32, u32, u32, String)> = tx
                    .query_row(
                        "SELECT checksum, asset_sha256, cached_bytes, last_shown_epoch, focal_x, focal_y, width, height, focal_source
                         FROM photos WHERE album_id = ?1 AND guid = ?2",
                        params![manifest.album_id, asset.guid],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get::<_, i64>(2)? as u64,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                r.get(8)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| ScreensaverError::Storage(format!("read prev photo: {e}")))?;

                let local_path_str = asset
                    .local_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned());
                let clean_location = sanitize_coarse_location(&asset.location_label);
                let people_json = serde_json::to_string(&sanitize_people_list(&asset.people))
                    .unwrap_or_else(|_| "[]".to_string());
                let sidecar_focal = resolve_asset_focal(asset);
                if let Some(proc_photo) = processed_map.get(&asset.guid) {
                    if let Some((_, Some(ref old_sha), _, _, _, _, _, _, _)) = prev
                        && old_sha != &proc_photo.sha256
                    {
                        stale_shas.push(old_sha.clone());
                    }
                    let last_shown = prev.as_ref().map(|p| p.3).unwrap_or(0);
                    let (eff_fx, eff_fy, eff_focal_source) = match sidecar_focal {
                        Some((fx, fy, src)) if is_client_authoritative_focal_source(&src) => {
                            (fx, fy, src)
                        }
                        _ => match prev.as_ref() {
                            Some((prev_cs, _, _, _, pfx, pfy, _, _, psrc))
                                if prev_cs == &asset.checksum
                                    && is_client_authoritative_focal_source(psrc) =>
                            {
                                (*pfx, *pfy, psrc.clone())
                            }
                            _ => (
                                proc_photo.focal_x,
                                proc_photo.focal_y,
                                FOCAL_SOURCE_SALIENCY.to_string(),
                            ),
                        },
                    };
                    tx.execute(
                        "INSERT INTO photos (
                            album_id, guid, checksum, caption, taken_at_epoch, width, height,
                            focal_x, focal_y, focal_source, asset_sha256, cached_bytes, last_shown_epoch, cached_at_epoch,
                            derivative_key, remote_url, local_path, location_label, people_json
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                         ON CONFLICT(album_id, guid) DO UPDATE SET
                           checksum = excluded.checksum,
                           caption = excluded.caption,
                           taken_at_epoch = excluded.taken_at_epoch,
                           width = excluded.width,
                           height = excluded.height,
                           focal_x = excluded.focal_x,
                           focal_y = excluded.focal_y,
                           focal_source = excluded.focal_source,
                           asset_sha256 = excluded.asset_sha256,
                           cached_bytes = excluded.cached_bytes,
                           cached_at_epoch = excluded.cached_at_epoch,
                           derivative_key = excluded.derivative_key,
                           remote_url = excluded.remote_url,
                           local_path = excluded.local_path,
                           location_label = excluded.location_label,
                           people_json = excluded.people_json",
                        params![
                            manifest.album_id,
                            asset.guid,
                            asset.checksum,
                            asset.caption,
                            asset.taken_at_epoch,
                            proc_photo.width,
                            proc_photo.height,
                            eff_fx,
                            eff_fy,
                            eff_focal_source,
                            proc_photo.sha256,
                            proc_photo.jpeg_bytes.len() as i64,
                            last_shown,
                            now,
                            asset.derivative_id,
                            asset.plugin_url,
                            local_path_str,
                            clean_location,
                            people_json,
                        ],
                    )
                    .map_err(|e| ScreensaverError::Storage(format!("upsert photo asset: {e}")))?;
                } else if let Some((fx, fy, src)) = sidecar_focal {
                    let authoritative = i64::from(is_client_authoritative_focal_source(&src));
                    tx.execute(
                        "INSERT INTO photos (
                            album_id, guid, checksum, caption, taken_at_epoch, width, height,
                            focal_x, focal_y, focal_source,
                            derivative_key, remote_url, local_path, location_label, people_json
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                         ON CONFLICT(album_id, guid) DO UPDATE SET
                           checksum = excluded.checksum,
                           caption = excluded.caption,
                           taken_at_epoch = excluded.taken_at_epoch,
                           width = CASE WHEN photos.asset_sha256 IS NULL THEN excluded.width ELSE photos.width END,
                           height = CASE WHEN photos.asset_sha256 IS NULL THEN excluded.height ELSE photos.height END,
                           focal_x = CASE WHEN ?16 = 1 OR photos.focal_source NOT IN ('vision_face', 'vision_attention', 'vision_default', 'manual') THEN excluded.focal_x ELSE photos.focal_x END,
                           focal_y = CASE WHEN ?16 = 1 OR photos.focal_source NOT IN ('vision_face', 'vision_attention', 'vision_default', 'manual') THEN excluded.focal_y ELSE photos.focal_y END,
                           focal_source = CASE WHEN ?16 = 1 OR photos.focal_source NOT IN ('vision_face', 'vision_attention', 'vision_default', 'manual') THEN excluded.focal_source ELSE photos.focal_source END,
                           derivative_key = excluded.derivative_key,
                           remote_url = excluded.remote_url,
                           local_path = excluded.local_path,
                           location_label = excluded.location_label,
                           people_json = excluded.people_json",
                        params![
                            manifest.album_id,
                            asset.guid,
                            asset.checksum,
                            asset.caption,
                            asset.taken_at_epoch,
                            asset.width,
                            asset.height,
                            fx,
                            fy,
                            src,
                            asset.derivative_id,
                            asset.plugin_url,
                            local_path_str,
                            clean_location,
                            people_json,
                            authoritative,
                        ],
                    )
                    .map_err(|e| ScreensaverError::Storage(format!("upsert photo metadata with focal: {e}")))?;
                } else {
                    let default_fy = default_focal_y_for_dimensions(asset.width, asset.height);
                    tx.execute(
                        "INSERT INTO photos (
                            album_id, guid, checksum, caption, taken_at_epoch, width, height,
                            focal_x, focal_y, focal_source,
                            derivative_key, remote_url, local_path, location_label, people_json
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0.5, ?8, 'default', ?9, ?10, ?11, ?12, ?13)
                         ON CONFLICT(album_id, guid) DO UPDATE SET
                           checksum = excluded.checksum,
                           caption = excluded.caption,
                           taken_at_epoch = excluded.taken_at_epoch,
                           width = CASE WHEN photos.asset_sha256 IS NULL THEN excluded.width ELSE photos.width END,
                           height = CASE WHEN photos.asset_sha256 IS NULL THEN excluded.height ELSE photos.height END,
                           derivative_key = excluded.derivative_key,
                           remote_url = excluded.remote_url,
                           local_path = excluded.local_path,
                           location_label = excluded.location_label,
                           people_json = excluded.people_json",
                        params![
                            manifest.album_id,
                            asset.guid,
                            asset.checksum,
                            asset.caption,
                            asset.taken_at_epoch,
                            asset.width,
                            asset.height,
                            default_fy,
                            asset.derivative_id,
                            asset.plugin_url,
                            local_path_str,
                            clean_location,
                            people_json,
                        ],
                    )
                    .map_err(|e| ScreensaverError::Storage(format!("upsert photo metadata: {e}")))?;
                }
            }

            tx.commit()
                .map_err(|e| ScreensaverError::Storage(format!("commit sync tx: {e}")))?;
        }

        self.cleanup_unreferenced_shas(stale_shas)?;
        Ok(())
    }

    fn cleanup_unreferenced_shas(&self, shas: Vec<String>) -> Result<(), ScreensaverError> {
        if shas.is_empty() {
            return Ok(());
        }
        let db = self.db.lock().unwrap();
        for sha in shas {
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM photos WHERE asset_sha256 = ?1",
                    params![sha],
                    |r| r.get(0),
                )
                .map_err(|e| ScreensaverError::Storage(format!("count sha refs: {e}")))?;
            if count == 0 {
                let path = self.assets_dir.join(format!("{sha}.jpg"));
                if path.exists() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    pub fn enforce_cache_budget(&self) -> Result<u64, ScreensaverError> {
        self.enforce_cache_budget_protecting(&[])
    }

    fn enforce_cache_budget_protecting(
        &self,
        protect: &[(&str, &str)],
    ) -> Result<u64, ScreensaverError> {
        self.flush_shown_timestamps();
        let budget = self.effective_cache_budget_bytes();
        let mut evicted_shas = Vec::new();

        let total = {
            let db = self.db.lock().unwrap();
            let mut total: i64 = db
                .query_row(
                    "SELECT COALESCE(SUM(cached_bytes), 0) FROM photos WHERE asset_sha256 IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| ScreensaverError::Storage(format!("sum cache bytes: {e}")))?;

            if (total as u64) > budget {
                let candidates: Vec<(String, String, String, i64)> = {
                    let mut stmt = db
                        .prepare(
                            "SELECT album_id, guid, asset_sha256, cached_bytes
                             FROM photos
                             WHERE asset_sha256 IS NOT NULL
                             ORDER BY last_shown_epoch ASC, cached_at_epoch ASC, guid ASC",
                        )
                        .map_err(|e| ScreensaverError::Storage(format!("query lru victims: {e}")))?;
                    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                        .map_err(|e| ScreensaverError::Storage(format!("map lru victims: {e}")))?
                        .filter_map(Result::ok)
                        .collect()
                };

                let mut unprotected = Vec::new();
                let mut protected_rows = Vec::new();
                for row in candidates {
                    if protect.iter().any(|(pa, pg)| *pa == row.0 && *pg == row.1) {
                        protected_rows.push(row);
                    } else {
                        unprotected.push(row);
                    }
                }

                for (alb, guid, sha, bytes) in unprotected.into_iter().chain(protected_rows) {
                    if (total as u64) <= budget {
                        break;
                    }
                    db.execute(
                        "UPDATE photos SET asset_sha256 = NULL, cached_bytes = 0 WHERE album_id = ?1 AND guid = ?2",
                        params![alb, guid],
                    )
                    .map_err(|e| ScreensaverError::Storage(format!("evict photo row: {e}")))?;
                    evicted_shas.push(sha);
                    total = (total - bytes).max(0);
                }
            }
            total as u64
        };

        self.cleanup_unreferenced_shas(evicted_shas)?;
        Ok(total)
    }

    pub fn cache_bytes(&self) -> u64 {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT COALESCE(SUM(cached_bytes), 0) FROM photos WHERE asset_sha256 IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as u64
    }

    pub fn list_albums(&self) -> Result<Vec<AlbumSummary>, ScreensaverError> {
        let sources = self.all_sources();
        let db = self.db.lock().unwrap();
        let mut out = Vec::new();
        for src in sources {
            let (label, sync_ep, err): (String, Option<i64>, Option<String>) = db
                .query_row(
                    "SELECT label, last_sync_epoch, last_error FROM albums WHERE album_id = ?1",
                    params![src.id()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|e| ScreensaverError::Storage(format!("read album summary: {e}")))?
                .unwrap_or_else(|| (src.label().to_string(), None, None));
            let (photo_count, cached_count): (i64, i64) = db
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN asset_sha256 IS NOT NULL THEN 1 ELSE 0 END), 0)
                     FROM photos WHERE album_id = ?1",
                    params![src.id()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or((0, 0));
            out.push(AlbumSummary {
                id: src.id().to_string(),
                label,
                kind: src.kind().to_string(),
                enabled: src.enabled(),
                priority: src.priority(),
                photo_count: photo_count.max(0) as usize,
                cached_count: cached_count.max(0) as usize,
                last_sync_epoch: sync_ep,
                last_error: err,
            });
        }
        Ok(out)
    }

    fn load_rotation_candidates(
        &self,
        cached_only: bool,
    ) -> Result<RotationCandidates, ScreensaverError> {
        let enabled_ids: HashSet<String> = self
            .all_sources()
            .into_iter()
            .filter(|s| s.enabled())
            .map(|s| s.id().to_string())
            .collect();
        let dirty = cached_only.then(|| self.dirty_shown.lock().unwrap().clone());
        let db = self.db.lock().unwrap();
        let mut hidden = HashSet::new();
        let mut hidden_sources = HashSet::new();
        {
            let mut stmt = db
                .prepare("SELECT guid, source_sha256 FROM hidden_guids")
                .map_err(|e| ScreensaverError::Storage(format!("read hidden guids: {e}")))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
                .map_err(|e| ScreensaverError::Storage(format!("map hidden guids: {e}")))?;
            for row in rows {
                let (guid, source) = row
                    .map_err(|e| ScreensaverError::Storage(format!("read hidden photo: {e}")))?;
                if let Some(sha) = source {
                    hidden_sources.insert(sha);
                }
                hidden.insert(guid);
            }
        }

        let mut hidden_people = HashSet::new();
        {
            let mut stmt = db
                .prepare("SELECT person_key FROM hidden_people")
                .map_err(|e| ScreensaverError::Storage(format!("read hidden people: {e}")))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| ScreensaverError::Storage(format!("map hidden people: {e}")))?;
            for k in rows.flatten() {
                hidden_people.insert(k.to_ascii_lowercase());
            }
        }

        let mut stmt = db
            .prepare(
                "SELECT p.album_id, a.label, p.guid, p.caption, p.taken_at_epoch,
                        p.width, p.height, p.focal_x, p.focal_y, p.asset_sha256,
                        p.location_label, p.people_json, p.local_path, p.focal_source,
                        p.last_shown_epoch
                 FROM photos p
                 JOIN albums a ON a.album_id = p.album_id",
            )
            .map_err(|e| ScreensaverError::Storage(format!("read photo candidates: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, u32>(5)?,
                    r.get::<_, u32>(6)?,
                    r.get::<_, f32>(7)?,
                    r.get::<_, f32>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, i64>(14)?,
                ))
            })
            .map_err(|e| ScreensaverError::Storage(format!("map photo candidates: {e}")))?;

        let mut photos = Vec::new();
        let mut managed = HashMap::new();
        for row in rows.flatten() {
            let source = managed_photo_sha(&row.0, row.12.as_deref());
            if hidden.contains(&row.2) {
                // Upgrade a previous GUID-only hide while its album still exists.
                if let Some(sha) = source
                    && !hidden_sources.contains(&sha)
                {
                    db.execute(
                        "UPDATE hidden_guids SET source_sha256 = ?1 WHERE guid = ?2",
                        params![sha, row.2],
                    )
                    .map_err(|e| ScreensaverError::Storage(format!("upgrade hidden photo: {e}")))?;
                    hidden_sources.insert(sha);
                }
                continue;
            }
            if !enabled_ids.contains(&row.0) || (cached_only && source.is_none() && row.9.is_none()) {
                continue;
            }
            let raw_people = serde_json::from_str::<Vec<String>>(&row.11).unwrap_or_default();
            let people = sanitize_people_list(&raw_people);
            // A peer may lack the person tag. Inspect both copies before selection.
            if !hidden_people.is_empty()
                && people
                    .iter()
                    .any(|name| hidden_people.contains(&name.to_ascii_lowercase()))
            {
                if let Some(sha) = source {
                    hidden_sources.insert(sha);
                }
                continue;
            }
            if let Some(sha) = source {
                managed.insert(row.2.clone(), sha);
            }
            let asset_path = row
                .9
                .as_deref()
                .map(|sha| self.assets_dir.join(format!("{sha}.jpg")))
                .filter(|p| p.is_file())
                .or_else(|| {
                    // Companion-synced albums are already EXIF-stripped and downscaled on upload;
                    // read directly from `local_path` when evicted from the 64 MiB remote-album cache
                    // so manual swipes never block re-encoding JPEGs on CPU.
                    (!cached_only && row.0.starts_with("companion_"))
                        .then(|| row.12.as_deref().map(PathBuf::from))
                        .flatten()
                        .filter(|p| p.is_file())
                })
                .unwrap_or_default();
            let shown = dirty
                .as_ref()
                .and_then(|d| d.get(&(row.0.clone(), row.2.clone())))
                .copied()
                .unwrap_or(row.14);
            let focal_source = sanitize_focal_source(Some(&row.13))
                .unwrap_or_else(|| FOCAL_SOURCE_DEFAULT.to_string());
            let photo = ScheduledPhotoCandidate {
                album_id: row.0,
                album_label: row.1,
                guid: row.2,
                caption: sanitize_loaded_caption(row.3),
                taken_at_epoch: row.4,
                width: row.5,
                height: row.6,
                focal_x: sanitize_focal_coord(row.7).unwrap_or(0.5),
                focal_y: sanitize_focal_coord(row.8)
                    .unwrap_or_else(|| default_focal_y_for_dimensions(row.5, row.6)),
                focal_source,
                asset_path,
                years_ago: None,
                location_label: sanitize_coarse_location(&row.10),
                people,
            };
            photos.push((shown, photo));
        }
        if !hidden_sources.is_empty() {
            photos.retain(|(_, p)| managed.get(&p.guid).is_none_or(|s| !hidden_sources.contains(s)));
        }
        Ok(RotationCandidates { photos, managed })
    }

    pub fn focal_coverage_summary(&self) -> FocalCoverageSummary {
        let mut summary = FocalCoverageSummary::default();
        let db = self.db.lock().unwrap();
        let Ok(mut stmt) = db.prepare("SELECT focal_source, COUNT(*) FROM photos GROUP BY focal_source") else {
            return summary;
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
            return summary;
        };
        for (src, count) in rows.flatten() {
            let n = count.max(0) as usize;
            summary.total = summary.total.saturating_add(n);
            match src.as_str() {
                FOCAL_SOURCE_VISION_FACE => summary.vision_face = summary.vision_face.saturating_add(n),
                FOCAL_SOURCE_VISION_ATTENTION => summary.vision_attention = summary.vision_attention.saturating_add(n),
                FOCAL_SOURCE_VISION_DEFAULT => summary.vision_default = summary.vision_default.saturating_add(n),
                FOCAL_SOURCE_MANUAL => summary.manual = summary.manual.saturating_add(n),
                FOCAL_SOURCE_SALIENCY => summary.saliency = summary.saliency.saturating_add(n),
                _ => summary.default = summary.default.saturating_add(n),
            }
        }
        summary
    }

    pub fn on_this_day_priority(&self) -> bool {
        *self.on_this_day_priority.lock().unwrap()
    }

    pub fn set_on_this_day_priority(
        &self,
        enabled: bool,
        album_mix: &str,
    ) -> Result<(), ScreensaverError> {
        self.rebuild_scheduler_with_on_this_day(album_mix, enabled)
    }

    pub fn rebuild_scheduler(&self, album_mix: &str) -> Result<(), ScreensaverError> {
        let on_this_day = *self.on_this_day_priority.lock().unwrap();
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day)
    }

    pub fn rebuild_scheduler_with_on_this_day(
        &self,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<(), ScreensaverError> {
        *self.on_this_day_priority.lock().unwrap() = on_this_day_priority;
        let mut candidates = self.load_rotation_candidates(false)?;
        if !candidates.photos.is_empty() {
            let cov = self.focal_coverage_summary();
            tracing::info!(
                event = "screensaver_focal_coverage",
                total = cov.total,
                vision_face = cov.vision_face,
                vision_attention = cov.vision_attention,
                vision_default = cov.vision_default,
                manual = cov.manual,
                saliency = cov.saliency,
                default = cov.default,
                "screensaver scheduler focal coverage rebuilt"
            );
        }
        let mut pb = self.playback.lock().unwrap();
        candidates.select(&pb.selected_albums);
        pb.managed = candidates.managed;
        pb.scheduler.rebuild_with_options(
            candidates.photos.into_iter().map(|(_, photo)| photo).collect(),
            &[],
            &HashSet::new(),
            album_mix,
            on_this_day_priority,
            None,
        );
        Ok(())
    }

    pub fn add_album(
        &self,
        label: &str,
        url_or_token: &str,
        kind: Option<&str>,
    ) -> Result<AlbumSummary, ScreensaverError> {
        let mut source = Self::album_source(label, url_or_token, kind)?;
        let base = make_album_id(source.label());
        let id = {
            // Serialize allocation with persistence. A repeated submission must find its
            // own source even if a lower-numbered album has since been deleted.
            let mut dynamic = self.dynamic_albums.lock().unwrap();
            let sources = self.config.sources.iter().chain(dynamic.iter()).chain(&self.demo_sources);
            let existing = sources.clone().find(|other| {
                other.label() == source.label() && other.same_source(&source)
            });
            if let Some(existing) = existing {
                existing.id().to_string()
            } else {
                let taken: HashSet<_> = sources.map(ScreensaverSourceConfig::id).collect();
                let mut id = base.clone();
                let mut suffix = 2;
                while taken.contains(id.as_str()) {
                    id = format!("{base}-{suffix}");
                    suffix += 1;
                }
                match &mut source {
                    ScreensaverSourceConfig::IcloudSharedAlbum { id: key, .. }
                    | ScreensaverSourceConfig::GooglePhotosSharedAlbum { id: key, .. }
                    | ScreensaverSourceConfig::LocalFolder { id: key, .. }
                    | ScreensaverSourceConfig::HttpPlugin { id: key, .. } => *key = id.clone(),
                }
                let mut updated = dynamic.clone();
                updated.push(source);
                save_dynamic_albums(&self.albums_file, &updated)?;
                *dynamic = updated;
                id
            }
        };
        self.sync_album_metadata_rows()?;
        self.list_albums()?
            .into_iter()
            .find(|a| a.id == id)
            .ok_or(ScreensaverError::AlbumNotFound(id))
    }

    fn album_source(
        label: &str,
        url_or_token: &str,
        kind: Option<&str>,
    ) -> Result<ScreensaverSourceConfig, ScreensaverError> {
        let kind_str = infer_album_kind(url_or_token, kind);
        let raw_label = sanitize_text(label, 64).trim().to_string();
        let clean_label = if raw_label.is_empty() {
            match kind_str.as_str() {
                "icloud" | "icloud_shared_album" => "iCloud Shared Album".to_string(),
                "google_photos" | "google_photos_shared_album" => "Google Photos Album".to_string(),
                "local" | "local_folder" => "Local Album".to_string(),
                _ => "Shared Album".to_string(),
            }
        } else {
            raw_label
        };

        // QR imports stage the manifest and assets before persistence and need a fresh
        // identifier for rollback. Direct add_album allocates the final ID under lock.
        let id = format!(
            "{}-{}",
            make_album_id(&clean_label),
            &sha256_hex(Uuid::new_v4().as_bytes())[..6],
        );
        Ok(match kind_str.as_str() {
            "icloud" | "icloud_shared_album" => {
                let token = parse_icloud_shared_album_token(url_or_token)?;
                ScreensaverSourceConfig::IcloudSharedAlbum {
                    id: id.clone(),
                    label: clean_label,
                    token,
                    enabled: true,
                    priority: default_priority_icloud(),
                    poll_minutes: DEFAULT_POLL_MINUTES,
                }
            }
            "google_photos" | "google_photos_shared_album" => {
                let share_url = parse_google_photos_share_url(url_or_token)?;
                ScreensaverSourceConfig::GooglePhotosSharedAlbum {
                    id: id.clone(),
                    label: clean_label,
                    share_url,
                    enabled: true,
                    priority: default_priority_google_photos(),
                    poll_minutes: DEFAULT_POLL_MINUTES,
                }
            }
            "local" | "local_folder" => {
                let path = PathBuf::from(url_or_token.trim());
                if !path.is_dir() {
                    return Err(ScreensaverError::InvalidSource(
                        "local_folder path must be an existing directory".into(),
                    ));
                }
                ScreensaverSourceConfig::LocalFolder {
                    id: id.clone(),
                    label: clean_label,
                    path,
                    enabled: true,
                    priority: default_priority_local(),
                }
            }
            "http_plugin" | "plugin" => {
                let candidate = extract_link_candidate(url_or_token)
                    .ok_or_else(|| ScreensaverError::InvalidSource("invalid endpoint url".into()))?;
                let parsed = Url::parse(&candidate)
                    .map_err(|_| ScreensaverError::InvalidSource("invalid endpoint url".into()))?;
                validate_plugin_url(&parsed, true)?;
                ScreensaverSourceConfig::HttpPlugin {
                    id: id.clone(),
                    label: clean_label,
                    endpoint: candidate.trim_end_matches('/').to_string(),
                    bearer_token: None,
                    enabled: true,
                    priority: default_priority_plugin(),
                    poll_minutes: DEFAULT_POLL_MINUTES,
                }
            }
            other => {
                return Err(ScreensaverError::InvalidSource(format!(
                    "unsupported album kind '{other}'"
                )));
            }
        })
    }

    fn persist_album(&self, source: ScreensaverSourceConfig) -> Result<(), ScreensaverError> {
        {
            let mut dyn_albs = self.dynamic_albums.lock().unwrap();
            let mut updated = dyn_albs.clone();
            updated.retain(|a| a.id() != source.id());
            updated.push(source);
            save_dynamic_albums(&self.albums_file, &updated)?;
            *dyn_albs = updated;
        }
        self.sync_album_metadata_rows()
    }

    pub(crate) fn ensure_companion_local_album(
        &self,
        id: &str,
        label: &str,
        path: PathBuf,
    ) -> Result<AlbumSummary, ScreensaverError> {
        let clean_label = sanitize_text(label, 64).trim().to_string();
        let label = if clean_label.is_empty() {
            id.to_string()
        } else {
            clean_label
        };
        if !path.is_dir() {
            return Err(ScreensaverError::InvalidSource(
                "companion album folder must exist".into(),
            ));
        }
        {
            let mut dyn_albs = self.dynamic_albums.lock().unwrap();
            let needs_update = !dyn_albs.iter().any(|existing| {
                matches!(
                    existing,
                    ScreensaverSourceConfig::LocalFolder {
                        id: eid,
                        label: elabel,
                        path: epath,
                        enabled: true,
                        ..
                    } if eid == id && elabel == &label && epath == &path
                )
            });
            if needs_update {
                dyn_albs.retain(|a| a.id() != id);
                dyn_albs.push(ScreensaverSourceConfig::LocalFolder {
                    id: id.to_string(),
                    label,
                    path,
                    enabled: true,
                    priority: default_priority_local(),
                });
                save_dynamic_albums(&self.albums_file, &dyn_albs)?;
            }
        }
        self.sync_album_metadata_rows()?;
        self.list_albums()?
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| ScreensaverError::AlbumNotFound(id.to_string()))
    }

    pub fn remove_album(&self, album_id: &str) -> Result<bool, ScreensaverError> {
        let existed_dynamic = {
            let mut dyn_albs = self.dynamic_albums.lock().unwrap();
            let before = dyn_albs.len();
            dyn_albs.retain(|a| a.id() != album_id);
            let removed = dyn_albs.len() < before;
            if removed {
                save_dynamic_albums(&self.albums_file, &dyn_albs)?;
            }
            removed
        };

        let stale_shas: Vec<String> = {
            let mut db = self.db.lock().unwrap();
            let tx = db
                .transaction()
                .map_err(|e| ScreensaverError::Storage(format!("begin remove tx: {e}")))?;
            let shas: Vec<String> = {
                let mut stmt = tx
                    .prepare("SELECT asset_sha256 FROM photos WHERE album_id = ?1 AND asset_sha256 IS NOT NULL")
                    .map_err(|e| ScreensaverError::Storage(format!("query album shas: {e}")))?;
                stmt.query_map(params![album_id], |r| r.get::<_, String>(0))
                    .map_err(|e| ScreensaverError::Storage(format!("map album shas: {e}")))?
                    .filter_map(Result::ok)
                    .collect()
            };
            let deleted_rows = tx
                .execute("DELETE FROM photos WHERE album_id = ?1", params![album_id])
                .map_err(|e| ScreensaverError::Storage(format!("delete album photos: {e}")))?;
            let deleted_album = tx
                .execute("DELETE FROM albums WHERE album_id = ?1", params![album_id])
                .map_err(|e| ScreensaverError::Storage(format!("delete album row: {e}")))?;
            tx.commit()
                .map_err(|e| ScreensaverError::Storage(format!("commit remove tx: {e}")))?;
            if !existed_dynamic && deleted_rows == 0 && deleted_album == 0 {
                return Ok(false);
            }
            shas
        };

        self.cleanup_unreferenced_shas(stale_shas)?;
        {
            let mut pb = self.playback.lock().unwrap();
            pb.selected_albums.retain(|id| id != album_id);
        }
        self.rebuild_scheduler(&self.config.album_mix)?;
        Ok(true)
    }

    pub fn set_selected_albums(
        &self,
        album_ids: Vec<String>,
        album_mix: &str,
    ) -> Result<Vec<String>, ScreensaverError> {
        let on_this_day = *self.on_this_day_priority.lock().unwrap();
        self.set_selected_albums_with_on_this_day(album_ids, album_mix, on_this_day)
    }

    pub fn set_selected_albums_with_on_this_day(
        &self,
        album_ids: Vec<String>,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<Vec<String>, ScreensaverError> {
        let valid_ids: HashSet<String> = self
            .all_sources()
            .into_iter()
            .map(|s| s.id().to_string())
            .collect();
        for id in &album_ids {
            if !valid_ids.contains(id) {
                return Err(ScreensaverError::AlbumNotFound(id.clone()));
            }
        }
        let serialized = serde_json::to_string(&album_ids)
            .map_err(|e| ScreensaverError::Storage(format!("serialize selected_albums: {e}")))?;
        {
            let db = self.db.lock().unwrap();
            db.execute(
                "INSERT INTO metadata (key, value) VALUES ('selected_albums', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![serialized],
            )
            .map_err(|e| ScreensaverError::Storage(format!("persist selected_albums: {e}")))?;
        }
        {
            let mut pb = self.playback.lock().unwrap();
            pb.selected_albums = album_ids.clone();
        }
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        Ok(album_ids)
    }

    pub fn start(
        &self,
        album_id: Option<&str>,
        style: Option<&str>,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
    ) -> Result<Option<SlidePresentation>, ScreensaverError> {
        let on_this_day = *self.on_this_day_priority.lock().unwrap();
        self.start_with_on_this_day(
            album_id,
            style,
            portrait_screen,
            default_style,
            album_mix,
            on_this_day,
        )
    }

    pub fn start_with_on_this_day(
        &self,
        album_id: Option<&str>,
        style: Option<&str>,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<Option<SlidePresentation>, ScreensaverError> {
        if let Some(st) = style {
            let norm = st.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "memories" | "diptych" | "classic") {
                return Err(ScreensaverError::InvalidSource(
                    "style must be memories, diptych, or classic".into(),
                ));
            }
        }
        if let Some(alb) = album_id {
            self.set_selected_albums_with_on_this_day(
                vec![alb.to_string()],
                album_mix,
                on_this_day_priority,
            )?;
        } else {
            let prev_otd = *self.on_this_day_priority.lock().unwrap();
            if prev_otd != on_this_day_priority {
                self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
            }
        }

        let effective_style = style
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| default_style.to_string());

        let slide = {
            let mut pb = self.playback.lock().unwrap();
            pb.active = true;
            pb.paused = false;
            if style.is_some() || pb.style_override.is_some() {
                pb.scheduler.upcoming = None;
            }
            pb.style_override = style.map(|s| s.trim().to_ascii_lowercase());
            if album_id.is_none()
                && style.is_none()
                && let Some(cur) = pb.scheduler.current_presentation().cloned()
            {
                Some(cur)
            } else {
                pb.scheduler.next_presentation(portrait_screen, &effective_style)
            }
        };
        if let Some(ref s) = slide {
            self.mark_slide_shown(s);
        }
        Ok(slide)
    }

    pub fn stop(&self) {
        {
            let mut pb = self.playback.lock().unwrap();
            pb.active = false;
            pb.paused = false;
            pb.style_override = None;
            pb.scheduler.upcoming = None;
        }
        self.flush_shown_timestamps();
    }

    /// Execute `f` with the live Photo Frame `active` state while holding `self.playback` so
    /// `start` cannot activate Photo Frame and select a slide before `f` returns. `f` must be
    /// synchronous and non-blocking.
    pub fn with_playback_active_locked<R>(&self, f: impl FnOnce(bool) -> R) -> R {
        let pb = self.playback.lock().unwrap();
        f(pb.active)
    }

    pub fn set_paused(&self, paused: Option<bool>) -> bool {
        let mut pb = self.playback.lock().unwrap();
        let next = paused.unwrap_or(!pb.paused);
        pb.paused = next;
        next
    }

    pub fn current_presentation(&self) -> Option<SlidePresentation> {
        let pb = self.playback.lock().unwrap();
        pb.scheduler.current_presentation().cloned()
    }

    /// Read-only representatives from the same selected, deduplicated, privacy-filtered pool
    /// used for playback. Never reserve a slide, fetch an asset, or mark a photo as shown.
    pub fn album_cover_paths(&self, limit: usize) -> Vec<(String, PathBuf)> {
        let pb = self.playback.lock().unwrap();
        let mut seen = HashSet::new();
        pb.scheduler.pool.iter()
            .filter(|photo| !photo.asset_path.as_os_str().is_empty() && seen.insert(&photo.album_id))
            .take(limit)
            .map(|photo| (photo.album_id.clone(), photo.asset_path.clone()))
            .collect()
    }

    /// Targeted metadata-only focal point update for already-indexed photos: updates SQLite
    /// `photos` focal columns in a single transaction and refreshes the live in-memory
    /// `PhotoScheduler` pool and history (including `history[0]` / current slide) without
    /// scanning JPEGs on disk.
    ///
    /// Returns the number of sanitized updates that matched an existing SQLite row in `album_id`.
    pub fn update_photo_focal_points(
        &self,
        album_id: &str,
        updates: &[PhotoFocalUpdate],
    ) -> Result<usize, ScreensaverError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut sanitized: Vec<(&str, f32, f32, String)> = Vec::with_capacity(updates.len());
        for u in updates {
            let guid = u.guid.trim();
            if guid.is_empty() {
                continue;
            }
            let (Some(fx), Some(fy)) = (
                sanitize_focal_coord(u.focal_x),
                sanitize_focal_coord(u.focal_y),
            ) else {
                continue;
            };
            let Some(src) = sanitize_focal_source(Some(&u.focal_source)) else {
                continue;
            };
            sanitized.push((guid, fx, fy, src));
        }
        if sanitized.is_empty() {
            return Ok(0);
        }

        let mut matched_rows = 0usize;
        {
            let mut db = self.db.lock().unwrap();
            let tx = db
                .transaction()
                .map_err(|e| ScreensaverError::Storage(format!("begin focal update tx: {e}")))?;
            {
                let mut stmt = tx
                    .prepare(
                        "UPDATE photos
                         SET focal_x = ?1, focal_y = ?2, focal_source = ?3
                         WHERE album_id = ?4 AND guid = ?5",
                    )
                    .map_err(|e| {
                        ScreensaverError::Storage(format!("prepare focal update stmt: {e}"))
                    })?;
                for (guid, fx, fy, src) in &sanitized {
                    let changed = stmt
                        .execute(params![*fx, *fy, src.as_str(), album_id, *guid])
                        .map_err(|e| {
                            ScreensaverError::Storage(format!("update photo focal row: {e}"))
                        })?;
                    if changed > 0 {
                        matched_rows += 1;
                    }
                }
            }
            tx.commit()
                .map_err(|e| ScreensaverError::Storage(format!("commit focal update tx: {e}")))?;
        }

        if matched_rows > 0 {
            let mut pb = self.playback.lock().unwrap();
            for (guid, fx, fy, src) in &sanitized {
                pb.scheduler
                    .update_photo_focal(album_id, *guid, *fx, *fy, src.as_str());
            }
        }

        Ok(matched_rows)
    }

    /// Backfill coarse locations by album and GUID or exact local filename. Read the
    /// index once per album, never the JPEGs. Only publish after the transaction commits.
    pub fn update_photo_locations(
        &self,
        updates: &[(String, String, Option<String>, Option<String>)],
    ) -> usize {
        let mut by_album = HashMap::<&str, HashMap<&str, String>>::new();
        for (album, key, city, country) in updates {
            let label = resolve_meta_location(None, None, city.as_deref(), country.as_deref());
            if !key.is_empty() && !label.is_empty() {
                by_album.entry(album).or_default().insert(key, label);
            }
        }
        if by_album.is_empty() {
            return 0;
        }
        let mut matched = HashMap::<&str, HashMap<String, String>>::new();
        let result = (|| -> rusqlite::Result<()> {
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            {
                let mut read = tx.prepare("SELECT guid, local_path FROM photos WHERE album_id = ?1")?;
                let mut write = tx.prepare(
                    "UPDATE photos SET location_label = ?1 WHERE album_id = ?2 AND guid = ?3",
                )?;
                for (album, labels) in by_album {
                    let mut rows = read.query([album])?;
                    while let Some(row) = rows.next()? {
                        let guid: String = row.get(0)?;
                        let path: Option<String> = row.get(1)?;
                        let label = labels.get(guid.as_str()).or_else(|| {
                            let name = Path::new(path.as_deref()?).file_name()?.to_str()?;
                            labels.get(name)
                        });
                        if let Some(label) = label {
                            matched.entry(album).or_default().insert(guid, label.clone());
                        }
                    }
                    if let Some(photos) = matched.get(album) {
                        for (guid, label) in photos {
                            write.execute(params![label, album, guid])?;
                        }
                    }
                }
            }
            tx.commit()
        })();
        if result.is_err() {
            tracing::warn!(event = "screensaver_location_update_failed", "location batch rolled back");
            return 0;
        }
        let count = matched.values().map(HashMap::len).sum::<usize>();
        if count == 0 {
            return 0;
        }
        let lookup = |album: &str, guid: &str| matched.get(album)?.get(guid);
        let mut pb = self.playback.lock().unwrap();
        let scheduler = &mut pb.scheduler;
        for candidate in &mut scheduler.pool {
            if let Some(label) = lookup(&candidate.album_id, &candidate.guid) {
                candidate.location_label.clone_from(label);
            }
        }
        for pres in &mut scheduler.history {
            for photo in std::iter::once(&mut pres.primary).chain(pres.secondary.as_mut()) {
                if let Some(label) = lookup(&photo.album_id, &photo.guid) {
                    photo.location_label.clone_from(label);
                }
            }
        }
        scheduler.upcoming = None;
        tracing::info!(event = "screensaver_locations_updated", count, "photo locations updated");
        count
    }

    /// Resolve both directions under one lock, without recording either as shown.
    pub fn peek_neighbors(
        &self,
        portrait_screen: bool,
        default_style: &str,
    ) -> (Option<SlidePresentation>, Option<SlidePresentation>) {
        let mut pb = self.playback.lock().unwrap();
        let style = pb.style_override.clone();
        (
            pb.scheduler.peek_prev_presentation(),
            pb.scheduler.ensure_next_presentation(
                portrait_screen, style.as_deref().unwrap_or(default_style),
            ),
        )
    }

    pub fn next_slide(&self, portrait_screen: bool, default_style: &str) -> Option<SlidePresentation> {
        let slide = {
            let mut pb = self.playback.lock().unwrap();
            let style = pb
                .style_override
                .clone()
                .unwrap_or_else(|| default_style.to_string());
            pb.scheduler.next_presentation(portrait_screen, &style)
        };
        if let Some(ref s) = slide {
            self.mark_slide_shown(s);
        }
        slide
    }

    pub fn prev_slide(&self) -> Option<SlidePresentation> {
        let slide = {
            let mut pb = self.playback.lock().unwrap();
            pb.scheduler.prev_presentation()
        };
        if let Some(ref s) = slide {
            self.mark_slide_shown(s);
        }
        slide
    }

    /// Clears any session style override and, when the screensaver is currently running,
    /// immediately transitions the visible presentation to match `new_style`
    /// (`classic` = single photo, `diptych` = split, `memories` = auto).
    pub fn apply_style_change(
        &self,
        portrait_screen: bool,
        new_style: &str,
    ) -> Option<SlidePresentation> {
        let norm = new_style.trim().to_ascii_lowercase();
        let slide = {
            let mut pb = self.playback.lock().unwrap();
            pb.style_override = None;
            pb.scheduler.upcoming = None;
            if !pb.active {
                return None;
            }
            if let Some(cur_guid) = pb
                .scheduler
                .current_presentation()
                .map(|p| p.primary.guid.clone())
            {
                pb.scheduler.present_guid(&cur_guid, portrait_screen, &norm)
            } else {
                pb.scheduler.next_presentation(portrait_screen, &norm)
            }
        };
        if let Some(ref s) = slide {
            self.mark_slide_shown(s);
        }
        slide
    }

    pub fn hidden_count(&self) -> usize {
        let db = self.db.lock().unwrap();
        db.query_row("SELECT COUNT(*) FROM hidden_guids", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    pub fn hidden_people_list(&self) -> Vec<String> {
        let db = self.db.lock().unwrap();
        let Ok(mut stmt) = db.prepare(
            "SELECT display_name FROM hidden_people ORDER BY hidden_at_epoch DESC, display_name ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    }

    pub fn resolve_album_fuzzy(&self, query: &str) -> Option<AlbumSummary> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return None;
        }
        let albums = self.list_albums().ok()?;
        let find_match = |only_enabled: bool| -> Option<AlbumSummary> {
            albums
                .iter()
                .find(|a| {
                    (!only_enabled || a.enabled)
                        && (a.id.eq_ignore_ascii_case(&q) || a.label.eq_ignore_ascii_case(&q))
                })
                .cloned()
                .or_else(|| {
                    albums
                        .iter()
                        .find(|a| {
                            (!only_enabled || a.enabled)
                                && (a.label.to_ascii_lowercase().contains(&q)
                                    || a.id.to_ascii_lowercase().contains(&q))
                        })
                        .cloned()
                })
        };
        find_match(true).or_else(|| find_match(false))
    }

    pub fn prompt_summary_line(&self, settings: &crate::state::DeviceSettings) -> Option<String> {
        let albums = self.list_albums().ok()?;
        if albums.is_empty() {
            return None;
        }
        let album_labels = albums
            .iter()
            .map(|a| sanitize_text(&a.label, 40))
            .collect::<Vec<_>>()
            .join(", ");
        let pb = self.playback.lock().unwrap();
        let otd_count = if settings.screensaver_on_this_day {
            pb.scheduler.on_this_day_count()
        } else {
            0
        };
        let state_part = if pb.active {
            if let Some(cur) = pb.scheduler.current_presentation() {
                let slide_name = if !cur.primary.caption.is_empty() {
                    cur.primary.caption.as_str()
                } else {
                    cur.primary.album_label.as_str()
                };
                let diptych = cur.secondary.is_some();
                if cur.primary.location_label.is_empty() {
                    format!(
                        "active (slide='{}', diptych={}, paused={})",
                        sanitize_text(slide_name, 48),
                        diptych,
                        pb.paused
                    )
                } else {
                    format!(
                        "active (slide='{}', location='{}', diptych={}, paused={})",
                        sanitize_text(slide_name, 48),
                        sanitize_text(&cur.primary.location_label, 48),
                        diptych,
                        pb.paused
                    )
                }
            } else {
                format!("active (paused={})", pb.paused)
            }
        } else {
            "idle".to_string()
        };
        Some(format!(
            "{state_part} | albums=[{album_labels}] | on_this_day={otd_count}"
        ))
    }

    pub fn hide_current(
        &self,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
    ) -> Result<(Option<String>, Option<SlidePresentation>), ScreensaverError> {
        let on_this_day = *self.on_this_day_priority.lock().unwrap();
        self.hide_current_with_on_this_day(portrait_screen, default_style, album_mix, on_this_day)
    }

    pub fn hide_current_with_on_this_day(
        &self,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<(Option<String>, Option<SlidePresentation>), ScreensaverError> {
        let (hidden, next) = self.hide_current_slot_with_on_this_day(
            "primary",
            portrait_screen,
            default_style,
            album_mix,
            on_this_day_priority,
        )?;
        Ok((hidden.into_iter().next(), next))
    }

    pub fn hide_current_slot_with_on_this_day(
        &self,
        slot: &str,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<(Vec<String>, Option<SlidePresentation>), ScreensaverError> {
        let norm_slot = slot.trim().to_ascii_lowercase();
        let (target_guids, sources) = {
            let pb = self.playback.lock().unwrap();
            let Some(cur) = pb.scheduler.current_presentation() else {
                return Ok((Vec::new(), None));
            };
            let targets = match norm_slot.as_str() {
                "" | "primary" | "left" => vec![cur.primary.guid.clone()],
                "secondary" | "right" => {
                    if let Some(sec) = &cur.secondary {
                        vec![sec.guid.clone()]
                    } else {
                        vec![cur.primary.guid.clone()]
                    }
                }
                "both" => {
                    let mut v = vec![cur.primary.guid.clone()];
                    if let Some(sec) = &cur.secondary
                        && sec.guid != cur.primary.guid
                    {
                        v.push(sec.guid.clone());
                    }
                    v
                }
                other => {
                    return Err(ScreensaverError::InvalidSource(format!(
                        "slot must be left, right, both, primary, or secondary (got '{other}')"
                    )));
                }
            };
            let sources: Vec<_> = targets.iter().map(|g| pb.managed.get(g).cloned()).collect();
            (targets, sources)
        };
        if target_guids.is_empty() {
            return Ok((Vec::new(), None));
        }
        let now = now_epoch();
        {
            let mut db = self.db.lock().unwrap();
            let tx = db
                .transaction()
                .map_err(|e| ScreensaverError::Storage(format!("begin hide tx: {e}")))?;
            for (guid, source) in target_guids.iter().zip(sources) {
                tx.execute(
                    "INSERT INTO hidden_guids (guid, hidden_at_epoch, source_sha256) VALUES (?1, ?2, ?3)
                     ON CONFLICT(guid) DO UPDATE SET hidden_at_epoch = excluded.hidden_at_epoch,
                                                     source_sha256 = excluded.source_sha256",
                    params![guid, now, source],
                )
                .map_err(|e| ScreensaverError::Storage(format!("record hidden guid: {e}")))?;
            }
            tx.commit()
                .map_err(|e| ScreensaverError::Storage(format!("commit hide tx: {e}")))?;
        }
        {
            let mut pb = self.playback.lock().unwrap();
            pb.last_hidden_stack.push(target_guids.clone());
            if pb.last_hidden_stack.len() > MAX_LAST_HIDDEN_BATCHES {
                pb.last_hidden_stack.remove(0);
            }
        }
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        let next = if self.playback.lock().unwrap().active {
            self.next_slide(portrait_screen, default_style)
        } else {
            None
        };
        Ok((target_guids, next))
    }

    pub fn unhide_last_with_on_this_day(
        &self,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<(Vec<String>, Option<SlidePresentation>), ScreensaverError> {
        let batch = {
            let mut pb = self.playback.lock().unwrap();
            pb.last_hidden_stack.pop()
        };
        let keys: Vec<String> = match batch {
            Some(guids) if !guids.is_empty() => guids,
            _ => {
                let db = self.db.lock().unwrap();
                db.query_row(
                    "SELECT guid FROM hidden_guids ORDER BY hidden_at_epoch DESC, rowid DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| ScreensaverError::Storage(format!("query last hidden guid: {e}")))?
                .into_iter()
                .collect()
            }
        };
        if keys.is_empty() {
            return Ok((Vec::new(), None));
        }
        let mut sources = Vec::with_capacity(keys.len());
        {
            let mut db = self.db.lock().unwrap();
            let tx = db
                .transaction()
                .map_err(|e| ScreensaverError::Storage(format!("begin unhide tx: {e}")))?;
            for key in &keys {
                let source = tx
                    .query_row(
                        "DELETE FROM hidden_guids WHERE guid = ?1 RETURNING source_sha256",
                        params![key],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .map_err(|e| ScreensaverError::Storage(format!("delete hidden guid: {e}")))?;
                sources.push(source.flatten());
            }
            tx.commit()
                .map_err(|e| ScreensaverError::Storage(format!("commit unhide tx: {e}")))?;
        }
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        let (to_restore, slide) = {
            let mut pb = self.playback.lock().unwrap();
            let restored: Vec<_> = keys
                .iter()
                .zip(sources)
                .map(|(guid, source)| {
                    if let Some(sha) = source.as_ref()
                        && let Some(photo) = pb.scheduler.pool.iter()
                            .find(|p| pb.managed.get(&p.guid) == Some(sha))
                    {
                        return photo.guid.clone();
                    }
                    guid.to_string()
                })
                .collect();
            let slide = if pb.active {
                let style = pb
                    .style_override
                    .clone()
                    .unwrap_or_else(|| default_style.to_string());
                pb.scheduler
                    .present_guid(&restored[0], portrait_screen, &style)
            } else {
                None
            };
            (restored, slide)
        };
        if let Some(ref s) = slide {
            self.mark_slide_shown(s);
        }
        Ok((to_restore, slide))
    }

    pub fn restore_all_hidden_with_on_this_day(
        &self,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<usize, ScreensaverError> {
        let deleted = {
            let db = self.db.lock().unwrap();
            db.execute("DELETE FROM hidden_guids", [])
                .map_err(|e| ScreensaverError::Storage(format!("clear hidden guids: {e}")))?
        };
        {
            let mut pb = self.playback.lock().unwrap();
            pb.last_hidden_stack.clear();
        }
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        Ok(deleted)
    }

    pub fn hide_person(
        &self,
        name: &str,
        portrait_screen: bool,
        default_style: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<(String, Option<SlidePresentation>), ScreensaverError> {
        let clean = sanitize_person_name(name);
        if clean.is_empty() {
            return Err(ScreensaverError::InvalidSource(
                "person name cannot be empty".into(),
            ));
        }
        let key = clean.to_ascii_lowercase();
        {
            let db = self.db.lock().unwrap();
            db.execute(
                "INSERT INTO hidden_people (person_key, display_name, hidden_at_epoch) VALUES (?1, ?2, ?3)
                 ON CONFLICT(person_key) DO UPDATE SET
                   display_name = excluded.display_name,
                   hidden_at_epoch = excluded.hidden_at_epoch",
                params![key, clean, now_epoch()],
            )
            .map_err(|e| ScreensaverError::Storage(format!("record hidden person: {e}")))?;
        }
        self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        let next = if self.playback.lock().unwrap().active {
            self.next_slide(portrait_screen, default_style)
        } else {
            None
        };
        Ok((clean, next))
    }

    pub fn unhide_person(
        &self,
        name: &str,
        album_mix: &str,
        on_this_day_priority: bool,
    ) -> Result<bool, ScreensaverError> {
        let clean = sanitize_person_name(name);
        if clean.is_empty() {
            return Err(ScreensaverError::InvalidSource(
                "person name cannot be empty".into(),
            ));
        }
        let key = clean.to_ascii_lowercase();
        let removed = {
            let db = self.db.lock().unwrap();
            db.execute("DELETE FROM hidden_people WHERE person_key = ?1", params![key])
                .map_err(|e| ScreensaverError::Storage(format!("delete hidden person: {e}")))?
                > 0
        };
        if removed {
            self.rebuild_scheduler_with_on_this_day(album_mix, on_this_day_priority)?;
        }
        Ok(removed)
    }

    /// Speculative work must never choose a fallback, mark a photo shown, or replace
    /// the active slide. Only patch a reservation that still matches the original.
    pub async fn hydrate_neighbor_slide(
        &self,
        mut pres: SlidePresentation,
    ) -> Option<SlidePresentation> {
        let original = pres.clone();
        for photo in std::iter::once(&mut pres.primary).chain(pres.secondary.as_mut()) {
            if !photo.asset_path.is_file() {
                let result = self.hydrate_slide_photo(photo).await;
                if photo.asset_path.starts_with(&self.assets_dir) {
                    let protect = [
                        (original.primary.album_id.as_str(), original.primary.guid.as_str()),
                        (photo.album_id.as_str(), photo.guid.as_str()),
                    ];
                    let _ = self.enforce_cache_budget_protecting(&protect);
                }
                result.ok()?;
            }
        }
        if pres != original {
            let mut pb = self.playback.lock().unwrap();
            let scheduler = &mut pb.scheduler;
            if let Some((_, _, next)) = &mut scheduler.upcoming
                && *next == original
            {
                *next = pres.clone();
            }
            for (idx, entry) in scheduler.history.iter_mut().enumerate() {
                if Some(idx) != scheduler.history_index && *entry == original {
                    *entry = pres.clone();
                }
            }
        }
        Some(pres)
    }

    pub async fn hydrate_slide(
        &self,
        mut pres: SlidePresentation,
        portrait_screen: bool,
        default_style: &str,
    ) -> Option<SlidePresentation> {
        let primary_cached = pres.primary.asset_path.is_file();
        let secondary_cached = pres
            .secondary
            .as_ref()
            .is_none_or(|s| s.asset_path.is_file());
        if primary_cached && secondary_cached {
            return Some(pres);
        }

        if !primary_cached {
            if let Err(err) = self.hydrate_slide_photo(&mut pres.primary).await {
                tracing::warn!(
                    album_id = %pres.primary.album_id,
                    guid = %pres.primary.guid,
                    error = %err,
                    "on-demand slide hydration failed for primary; using cached fallback"
                );
                let fallback = self.next_cached_fallback_slide(
                    portrait_screen,
                    default_style,
                    Some(&pres.primary.guid),
                );
                if let Some(ref fb) = fallback {
                    let mut pb = self.playback.lock().unwrap();
                    if pb
                        .scheduler
                        .current_presentation()
                        .is_some_and(|cur| cur.primary.guid == pres.primary.guid)
                    {
                        pb.scheduler.replace_current_presentation(fb.clone());
                    }
                }
                return fallback;
            }
            if pres.primary.asset_path.starts_with(&self.assets_dir) {
                let protect = [(
                    pres.primary.album_id.as_str(),
                    pres.primary.guid.as_str(),
                )];
                let _ = self.enforce_cache_budget_protecting(&protect);
            }
        }

        let mut downgraded = false;
        if let Some(sec) = pres.secondary.as_mut()
            && !sec.asset_path.is_file()
        {
            if let Err(err) = self.hydrate_slide_photo(sec).await {
                tracing::warn!(
                    album_id = %sec.album_id,
                    guid = %sec.guid,
                    error = %err,
                    "on-demand slide hydration failed for secondary; downgrading diptych to single"
                );
                downgraded = true;
            } else {
                if sec.asset_path.starts_with(&self.assets_dir) {
                    let protect = [
                        (pres.primary.album_id.as_str(), pres.primary.guid.as_str()),
                        (sec.album_id.as_str(), sec.guid.as_str()),
                    ];
                    let _ = self.enforce_cache_budget_protecting(&protect);
                }
                if !sec.asset_path.is_file() {
                    downgraded = true;
                }
            }
        }
        if downgraded {
            pres.layout = "single".to_string();
            pres.secondary = None;
        }

        {
            let mut pb = self.playback.lock().unwrap();
            pb.scheduler.update_cached_photo(
                &pres.primary.album_id,
                &pres.primary.guid,
                &pres.primary.asset_path,
                pres.primary.width,
                pres.primary.height,
                pres.primary.focal_x,
                pres.primary.focal_y,
                &pres.primary.focal_source,
            );
            if let Some(sec) = &pres.secondary {
                pb.scheduler.update_cached_photo(
                    &sec.album_id,
                    &sec.guid,
                    &sec.asset_path,
                    sec.width,
                    sec.height,
                    sec.focal_x,
                    sec.focal_y,
                    &sec.focal_source,
                );
            }
            if pb
                .scheduler
                .current_presentation()
                .is_some_and(|cur| cur.primary.guid == pres.primary.guid)
            {
                pb.scheduler.replace_current_presentation(pres.clone());
            }
        }

        Some(pres)
    }

    async fn hydrate_slide_photo(&self, photo: &mut SlidePhoto) -> Result<(), ScreensaverError> {
        if photo.asset_path.is_file() {
            return Ok(());
        }

        let (existing_cached, asset, shard_host, old_sha, db_focal) = {
            let db = self.db.lock().unwrap();
            let row: (
                String,
                String,
                i64,
                u32,
                u32,
                f32,
                f32,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
                String,
            ) = db
                .query_row(
                    "SELECT checksum, caption, taken_at_epoch, width, height, focal_x, focal_y,
                            asset_sha256, derivative_key, remote_url, local_path, location_label,
                            focal_source
                     FROM photos
                     WHERE album_id = ?1 AND guid = ?2",
                    params![photo.album_id, photo.guid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                            r.get(11)?,
                            r.get(12)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| ScreensaverError::Storage(format!("query photo for hydration: {e}")))?
                .ok_or_else(|| {
                    ScreensaverError::Storage(format!(
                        "photo {} in album {} not found in index",
                        photo.guid, photo.album_id
                    ))
                })?;

            let db_focal_source = sanitize_focal_source(Some(&row.12))
                .unwrap_or_else(|| FOCAL_SOURCE_DEFAULT.to_string());
            let db_fx = sanitize_focal_coord(row.5).unwrap_or(0.5);
            let db_fy = sanitize_focal_coord(row.6)
                .unwrap_or_else(|| default_focal_y_for_dimensions(row.3, row.4));

            let existing_cached = row.7.as_deref().and_then(|sha| {
                let p = self.assets_dir.join(format!("{sha}.jpg"));
                if p.is_file() {
                    Some((p, row.3, row.4, db_fx, db_fy, db_focal_source.clone()))
                } else {
                    None
                }
            });

            let shard_host: Option<String> = db
                .query_row(
                    "SELECT resolved_shard_host FROM albums WHERE album_id = ?1",
                    params![photo.album_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| ScreensaverError::Storage(format!("query album shard host: {e}")))?
                .flatten();

            let clean_loc = sanitize_coarse_location(&row.11);
            if photo.location_label.is_empty() && !clean_loc.is_empty() {
                photo.location_label = clean_loc.clone();
            }

            let asset = PhotoAsset {
                guid: photo.guid.clone(),
                checksum: row.0,
                caption: row.1,
                taken_at_epoch: row.2,
                width: row.3,
                height: row.4,
                media_type: "image".to_string(),
                location_label: clean_loc,
                derivative_id: row.8,
                local_path: row.10.map(PathBuf::from),
                plugin_url: row.9,
                people: photo.people.clone(),
                focal_x: Some(db_fx),
                focal_y: Some(db_fy),
                focal_source: Some(db_focal_source.clone()),
            };
            (
                existing_cached,
                asset,
                shard_host,
                row.7,
                (db_fx, db_fy, db_focal_source),
            )
        };

        if let Some((path, width, height, focal_x, focal_y, focal_source)) = existing_cached {
            photo.asset_path = path;
            photo.width = width;
            photo.height = height;
            photo.focal_x = focal_x;
            photo.focal_y = focal_y;
            photo.focal_source = focal_source;
            return Ok(());
        }

        if photo.album_id.starts_with("companion_")
            && let Some(local) = asset.local_path.as_ref().filter(|p| p.is_file())
        {
            photo.asset_path = local.clone();
            if photo.width == 0 && asset.width > 0 {
                photo.width = asset.width;
                photo.height = asset.height;
            }
            let (mut eff_fx, mut eff_fy, mut eff_src) = db_focal;
            if !is_client_authoritative_focal_source(&eff_src)
                && let Some(meta) = read_sibling_photo_meta(local)
                && let (Some(fx), Some(fy)) = (
                    meta.focal_x.and_then(sanitize_focal_coord),
                    meta.focal_y.and_then(sanitize_focal_coord),
                )
            {
                let src = sanitize_focal_source(meta.focal_source.as_deref())
                    .unwrap_or_else(|| FOCAL_SOURCE_SALIENCY.to_string());
                eff_fx = fx;
                eff_fy = fy;
                eff_src = src.clone();
                let db = self.db.lock().unwrap();
                let _ = db.execute(
                    "UPDATE photos SET focal_x = ?1, focal_y = ?2, focal_source = ?3 WHERE album_id = ?4 AND guid = ?5",
                    params![eff_fx, eff_fy, eff_src, photo.album_id, photo.guid],
                );
            }
            photo.focal_x = eff_fx;
            photo.focal_y = eff_fy;
            photo.focal_source = eff_src;
            return Ok(());
        }

        let src = self
            .all_sources()
            .into_iter()
            .find(|s| s.id() == photo.album_id && s.enabled())
            .ok_or_else(|| ScreensaverError::AlbumNotFound(photo.album_id.clone()))?;

        let provider = self.build_provider(&src, shard_host.as_deref())?;
        let mut results = provider
            .fetch_assets_batch(std::slice::from_ref(&asset), MAX_ASSET_BYTES)
            .await;
        let raw_bytes = match results.pop() {
            Some((_, Ok(bytes))) => bytes,
            Some((_, Err(err))) => return Err(err),
            None => {
                return Err(ScreensaverError::Network(format!(
                    "empty batch result for {}",
                    photo.guid
                )));
            }
        };

        let processed = tokio::task::spawn_blocking(move || {
            process_and_strip_photo(&raw_bytes, DEFAULT_MAX_LONG_EDGE)
        })
        .await
        .map_err(|e| ScreensaverError::Storage(format!("image worker join: {e}")))??;

        let final_path = self.assets_dir.join(format!("{}.jpg", processed.sha256));
        if !final_path.is_file() {
            let tmp_name = format!("{}.jpg.{}.tmp", processed.sha256, Uuid::new_v4().simple());
            let tmp_path = self.assets_dir.join(tmp_name);
            std::fs::write(&tmp_path, &processed.jpeg_bytes)
                .map_err(|e| ScreensaverError::Storage(format!("write hydrated asset: {e}")))?;
            if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
                let _ = std::fs::remove_file(&tmp_path);
                if !final_path.is_file() {
                    return Err(ScreensaverError::Storage(format!("rename hydrated asset: {e}")));
                }
            }
        }

        let (eff_fx, eff_fy, eff_focal_source) = if is_client_authoritative_focal_source(&db_focal.2) {
            db_focal
        } else {
            (
                processed.focal_x,
                processed.focal_y,
                FOCAL_SOURCE_SALIENCY.to_string(),
            )
        };

        let now = now_epoch();
        {
            let db = self.db.lock().unwrap();
            db.execute(
                "UPDATE photos
                 SET asset_sha256 = ?1,
                     cached_bytes = ?2,
                     focal_x = ?3,
                     focal_y = ?4,
                     focal_source = ?5,
                     width = ?6,
                     height = ?7,
                     cached_at_epoch = ?8
                 WHERE album_id = ?9 AND guid = ?10",
                params![
                    processed.sha256,
                    processed.jpeg_bytes.len() as i64,
                    eff_fx,
                    eff_fy,
                    eff_focal_source,
                    processed.width,
                    processed.height,
                    now,
                    photo.album_id,
                    photo.guid,
                ],
            )
            .map_err(|e| ScreensaverError::Storage(format!("update hydrated photo row: {e}")))?;
        }
        if let Some(prev) = old_sha
            && prev != processed.sha256
        {
            let _ = self.cleanup_unreferenced_shas(vec![prev]);
        }

        photo.asset_path = final_path;
        photo.width = processed.width;
        photo.height = processed.height;
        photo.focal_x = eff_fx;
        photo.focal_y = eff_fy;
        photo.focal_source = eff_focal_source;
        Ok(())
    }

    fn next_cached_fallback_slide(
        &self,
        portrait_screen: bool,
        default_style: &str,
        avoid_guid: Option<&str>,
    ) -> Option<SlidePresentation> {
        let mut candidates = self.load_rotation_candidates(true).ok()?;
        candidates.select(&self.playback.lock().unwrap().selected_albums);
        let mut cached_cands = candidates.photos;
        // Include an evicted twin's shown timestamp in the group's LRU first.
        cached_cands.retain(|(_, c)| !c.asset_path.as_os_str().is_empty());

        if cached_cands.is_empty() {
            return None;
        }
        if let Some(avoid) = avoid_guid
            && cached_cands.iter().any(|(_, c)| c.guid != avoid)
        {
            cached_cands.retain(|(_, c)| c.guid != avoid);
        }
        if portrait_screen
            && !default_style.eq_ignore_ascii_case("diptych")
            && cached_cands.iter().any(|(_, c)| !is_landscape_candidate(c))
        {
            cached_cands.retain(|(_, c)| !is_landscape_candidate(c));
        }

        cached_cands.sort_by_key(|(shown_ts, _)| *shown_ts);
        let min_shown = cached_cands[0].0;
        let tied_count = cached_cands
            .iter()
            .take_while(|(ts, _)| *ts == min_shown)
            .count()
            .max(1);

        let on_this_day = self.on_this_day_priority();
        let pres = {
            let mut pb = self.playback.lock().unwrap();
            let pick = pb.scheduler.rng.gen_range(tied_count);
            let cand = &mut cached_cands[pick].1;
            if on_this_day {
                cand.years_ago = compute_on_this_day_years_ago(cand.taken_at_epoch, today_ymd());
            }
            let primary = pb.scheduler.to_slide_photo(cand);
            SlidePresentation {
                layout: "single".to_string(),
                primary,
                secondary: None,
            }
        };
        self.mark_slide_shown(&pres);
        Some(pres)
    }

    fn mark_slide_shown(&self, slide: &SlidePresentation) {
        let now = now_epoch();
        let should_flush = {
            let mut dirty = self.dirty_shown.lock().unwrap();
            dirty.insert(
                (slide.primary.album_id.clone(), slide.primary.guid.clone()),
                now,
            );
            if let Some(sec) = &slide.secondary {
                dirty.insert((sec.album_id.clone(), sec.guid.clone()), now);
            }
            dirty.len() >= SHOWN_FLUSH_BATCH
        };
        if should_flush {
            self.flush_shown_timestamps();
        }
    }

    pub fn flush_shown_timestamps(&self) {
        let entries: Vec<((String, String), i64)> = {
            let mut dirty = self.dirty_shown.lock().unwrap();
            if dirty.is_empty() {
                return;
            }
            dirty.drain().collect()
        };
        let mut db = self.db.lock().unwrap();
        if let Ok(tx) = db.transaction() {
            if let Ok(mut stmt) = tx.prepare(
                "UPDATE photos SET last_shown_epoch = ?1 WHERE album_id = ?2 AND guid = ?3",
            ) {
                for ((album_id, guid), ts) in entries {
                    let _ = stmt.execute(params![ts, album_id, guid]);
                }
            }
            let _ = tx.commit();
        }
    }

    pub fn status_json(&self, settings: &crate::state::DeviceSettings) -> Value {
        let albums = self.list_albums().unwrap_or_default();
        let total_photos: usize = albums.iter().map(|a| a.photo_count).sum();
        let cache_bytes = self.cache_bytes();
        let hidden_count = self.hidden_count();
        let hidden_people = self.hidden_people_list();
        let focal_coverage = self.focal_coverage_summary();
        let pb = self.playback.lock().unwrap();
        let current_slide = pb.scheduler.current_presentation().cloned();
        let effective_style = pb
            .style_override
            .clone()
            .unwrap_or_else(|| settings.screensaver_style.clone());
        let on_this_day_count = if settings.screensaver_on_this_day {
            pb.scheduler.on_this_day_count()
        } else {
            0
        };
        json!({
            "enabled": settings.screensaver_enabled,
            "active": pb.active,
            "paused": pb.paused,
            "style": effective_style,
            "slide_seconds": settings.screensaver_slide_seconds,
            "idle_seconds": settings.screensaver_idle_seconds,
            "album_mix": settings.screensaver_album_mix,
            "show_clock": settings.screensaver_show_clock,
            "show_caption": settings.screensaver_show_caption,
            "on_this_day_priority": settings.screensaver_on_this_day,
            "on_this_day_count": on_this_day_count,
            "selected_albums": pb.selected_albums,
            "albums": albums,
            "current_slide": current_slide,
            "cache_bytes": cache_bytes,
            "cache_budget_bytes": self.effective_cache_budget_bytes(),
            "photo_count": total_photos,
            "scheduler_pool_count": pb.scheduler.pool_len(),
            "hidden_count": hidden_count,
            "hidden_people": hidden_people,
            "focal_coverage": focal_coverage,
        })
    }

    pub fn compact_summary(&self, settings: &crate::state::DeviceSettings) -> Value {
        let albums = self.list_albums().unwrap_or_default();
        let total_photos: usize = albums.iter().map(|a| a.photo_count).sum();
        let hidden_count = self.hidden_count();
        let hidden_people = self.hidden_people_list();
        let pb = self.playback.lock().unwrap();
        let on_this_day_count = if settings.screensaver_on_this_day {
            pb.scheduler.on_this_day_count()
        } else {
            0
        };
        json!({
            "enabled": settings.screensaver_enabled,
            "active": pb.active,
            "paused": pb.paused,
            "style": pb.style_override.as_deref().unwrap_or(&settings.screensaver_style),
            "on_this_day_priority": settings.screensaver_on_this_day,
            "on_this_day_count": on_this_day_count,
            "album_count": albums.len(),
            "photo_count": total_photos,
            "hidden_count": hidden_count,
            "hidden_people": hidden_people,
            "cache_bytes": self.cache_bytes(),
        })
    }

    /// Issue a one-use link for the existing LAN Companion listener.
    pub fn start_qr_link_session(&self, host: std::net::IpAddr, port: u16) -> QrLinkSession {
        let nonce = format!("{:032x}", Uuid::new_v4().as_u128());
        let authority = std::net::SocketAddr::new(host, port);
        let ttl = Duration::from_secs(QR_LINK_TTL_SECONDS);
        let info = QrLinkSession {
            session_id: nonce.clone(),
            url: format!("http://{authority}{QR_LINK_PATH}?s={nonce}"),
        };
        *self.qr_session.lock().unwrap() = Some(QrSessionHandle {
            info: info.clone(),
            deadline: std::time::Instant::now() + ttl,
            import: QrImportState::Pending,
        });
        info
    }

    pub fn stop_qr_link_session(&self) {
        *self.qr_session.lock().unwrap() = None;
    }

    #[doc(hidden)]
    pub fn qr_fixture_url(&self) -> Option<String> {
        // Used only by the silent simulator's browser journey.
        if std::env::var_os("QUACK_QA_FIXTURES").is_none() {
            return None;
        }
        self.qr_session.lock().unwrap().as_ref()
            .filter(|session| session.import == QrImportState::Pending && session.deadline > std::time::Instant::now())
            .map(|session| session.info.url.clone())
    }

    /// None means the given session expired or was dismissed. Some(true) means it linked.
    pub fn qr_link_result(&self, session_id: &str) -> Option<bool> {
        self.qr_session
            .lock()
            .unwrap()
            .as_ref()
            .filter(|session| constant_time_eq_str(session_id, &session.info.session_id))
            .filter(|session| session.import != QrImportState::Pending || session.deadline > std::time::Instant::now())
            .map(|session| session.import == QrImportState::Linked)
    }

    async fn first_qr_photo(
        &self,
        source: &ScreensaverSourceConfig,
    ) -> Result<(PhotoManifest, String, ProcessedPhoto), ScreensaverError> {
        let provider = self.build_provider(source, None)?;
        let mut manifest = provider.sync_manifest(None).await?;
        let mut last_candidate_err: Option<&'static str> = None;
        // Limit setup work independently of album size. The normal sync can fetch the rest.
        for asset in manifest.assets.iter().take(4) {
            let bytes = match provider.fetch_asset(asset, MAX_ASSET_BYTES).await {
                Ok(b) => b,
                Err(err) => {
                    tracing::warn!(
                        provider = provider.kind(),
                        error_kind = err.kind_label(),
                        "QR album preview asset download failed"
                    );
                    last_candidate_err = Some(err.kind_label());
                    continue;
                }
            };
            let processed = tokio::task::spawn_blocking(move || {
                process_and_strip_photo(&bytes, DEFAULT_MAX_LONG_EDGE)
            })
            .await
            .map_err(|e| ScreensaverError::Storage(format!("image worker join: {e}")))?;
            match processed {
                Ok(photo) => {
                    let guid = asset.guid.clone();
                    manifest.assets.retain(|asset| asset.guid == guid);
                    manifest.cursor = None;
                    return Ok((manifest, guid, photo));
                }
                Err(err) => {
                    tracing::warn!(
                        provider = provider.kind(),
                        error_kind = err.kind_label(),
                        "QR album preview asset decode failed"
                    );
                    last_candidate_err = Some(err.kind_label());
                }
            }
        }
        tracing::warn!(
            provider = provider.kind(),
            manifest_assets = manifest.assets.len(),
            last_error = last_candidate_err.unwrap_or("empty_manifest"),
            "QR album import found no usable photos"
        );
        Err(ScreensaverError::InvalidSource(
            "no usable photos found".into(),
        ))
    }

    async fn import_qr_album(
        &self,
        nonce: &str,
        source: ScreensaverSourceConfig,
        user_provided_label: bool,
    ) -> Result<String, String> {
        let _import = self
            .qr_import
            .try_lock()
            .map_err(|_| "An import is already running. Try again shortly.".to_string())?;
        if self.qr_link_result(nonce) != Some(false) {
            return Err("Open a new QR link on Quack.".to_string());
        }
        let provider_kind = source.kind();
        let (manifest, guid, photo) =
            tokio::time::timeout(QR_IMPORT_TIMEOUT, self.first_qr_photo(&source))
                .await
                .map_err(|_| {
                    tracing::warn!(
                        provider = provider_kind,
                        "QR album import timed out waiting for photo provider"
                    );
                    "The photo provider took too long. Try again.".to_string()
                })?
                .map_err(|err| {
                    tracing::warn!(
                        provider = provider_kind,
                        error_kind = err.kind_label(),
                        detail = %redacted_error_detail(&err),
                        "QR album import failed"
                    );
                    user_facing_qr_import_error(provider_kind, &err)
                })?;

        // Claim the commit before touching storage. Dismissal can revoke a pending
        // session, and the UI never needs to wait for a claimed commit to finish.
        {
            let mut guard = self.qr_session.lock().unwrap();
            let Some(session) = guard.as_mut().filter(|session| {
                session.import == QrImportState::Pending
                    && session.deadline > std::time::Instant::now()
                    && constant_time_eq_str(nonce, &session.info.session_id)
            }) else {
                return Err("Open a new QR link on Quack.".to_string());
            };
            session.import = QrImportState::Committing;
        }
        let id = source.id().to_string();
        let mut source = source;
        if !user_provided_label && !manifest.album_name.trim().is_empty() {
            let discovered = sanitize_text(&manifest.album_name, 64).trim().to_string();
            if !discovered.is_empty() {
                match &mut source {
                    ScreensaverSourceConfig::IcloudSharedAlbum { label, .. }
                    | ScreensaverSourceConfig::GooglePhotosSharedAlbum { label, .. }
                    | ScreensaverSourceConfig::LocalFolder { label, .. }
                    | ScreensaverSourceConfig::HttpPlugin { label, .. } => {
                        *label = discovered;
                    }
                }
            }
        }
        let label = source.label().to_string();
        let protect = guid.clone();
        let saved = self
            .commit_manifest_and_assets(&manifest, vec![(guid, photo)])
            .and_then(|_| self.enforce_cache_budget_protecting(&[(&id, &protect)]))
            .and_then(|_| self.persist_album(source))
            .and_then(|_| self.rebuild_scheduler(&self.config.album_mix));
        if let Err(ref err) = saved {
            tracing::warn!(
                provider = provider_kind,
                error_kind = err.kind_label(),
                "QR album persistence failed"
            );
            if let Err(error) = self.remove_album(&id) {
                tracing::warn!(%error, "failed to clean up incomplete QR photo import");
            }
        }
        if let Some(session) = self
            .qr_session
            .lock()
            .unwrap()
            .as_mut()
            .filter(|session| constant_time_eq_str(nonce, &session.info.session_id))
        {
            session.import = if saved.is_ok() {
                QrImportState::Linked
            } else {
                QrImportState::Pending
            };
        }
        saved.map_err(|_| "Quack could not save the album. Try again.".to_string())?;
        Ok(label)
    }
}

fn detect_known_provider(url_or_token: &str) -> Option<&'static str> {
    let candidate = extract_link_candidate(url_or_token)?;
    if bare_allowlisted_host(&candidate, KNOWN_GOOGLE_PHOTOS_HOSTS).is_some() {
        return Some("google_photos_shared_album");
    }
    if bare_allowlisted_host(&candidate, KNOWN_ICLOUD_HOSTS).is_some() {
        return Some("icloud_shared_album");
    }
    if let Ok(url) = Url::parse(&candidate)
        && let Some(host) = url.host_str().map(str::to_ascii_lowercase)
    {
        if KNOWN_GOOGLE_PHOTOS_HOSTS.contains(&host.as_str()) {
            return Some("google_photos_shared_album");
        }
        if KNOWN_ICLOUD_HOSTS.contains(&host.as_str()) {
            return Some("icloud_shared_album");
        }
    }
    None
}

fn redacted_input_host(url_or_token: &str) -> String {
    let Some(candidate) = extract_link_candidate(url_or_token) else {
        return "<empty-or-multi>".to_string();
    };
    if let Some(host) = bare_allowlisted_host(&candidate, KNOWN_ICLOUD_HOSTS)
        .or_else(|| bare_allowlisted_host(&candidate, KNOWN_GOOGLE_PHOTOS_HOSTS))
    {
        return host.to_string();
    }
    if let Ok(url) = Url::parse(&candidate) {
        return url
            .host_str()
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "<no-host>".to_string());
    }
    "<token-or-text>".to_string()
}

fn redacted_error_detail(err: &ScreensaverError) -> String {
    match err {
        ScreensaverError::Network(msg) => {
            // Network errors from reqwest already have URLs stripped via without_url(), and HTTP
            // status messages contain only endpoint names + status codes.
            sanitize_text(msg, 140)
        }
        ScreensaverError::InvalidSource(msg) => sanitize_text(msg, 140),
        ScreensaverError::ImageRejected(msg) => sanitize_text(msg, 140),
        _ => err.kind_label().to_string(),
    }
}

fn user_facing_qr_validation_error(err: &ScreensaverError) -> String {
    match err {
        ScreensaverError::InvalidToken => {
            "Invalid iCloud Shared Album link or token. Open your Shared Album in Apple Photos, turn on Public Website, and paste its icloud.com/sharedalbum/ link.".to_string()
        }
        ScreensaverError::UntrustedHost => {
            "That link host or format is not allowed. Paste an official iCloud Shared Album link, Google Photos share link, or LAN photo feed URL.".to_string()
        }
        ScreensaverError::InvalidSource(msg) => msg.clone(),
        _ => "Check the provider, album name, and share link, then try again.".to_string(),
    }
}

fn user_facing_qr_import_error(provider_kind: &str, err: &ScreensaverError) -> String {
    match err {
        ScreensaverError::InvalidSource(msg) if msg == "no usable photos found" => {
            "No photo could be imported. Check that the album has photos and Public Website or link sharing is turned on.".to_string()
        }
        ScreensaverError::InvalidSource(msg) => format!("No photo could be imported: {msg}"),
        ScreensaverError::InvalidToken => {
            "No photo could be imported: invalid iCloud Shared Album link or token.".to_string()
        }
        ScreensaverError::UntrustedHost => {
            "No photo could be imported: the link redirected to an untrusted host.".to_string()
        }
        ScreensaverError::Network(msg) => {
            if msg.contains("HTTP 401") || msg.contains("HTTP 403") || msg.contains("HTTP 404") {
                match provider_kind {
                    "icloud_shared_album" => {
                        "No photo could be imported: iCloud could not open this Shared Album. Make sure Public Website is turned on in iCloud Shared Album settings.".to_string()
                    }
                    "google_photos_shared_album" => {
                        "No photo could be imported: Google Photos could not open this shared album. Make sure link sharing is enabled (Share -> Create link).".to_string()
                    }
                    _ => "No photo could be imported: the photo feed returned an access error."
                        .to_string(),
                }
            } else {
                "No photo could be imported: could not reach the photo provider. Check the link and internet connection, then try again.".to_string()
            }
        }
        _ => "No photo could be imported. Check the share link and try again.".to_string(),
    }
}

fn infer_album_kind(url_or_token: &str, kind: Option<&str>) -> String {
    let detected = detect_known_provider(url_or_token);
    let explicit = kind
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(str::to_ascii_lowercase);
    if let Some(k) = explicit {
        if let Some(known) = detected
            && matches!(
                k.as_str(),
                "icloud"
                    | "icloud_shared_album"
                    | "google_photos"
                    | "google_photos_shared_album"
                    | "http_plugin"
                    | "plugin"
            )
        {
            return known.to_string();
        }
        return k;
    }
    if let Some(known) = detected {
        return known.to_string();
    }
    if let Some(candidate) = extract_link_candidate(url_or_token)
        && let Ok(url) = Url::parse(&candidate)
        && matches!(url.scheme(), "http" | "https")
    {
        return "http_plugin".to_string();
    }
    "icloud_shared_album".to_string()
}

fn make_album_id(label: &str) -> String {
    let slug: String = label
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() { "album".into() } else { slug }
}

fn load_dynamic_albums(path: &Path) -> Result<Vec<ScreensaverSourceConfig>, ScreensaverError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ScreensaverError::Storage(format!("read {}: {e}", path.display())))?;
    let parsed: PersistedDynamicAlbums = serde_json::from_str(&raw)
        .map_err(|e| ScreensaverError::Storage(format!("parse {}: {e}", path.display())))?;
    Ok(parsed.albums)
}

fn save_dynamic_albums(
    path: &Path,
    albums: &[ScreensaverSourceConfig],
) -> Result<(), ScreensaverError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ScreensaverError::Storage(format!("create album store dir: {e}")))?;
    }
    let payload = PersistedDynamicAlbums {
        albums: albums.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| ScreensaverError::Storage(format!("serialize dynamic albums: {e}")))?;
    crate::backup::write_file_atomic_durable(path, &bytes, 0o600)
        .map_err(|e| ScreensaverError::Storage(format!("write album store: {e}")))?;
    Ok(())
}

fn url_decode_form(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_form_urlencoded(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(url_decode_form(k), url_decode_form(v));
    }
    map
}

fn qr_form_html(nonce: &str, error_msg: Option<&str>) -> String {
    let err_banner = error_msg
        .map(|e| format!("<div class=\"err\">{}</div>", html_escape(e)))
        .unwrap_or_default();
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Quack Photos Setup</title>
<style>
body{{margin:0;background:#03050d;color:#f5f2eb;font-family:-apple-system,BlinkMacSystemFont,sans-serif;display:flex;justify-content:center;align-items:center;min-height:100vh;padding:20px;box-sizing:border-box}}
.card{{width:100%;max-width:420px;background:#0b101d;border:1px solid #2a3142;border-radius:18px;padding:24px;box-shadow:0 16px 40px rgba(0,0,0,.6)}}
h1{{margin:0 0 8px;font-size:22px;color:#e6b85c}}
p{{margin:0 0 18px;font-size:14px;color:#b8c0d0;line-height:1.45}}
label{{display:block;font-size:13px;color:#d8deea;margin:12px 0 6px}}
input,select{{width:100%;box-sizing:border-box;padding:12px 14px;border-radius:10px;border:1px solid #2e374d;background:#050811;color:#fff;font-size:15px}}
button{{width:100%;margin-top:18px;padding:13px;border:0;border-radius:12px;background:#e6b85c;color:#090b12;font-weight:700;font-size:15px;cursor:pointer}}
.err{{background:#3b161b;border:1px solid #a13d48;color:#ffd2d6;padding:10px 12px;border-radius:10px;margin-bottom:14px;font-size:13px}}
</style>
</head>
<body>
<div class="card">
<h1>Add Photo Album</h1>
<p>Connect an iCloud Shared Album, Google Photos Shared Album, or an open Photo Feed / Bridge (Immich, HTTP Plugin) to your counter companion.</p>
{err_banner}
<form method="POST" action="/screensaver/link?s={nonce}">
<input type="hidden" name="s" value="{nonce}">
<label for="kind">Photo Provider</label>
<select id="kind" name="kind">
<option value="auto" selected>Auto-detect from link</option>
<option value="icloud_shared_album">iCloud Shared Album (Public Link)</option>
<option value="google_photos_shared_album">Google Photos Shared Album (Share Link)</option>
<option value="http_plugin">Photo Feed / Bridge (Immich, HTTP Plugin)</option>
</select>
<label for="label">Album Name (optional)</label>
<input id="label" name="label" type="text" placeholder="Family Memories" maxlength="64">
<label for="url_or_token">Album Link, Token, or Feed Endpoint</label>
<input id="url_or_token" name="url_or_token" type="text" autocomplete="off" autocorrect="off" autocapitalize="none" spellcheck="false" placeholder="https://www.icloud.com/sharedalbum/#... or https://photos.app.goo.gl/..." required maxlength="2048">
<p style="margin:8px 0 0;font-size:12px;color:#8e99b2">iCloud: use a Shared Album with Public Website turned on. Google Photos: use Share &rarr; Create link.</p>
<button type="submit">Link Album</button>
</form>
</div>
</body>
</html>"#
    )
}

fn qr_success_html(label: &str) -> String {
    let escaped = html_escape(label);
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Album Linked</title>
<style>
body{{margin:0;background:#03050d;color:#f5f2eb;font-family:-apple-system,BlinkMacSystemFont,sans-serif;display:flex;justify-content:center;align-items:center;min-height:100vh;padding:20px;box-sizing:border-box}}
.card{{width:100%;max-width:420px;background:#0b101d;border:1px solid #e6b85c;border-radius:18px;padding:24px;text-align:center}}
h1{{margin:0 0 10px;font-size:22px;color:#e6b85c}}
p{{margin:0;font-size:15px;color:#c9d1e0;line-height:1.5}}
</style>
</head>
<body>
<div class="card">
<h1>Album Linked</h1>
<p><strong>{escaped}</strong> is linked and the first photo is saved on Quack. You can close this page.</p>
</div>
</body>
</html>"#
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub(crate) async fn handle_qr_link(
    svc: &ScreensaverService,
    method: &str,
    query: &str,
    content_type: &str,
    body: &[u8],
) -> (&'static str, String) {
    let query_nonce = parse_form_urlencoded(query).remove("s");
    if method == "GET" {
        if let Some(nonce) = query_nonce
            && svc.qr_link_result(&nonce) == Some(false)
        {
            return ("200 OK", qr_form_html(&nonce, None));
        }
        return ("403 Forbidden", "Open a new QR link on Quack.".into());
    }

    if method == "POST" {
        let body_str = String::from_utf8_lossy(body);
        let is_json = content_type
            .split(';')
            .next()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
        let (submitted_nonce, label, url_or_token, kind) = if is_json {
            let Ok(v) = serde_json::from_str::<Value>(&body_str) else {
                return ("400 Bad Request", "Invalid album request.".into());
            };
            (
                v.get("s")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(query_nonce),
                v.get("label").and_then(Value::as_str).unwrap_or("").to_string(),
                v.get("url_or_token")
                    .or_else(|| v.get("token"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                v.get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("auto")
                    .to_string(),
            )
        } else {
            let mut form = parse_form_urlencoded(&body_str);
            (
                form.remove("s").or(query_nonce),
                form.remove("label").unwrap_or_default(),
                form.remove("url_or_token")
                    .or_else(|| form.remove("token"))
                    .unwrap_or_default(),
                form.remove("kind")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "auto".to_string()),
            )
        };

        let Some(nonce) = submitted_nonce.filter(|nonce| svc.qr_link_result(nonce) == Some(false)) else {
            return ("403 Forbidden", "Open a new QR link on Quack.".into());
        };

        // The LAN form never authorizes local files or loopback/link-local feed endpoints.
        let submitted_kind = kind;
        let kind = infer_album_kind(&url_or_token, Some(&submitted_kind));
        let user_provided_label = !sanitize_text(&label, 64).trim().is_empty();
        let source = match kind.as_str() {
            "icloud" | "icloud_shared_album" | "google_photos" | "google_photos_shared_album" => {
                ScreensaverService::album_source(&label, &url_or_token, Some(&kind))
            }
            "http_plugin" | "plugin" => extract_link_candidate(&url_or_token)
                .ok_or_else(|| ScreensaverError::InvalidSource("invalid endpoint URL".into()))
                .and_then(|cand| {
                    Url::parse(&cand)
                        .map_err(|_| ScreensaverError::InvalidSource("invalid endpoint URL".into()))
                })
                .and_then(|url| validate_plugin_url(&url, false))
                .and_then(|_| ScreensaverService::album_source(&label, &url_or_token, Some(&kind))),
            _ => Err(ScreensaverError::InvalidSource(
                "unsupported photo provider".into(),
            )),
        };
        let source = match source {
            Ok(source) => source,
            Err(err) => {
                tracing::warn!(
                    submitted_kind = %submitted_kind,
                    inferred_kind = %kind,
                    input_host = %redacted_input_host(&url_or_token),
                    error_kind = err.kind_label(),
                    "QR photo album link validation failed"
                );
                let msg = user_facing_qr_validation_error(&err);
                return ("400 Bad Request", qr_form_html(&nonce, Some(&msg)));
            }
        };

        return match svc
            .import_qr_album(&nonce, source, user_provided_label)
            .await
        {
            Ok(label) => ("200 OK", qr_success_html(&label)),
            Err(message) => (
                "422 Unprocessable Content",
                qr_form_html(&nonce, Some(&message)),
            ),
        };
    }

    ("405 Method Not Allowed", "Method not allowed.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn make_test_jpeg(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let c = if (x > width / 3 && x < width * 2 / 3) && (y > height / 4 && y < height / 2) {
                    [225, 165, 120]
                } else {
                    color
                };
                img.put_pixel(x, y, Rgb(c));
            }
        }
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 85)
            .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn icloud_token_parser_accepts_legacy_hashless_and_bare_and_rejects_malformed() {
        assert_eq!(
            parse_icloud_shared_album_token("B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("#B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/#B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("http://www.icloud.com/sharedalbum/#B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("www.icloud.com/sharedalbum/#B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/en-us/#B0N59UlCqEPDuj").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/he-il/#B0N59UlCqEPDuj;12345-UUID").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/en-gb/B0N59UlCqEPDuj/").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/B0N59UlCqEPDuj/").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://www.icloud.com/sharedalbum/B0N59UlCqEPDuj?utm_source=test").unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token("https://photos.icloud.com/shared/album/B0N59UlCqEPDuj_2026/").unwrap(),
            "B0N59UlCqEPDuj_2026"
        );
        assert_eq!(
            parse_icloud_shared_album_token(
                "Summer Trip https://www.icloud.com/sharedalbum/#B0N59UlCqEPDuj;9F3E-UUID"
            )
            .unwrap(),
            "B0N59UlCqEPDuj"
        );
        assert_eq!(
            parse_icloud_shared_album_token(
                "\u{200E}https://www.icloud.com/sharedalbum/he-il/#B0N59UlCqEPDuj\u{200F}"
            )
            .unwrap(),
            "B0N59UlCqEPDuj"
        );

        // Apple iCloud Photos links (not Shared Albums) must yield explicit guidance.
        for icloud_photos_link in [
            "https://www.icloud.com/photos/#0a1B2c3D4e5F6g7H",
            "https://www.icloud.com/en-us/photos/#/iclink/0a1B2c3D4e5F",
            "https://share.icloud.com/photos/0a1B2c3D4e5F6g7H",
            "share.icloud.com/photos/0a1B2c3D4e5F6g7H",
        ] {
            let err = parse_icloud_shared_album_token(icloud_photos_link).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("Shared Album") && msg.contains("Public Website"),
                "expected explicit Shared Album + Public Website guidance for '{icloud_photos_link}', got '{msg}'"
            );
        }

        for bad in [
            "",
            "short",
            "http://evil.com/sharedalbum/#B0N59UlCqEPDuj",
            "https://evil.com/sharedalbum/#B0N59UlCqEPDuj",
            "https://www.icloud.com.evil.com/sharedalbum/B0N59UlCqEPDuj",
            "https://user:pass@www.icloud.com/sharedalbum/B0N59UlCqEPDuj",
            "https://@www.icloud.com/sharedalbum/B0N59UlCqEPDuj",
            "https://www.icloud.com:8443/sharedalbum/B0N59UlCqEPDuj",
            "https://www.icloud.com:443/sharedalbum/B0N59UlCqEPDuj",
            "http://www.icloud.com:80/sharedalbum/B0N59UlCqEPDuj",
            "https://www.icloud.com/sharedalbum/bad$token!",
            "https://www.icloud.com/sharedalbum/../../etc/passwd",
            "https://www.icloud.com/sharedalbum/notlocale/B0N59UlCqEPDuj",
            "https://photos.icloud.com/other/B0N59UlCqEPDuj",
            "https://evil.com/a https://www.icloud.com/sharedalbum/#B0N59UlCqEPDuj",
            "javascript:alert(1)",
        ] {
            assert!(
                parse_icloud_shared_album_token(bad).is_err(),
                "expected rejection for '{bad}'"
            );
        }
    }

    #[test]
    fn ssrf_host_guards_reject_spoofed_hosts_ips_ports_and_paths() {
        assert_eq!(
            validate_sharedstreams_host("P42-SharedStreams.iCloud.COM").unwrap(),
            "p42-sharedstreams.icloud.com"
        );
        assert_eq!(
            validate_sharedstreams_host("p1-sharedstreams.icloud.com").unwrap(),
            "p1-sharedstreams.icloud.com"
        );
        for bad in [
            "localhost",
            "127.0.0.1",
            "[::1]",
            "p42-sharedstreams.icloud.com:443",
            "user@p42-sharedstreams.icloud.com",
            "p42-sharedstreams.icloud.com/evil",
            "p42-sharedstreams.icloud.com.evil.com",
            "p1234-sharedstreams.icloud.com",
            "p-sharedstreams.icloud.com",
            "evil.com",
        ] {
            assert!(
                validate_sharedstreams_host(bad).is_err(),
                "expected sharedstreams host rejection for '{bad}'"
            );
        }

        assert_eq!(
            validate_icloud_cdn_host("CVWS.iCloud-Content.com").unwrap(),
            "cvws.icloud-content.com"
        );
        assert_eq!(
            validate_icloud_cdn_host("a1.b2.apple-cloudkit.com").unwrap(),
            "a1.b2.apple-cloudkit.com"
        );
        for bad in [
            "icloud-content.com",
            ".icloud-content.com",
            "127.0.0.1",
            "localhost",
            "cvws.icloud-content.com:8443",
            "cvws.icloud-content.com/path",
            "user@cvws.icloud-content.com",
            "cvws.icloud-content.com.evil.com",
            "http://cvws.icloud-content.com",
        ] {
            assert!(
                validate_icloud_cdn_host(bad).is_err(),
                "expected cdn host rejection for '{bad}'"
            );
        }
    }

    #[test]
    fn decompression_bomb_guard_and_exif_stripping_with_saliency() {
        // Craft a minimal valid PNG header claiming 15000x15000 pixels (decompression bomb)
        // without needing huge pixel buffers.
        let mut fake_png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // PNG sig
            0x00, 0x00, 0x00, 0x0D, // IHDR length = 13
            b'I', b'H', b'D', b'R',
        ];
        fake_png.extend_from_slice(&15_000u32.to_be_bytes());
        fake_png.extend_from_slice(&15_000u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 2, 0, 0, 0]);
        fake_png.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC
        assert!(validate_image_dimensions(&fake_png).is_err());

        // Also reject >64MP even if each dimension <= 12000 (e.g. 9000x9000 = 81MP).
        let mut mp_png = fake_png.clone();
        mp_png[16..20].copy_from_slice(&9_000u32.to_be_bytes());
        mp_png[20..24].copy_from_slice(&9_000u32.to_be_bytes());
        assert!(validate_image_dimensions(&mp_png).is_err());

        // Valid JPEG with injected EXIF APP1 segment gets resized, focal-analyzed, and EXIF-stripped.
        let clean = make_test_jpeg(2400, 1600, [20, 35, 60]);
        let mut with_exif = Vec::new();
        with_exif.extend_from_slice(&clean[..2]); // SOI 0xFF 0xD8
        // Inject APP1 EXIF marker (0xFF 0xE1) with GPS coordinates string inside
        let exif_payload = b"Exif\0\0GPS_LAT_SECRET_32.08_LON_34.78";
        let seg_len = (exif_payload.len() + 2) as u16;
        with_exif.extend_from_slice(&[0xFF, 0xE1]);
        with_exif.extend_from_slice(&seg_len.to_be_bytes());
        with_exif.extend_from_slice(exif_payload);
        with_exif.extend_from_slice(&clean[2..]);

        let processed = process_and_strip_photo(&with_exif, 1600).unwrap();
        assert_eq!(processed.width, 1600);
        assert_eq!(processed.height, 1067);
        assert!((0.0..=1.0).contains(&processed.focal_x));
        assert!((0.0..=1.0).contains(&processed.focal_y));
        assert!(
            !processed
                .jpeg_bytes
                .windows(4)
                .any(|w| w == b"Exif"),
            "output JPEG must contain zero EXIF metadata"
        );
    }

    #[test]
    fn redacted_debug_never_leaks_tokens_or_bearer_secrets() {
        let cfg = ScreensaverConfig {
            enabled: true,
            sources: vec![
                ScreensaverSourceConfig::IcloudSharedAlbum {
                    id: "alb-1".into(),
                    label: "Family".into(),
                    token: "SuperSecretToken999".into(),
                    enabled: true,
                    priority: 10,
                    poll_minutes: 30,
                },
                ScreensaverSourceConfig::GooglePhotosSharedAlbum {
                    id: "gp-1".into(),
                    label: "Google Family".into(),
                    share_url: "https://photos.app.goo.gl/SecretGoogleShareKey777".into(),
                    enabled: true,
                    priority: 15,
                    poll_minutes: 30,
                },
                ScreensaverSourceConfig::HttpPlugin {
                    id: "plug-1".into(),
                    label: "Plugin".into(),
                    endpoint: "https://example.invalid".into(),
                    bearer_token: Some("BearerSecretXYZ".into()),
                    enabled: true,
                    priority: 30,
                    poll_minutes: 30,
                },
            ],
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SuperSecretToken999"));
        assert!(!dbg.contains("SecretGoogleShareKey777"));
        assert!(!dbg.contains("BearerSecretXYZ"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn photo_scheduler_anti_repeat_alternation_diptych_and_ken_burns() {
        let mut sched = PhotoScheduler::with_seed(12345);
        let mut cands = Vec::new();
        for i in 0..6 {
            cands.push(ScheduledPhotoCandidate {
                album_id: "alb-a".into(),
                album_label: "Album A".into(),
                guid: format!("a-{i}"),
                caption: format!("A {i}"),
                taken_at_epoch: 1000 + i,
                width: 900,
                height: 1200, // portrait
                focal_x: 0.5,
                focal_y: 0.4,
                focal_source: "default".into(),
                asset_path: PathBuf::from(format!("/tmp/a_{i}.jpg")),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            });
            cands.push(ScheduledPhotoCandidate {
                album_id: "alb-b".into(),
                album_label: "Album B".into(),
                guid: format!("b-{i}"),
                caption: format!("B {i}"),
                taken_at_epoch: 2000 + i,
                width: 900,
                height: 1200, // portrait
                focal_x: 0.45,
                focal_y: 0.5,
                focal_source: "default".into(),
                asset_path: PathBuf::from(format!("/tmp/b_{i}.jpg")),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            });
        }
        let hidden = HashSet::new();
        sched.rebuild(cands, &[], &hidden, "alternate");

        // Classic single-slide run across 2+ full cycles (26 draws on 12 items):
        let mut cycle1_tail = Vec::new();
        let mut cycle2_head = Vec::new();
        let mut album_seq = Vec::new();
        let mut last_motion = None;
        let mut last_guid = String::new();

        for step in 0..24 {
            let slide = sched.next_presentation(false, "classic").unwrap();
            assert_eq!(slide.layout, "single");
            assert!(slide.secondary.is_none());
            if let Some(prev_m) = last_motion {
                assert_ne!(
                    slide.primary.motion.preset_index, prev_m,
                    "Ken Burns motion must never repeat identically consecutively"
                );
            }
            last_motion = Some(slide.primary.motion.preset_index);
            last_guid = slide.primary.guid.clone();
            album_seq.push(slide.primary.album_id.clone());
            if (9..12).contains(&step) {
                cycle1_tail.push(slide.primary.guid.clone());
            }
            if (12..15).contains(&step) {
                cycle2_head.push(slide.primary.guid.clone());
            }
        }

        // Cycle boundary anti-repeat: first 3 of cycle 2 cannot overlap last 3 of cycle 1.
        for g in &cycle2_head {
            assert!(
                !cycle1_tail.contains(g),
                "cycle boundary repeated guid {g}: tail={cycle1_tail:?} head={cycle2_head:?}"
            );
        }

        // Multi-album anti-streak: same album never appears >2 times consecutively.
        let mut streak = 1usize;
        for w in album_seq.windows(2) {
            if w[0] == w[1] {
                streak += 1;
                assert!(streak <= 2, "album streak exceeded 2: {album_seq:?}");
            } else {
                streak = 1;
            }
        }

        // Smart Diptych in Landscape ("memories" pairs two portrait photos).
        let diptych = sched.next_presentation(false, "memories").unwrap();
        assert_eq!(diptych.layout, "diptych");
        let sec = diptych.secondary.as_ref().expect("expected portrait diptych pair");
        assert_ne!(diptych.primary.guid, sec.guid);

        // prev_presentation steps back cleanly.
        let back = sched.prev_presentation().unwrap();
        assert_eq!(back.primary.guid, last_guid);
    }

    #[tokio::test]
    async fn icloud_mock_330_webstream_webasseturls_cache_and_revocation_e2e() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let jpeg_bytes = Arc::new(make_test_jpeg(1600, 1000, [30, 50, 80]));
        let phase = Arc::new(AtomicUsize::new(0));
        let webstream_calls = Arc::new(AtomicUsize::new(0));
        let redirect_calls = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let jpeg_srv = Arc::clone(&jpeg_bytes);
        let phase_srv = Arc::clone(&phase);
        let ws_calls_srv = Arc::clone(&webstream_calls);
        let redir_srv = Arc::clone(&redirect_calls);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let jpeg_c = Arc::clone(&jpeg_srv);
                let phase_c = Arc::clone(&phase_srv);
                let ws_c = Arc::clone(&ws_calls_srv);
                let red_c = Arc::clone(&redir_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.ends_with("/sharedstreams/webstream") {
                        let call_num = ws_c.fetch_add(1, Ordering::SeqCst);
                        if call_num == 0 {
                            red_c.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"X-Apple-MMe-Host":"p42-sharedstreams.icloud.com"}"#;
                            let resp = format!(
                                "HTTP/1.1 330 Redirect\r\nX-Apple-MMe-Host: p42-sharedstreams.icloud.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                        let cur_phase = phase_c.load(Ordering::SeqCst);
                        let body = if cur_phase == 0 {
                            json!({
                                "streamName": "Mock Family Album",
                                "streamCtag": "ctag-1",
                                "photos": [
                                    {
                                        "photoGuid": "guid-1",
                                        "caption": "Beach Sunset",
                                        "dateCreated": "2026-06-01T12:00:00Z",
                                        "derivatives": {
                                            "512": { "checksum": "cs-small", "width": 512, "height": 320, "fileSize": 10000 },
                                            "1600": { "checksum": "cs-1", "width": 1600, "height": 1000, "fileSize": 45000 }
                                        }
                                    },
                                    {
                                        "photoGuid": "guid-2",
                                        "caption": "Mountain Hike",
                                        "dateCreated": "2026-06-02T12:00:00Z",
                                        "derivatives": {
                                            "1600": { "checksum": "cs-2", "width": 1600, "height": 1000, "fileSize": 46000 }
                                        }
                                    },
                                    {
                                        "photoGuid": "guid-video-only",
                                        "mediaAssetType": "video",
                                        "derivatives": {
                                            "720p": { "checksum": "cs-vid", "width": 1280, "height": 720, "fileSize": 999999 }
                                        }
                                    }
                                ]
                            })
                        } else {
                            // Phase 1: guid-2 was revoked/deleted from iCloud Shared Album!
                            json!({
                                "streamName": "Mock Family Album",
                                "streamCtag": "ctag-2",
                                "photos": [
                                    {
                                        "photoGuid": "guid-1",
                                        "caption": "Beach Sunset",
                                        "dateCreated": "2026-06-01T12:00:00Z",
                                        "derivatives": {
                                            "1600": { "checksum": "cs-1", "width": 1600, "height": 1000, "fileSize": 45000 }
                                        }
                                    }
                                ]
                            })
                        };
                        let body_s = body.to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body_s.len(),
                            body_s
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.ends_with("/sharedstreams/webasseturls") {
                        let body = json!({
                            "locations": {
                                "cvws.icloud-content.com": { "hosts": ["cvws.icloud-content.com"] }
                            },
                            "items": {
                                "cs-1": { "url_location": "cvws.icloud-content.com", "url_path": "/cdn/photo1.jpg" },
                                "cs-2": { "url_location": "cvws.icloud-content.com", "url_path": "/cdn/photo2.jpg" }
                            }
                        }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/cdn/") {
                        let resp_hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            jpeg_c.len()
                        );
                        let _ = stream.write_all(resp_hdr.as_bytes()).await;
                        let _ = stream.write_all(&jpeg_c).await;
                    }
                });
            }
        });

        let cfg = ScreensaverConfig {
            enabled: true,
            sources: vec![ScreensaverSourceConfig::IcloudSharedAlbum {
                id: "icloud-test".into(),
                label: "Test Album".into(),
                token: "B0N59UlCqEPDuj".into(),
                enabled: true,
                priority: 10,
                poll_minutes: 30,
            }],
            ..Default::default()
        };
        let svc = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        svc.set_mock_base_url("icloud-test", format!("http://127.0.0.1:{port}"));

        let sum1 = svc.sync_album("icloud-test").await.unwrap();
        assert_eq!(redirect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sum1.label, "Mock Family Album");
        assert_eq!(sum1.photo_count, 2); // pure video asset ignored
        assert_eq!(sum1.cached_count, 2);

        // Verify shard host was persisted in SQLite.
        let persisted_host: Option<String> = svc
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT resolved_shard_host FROM albums WHERE album_id = 'icloud-test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            persisted_host.as_deref(),
            Some("p42-sharedstreams.icloud.com")
        );

        // Phase 1: Revoke guid-2 and sync again.
        phase.store(1, Ordering::SeqCst);
        let sum2 = svc.sync_album("icloud-test").await.unwrap();
        assert_eq!(sum2.photo_count, 1);
        assert_eq!(sum2.cached_count, 1);

        let remaining_guids: Vec<String> = {
            let db = svc.db.lock().unwrap();
            let mut stmt = db
                .prepare("SELECT guid FROM photos WHERE album_id = 'icloud-test'")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .filter_map(Result::ok)
                .collect()
        };
        assert_eq!(remaining_guids, vec!["guid-1".to_string()]);

        server.abort();
    }

    fn make_textured_test_jpeg(width: u32, height: u32, variant: u32) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(variant + 1);
        for by in (0..height).step_by(4) {
            for bx in (0..width).step_by(4) {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let r = ((state >> 24) & 0xFF) as u8;
                let g = ((state >> 32) & 0xFF) as u8;
                let b = ((state >> 40) & 0xFF) as u8;
                for dy in 0..4 {
                    for dx in 0..4 {
                        if bx + dx < width && by + dy < height {
                            img.put_pixel(bx + dx, by + dy, Rgb([r, g, b]));
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 85)
            .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[tokio::test]
    async fn large_album_fair_share_sync_avoids_thrashing_and_hydrates_on_demand() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");

        // Build 10 distinct ~110-135 KB JPEGs so 3 fit comfortably under a 3 * 140 KiB budget
        // while 4 would exceed it.
        let mut raw_jpegs: Vec<Vec<u8>> = Vec::with_capacity(10);
        for i in 0..10u32 {
            raw_jpegs.push(make_textured_test_jpeg(1600, 1000, i));
        }
        let sample_processed = process_and_strip_photo(&raw_jpegs[0], DEFAULT_MAX_LONG_EDGE).unwrap();
        let photo_sz = sample_processed.jpeg_bytes.len() as u64;
        // Budget fits ~3 photos and >= 3 * ESTIMATED_CACHED_PHOTO_BYTES when photo_sz <= 140 KiB,
        // or 3 * photo_sz + 1024 if larger.
        let budget = (3 * ESTIMATED_CACHED_PHOTO_BYTES).max(3 * photo_sz + 1024);

        let jpegs = Arc::new(raw_jpegs);
        let webasseturls_calls = Arc::new(AtomicUsize::new(0));
        let cdn_calls = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let jpegs_srv = Arc::clone(&jpegs);
        let wau_srv = Arc::clone(&webasseturls_calls);
        let cdn_srv = Arc::clone(&cdn_calls);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let jpegs_c = Arc::clone(&jpegs_srv);
                let wau_c = Arc::clone(&wau_srv);
                let cdn_c = Arc::clone(&cdn_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.ends_with("/sharedstreams/webstream") {
                        let photos: Vec<Value> = (0..10)
                            .map(|i| {
                                json!({
                                    "photoGuid": format!("guid-{i}"),
                                    "caption": format!("Photo {i}"),
                                    "dateCreated": format!("2026-06-{:02}T12:00:00Z", i + 1),
                                    "derivatives": {
                                        "1600": {
                                            "checksum": format!("cs-{i}"),
                                            "width": 1600,
                                            "height": 1000,
                                            "fileSize": jpegs_c[i].len() as u64
                                        }
                                    }
                                })
                            })
                            .collect();
                        let body_s = json!({
                            "streamName": "Large Mock Album",
                            "streamCtag": "ctag-10",
                            "photos": photos
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body_s.len(),
                            body_s
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.ends_with("/sharedstreams/webasseturls") {
                        wau_c.fetch_add(1, Ordering::SeqCst);
                        let mut items = serde_json::Map::new();
                        for i in 0..10 {
                            items.insert(
                                format!("cs-{i}"),
                                json!({
                                    "url_location": "cvws.icloud-content.com",
                                    "url_path": format!("/cdn/photo-{i}.jpg")
                                }),
                            );
                        }
                        let body = json!({
                            "locations": {
                                "cvws.icloud-content.com": { "hosts": ["cvws.icloud-content.com"] }
                            },
                            "items": items
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if let Some(rest) = target.strip_prefix("/cdn/photo-")
                        && let Some(idx_str) = rest.strip_suffix(".jpg")
                        && let Ok(idx) = idx_str.parse::<usize>()
                        && idx < jpegs_c.len()
                    {
                        cdn_c.fetch_add(1, Ordering::SeqCst);
                        let bytes = &jpegs_c[idx];
                        let resp_hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(resp_hdr.as_bytes()).await;
                        let _ = stream.write_all(bytes).await;
                    }
                });
            }
        });

        let cfg = ScreensaverConfig {
            enabled: true,
            sources: vec![ScreensaverSourceConfig::IcloudSharedAlbum {
                id: "icloud-large".into(),
                label: "Large Album".into(),
                token: "B0N59UlCqEPDuj".into(),
                enabled: true,
                priority: 10,
                poll_minutes: 30,
            }],
            ..Default::default()
        };
        let svc = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        svc.set_cache_budget_bytes_override(budget);
        svc.set_mock_base_url("icloud-large", format!("http://127.0.0.1:{port}"));

        // 1. First sync: caches only up to fair-share budget while indexing all 10 photos.
        let sum1 = svc.sync_album("icloud-large").await.unwrap();
        assert_eq!(sum1.photo_count, 10);
        assert!(
            sum1.cached_count <= 3 && sum1.cached_count >= 1,
            "expected 1..=3 cached photos under tiny budget, got {}",
            sum1.cached_count
        );
        assert!(
            svc.cache_bytes() <= budget,
            "cache bytes {} exceeded budget {}",
            svc.cache_bytes(),
            budget
        );
        let pool_len = svc.playback.lock().unwrap().scheduler.pool_len();
        assert_eq!(pool_len, 10, "scheduler must shuffle across full 10-photo pool");

        let wau_after_first = webasseturls_calls.load(Ordering::SeqCst);
        let cdn_after_first = cdn_calls.load(Ordering::SeqCst);
        assert_eq!(wau_after_first, 1);

        // 2. Second sync: downloads 0 evicted/deferred photos (zero thrashing!).
        let sum2 = svc.sync_album("icloud-large").await.unwrap();
        assert_eq!(sum2.photo_count, 10);
        assert_eq!(
            webasseturls_calls.load(Ordering::SeqCst),
            wau_after_first,
            "second sync_album must not call webasseturls for evicted/deferred photos"
        );
        assert_eq!(
            cdn_calls.load(Ordering::SeqCst),
            cdn_after_first,
            "second sync_album must not download evicted/deferred photos"
        );

        // 3. Rotate across all 10 photos in the pool and hydrate uncached ones on demand.
        svc.start(None, Some("classic"), false, "classic", "alternate")
            .unwrap();
        let mut seen_guids = HashSet::new();
        for step in 0..10 {
            let pres = if step == 0 {
                svc.playback
                    .lock()
                    .unwrap()
                    .scheduler
                    .current_presentation()
                    .cloned()
                    .unwrap()
            } else {
                svc.next_slide(false, "classic").unwrap()
            };
            let hydrated = svc
                .hydrate_slide(pres, false, "classic")
                .await
                .expect("online hydration must succeed");
            assert!(
                hydrated.primary.asset_path.is_file(),
                "hydrated asset must exist on disk"
            );
            assert!(
                svc.cache_bytes() <= budget,
                "cache bytes {} exceeded budget {} during hydration step {}",
                svc.cache_bytes(),
                budget,
                step
            );
            seen_guids.insert(hydrated.primary.guid);
        }
        assert_eq!(
            seen_guids.len(),
            10,
            "full-pool shuffling must visit all 10 photos"
        );
        assert!(
            webasseturls_calls.load(Ordering::SeqCst) > wau_after_first,
            "rotating through uncached photos must hydrate on demand"
        );

        // 4. Shut down mock server (offline): next uncached slide falls back to an already-cached photo.
        server.abort();
        let mut verified_offline_fallback = false;
        for _ in 0..10 {
            let pres = svc.next_slide(false, "classic").unwrap();
            let was_uncached = !pres.primary.asset_path.is_file();
            let orig_guid = pres.primary.guid.clone();
            let hydrated = svc
                .hydrate_slide(pres, false, "classic")
                .await
                .expect("offline hydration must fall back to cached photo instead of None");
            assert!(
                hydrated.primary.asset_path.is_file(),
                "offline fallback asset must exist on disk"
            );
            if was_uncached {
                assert_ne!(
                    hydrated.primary.guid, orig_guid,
                    "offline uncached slide must fall back to a different cached photo"
                );
                verified_offline_fallback = true;
                break;
            }
        }
        assert!(
            verified_offline_fallback,
            "expected to encounter an uncached slide while offline and test fallback"
        );
    }

    #[test]
    fn shown_timestamps_are_write_coalesced_and_flushed_on_stop() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig {
                enabled: true,
                ..Default::default()
            },
            &dir.path().join("state"),
            &dir.path().join("cache"),
            true,
        )
        .unwrap();

        let first = svc
            .start(None, Some("classic"), false, "classic", "alternate")
            .unwrap()
            .expect("first demo slide");
        let mut shown_guids = vec![first.primary.guid];
        for _ in 0..4 {
            let s = svc
                .next_slide(false, "classic")
                .expect("next demo slide");
            shown_guids.push(s.primary.guid);
        }

        // Before stop/flush, SQLite must still have 0 rows with last_shown_epoch > 0.
        let flushed_before: i64 = svc
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE last_shown_epoch > 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            flushed_before, 0,
            "last_shown_epoch must be coalesced in memory until batch/stop/eviction flush"
        );

        svc.stop();

        // After stop(), all 5 shown slides must be persisted in SQLite.
        let flushed_after: i64 = svc
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE last_shown_epoch > 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(flushed_after, 5);
        for guid in &shown_guids {
            let ts: i64 = svc
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT last_shown_epoch FROM photos WHERE guid = ?1",
                    params![guid],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(ts > 0, "expected flushed timestamp > 0 for {guid}");
        }
    }

    #[test]
    fn google_photos_url_and_cdn_ssrf_guards() {
        assert_eq!(
            parse_google_photos_share_url("https://photos.app.goo.gl/AbCdEf12345_-").unwrap(),
            "https://photos.app.goo.gl/AbCdEf12345_-"
        );
        assert_eq!(
            parse_google_photos_share_url("http://photos.app.goo.gl/AbCdEf12345").unwrap(),
            "https://photos.app.goo.gl/AbCdEf12345"
        );
        assert_eq!(
            parse_google_photos_share_url("photos.app.goo.gl/AbCdEf12345/").unwrap(),
            "https://photos.app.goo.gl/AbCdEf12345"
        );
        assert_eq!(
            parse_google_photos_share_url("https://photos.app.goo.gl/AbCdEf12345?si=xyz#frag")
                .unwrap(),
            "https://photos.app.goo.gl/AbCdEf12345?si=xyz"
        );
        assert_eq!(
            parse_google_photos_share_url(
                "https://photos.google.com/share/AF1QipN_album_123?key=Gv1sRgCK"
            )
            .unwrap(),
            "https://photos.google.com/share/AF1QipN_album_123?key=Gv1sRgCK"
        );
        assert_eq!(
            parse_google_photos_share_url(
                "https://photos.google.com/u/0/share/AF1QipN_album_123?key=Gv1sRgCK"
            )
            .unwrap(),
            "https://photos.google.com/u/0/share/AF1QipN_album_123?key=Gv1sRgCK"
        );
        // Single-photo deep-links inside a shared album normalize to /share/<id>?key=<key>.
        assert_eq!(
            parse_google_photos_share_url(
                "https://photos.google.com/share/AF1QipN_album_123/photo/AF1QipM_photo_999?key=Gv1sRgCK#section"
            )
            .unwrap(),
            "https://photos.google.com/share/AF1QipN_album_123?key=Gv1sRgCK"
        );
        assert_eq!(
            parse_google_photos_share_url(
                "http://photos.google.com/u/1/share/AF1QipN_album_123/photo/AF1QipM_photo_999?key=Gv1sRgCK"
            )
            .unwrap(),
            "https://photos.google.com/share/AF1QipN_album_123?key=Gv1sRgCK"
        );
        assert_eq!(
            parse_google_photos_share_url(
                "Family Vacation\n\u{200E}https://photos.app.goo.gl/AbCdEf12345.\u{200E}"
            )
            .unwrap(),
            "https://photos.app.goo.gl/AbCdEf12345"
        );

        let priv_err =
            parse_google_photos_share_url("https://photos.google.com/album/AF1QipPrivate123")
                .unwrap_err()
                .to_string();
        assert!(
            priv_err.contains("Create link"),
            "expected helpful private Google album message, got '{priv_err}'"
        );

        for bad_share in [
            "",
            "http://evil.com/AbCdEf12345",
            "https://photos.app.goo.gl/",
            "https://photos.app.goo.gl/a/b",
            "https://photos.google.com/",
            "https://photos.google.com/share/",
            "https://photos.google.com/other/AF1QipN_album",
            "https://photos.google.com/share/AF1QipN/../secret?key=abc",
            "https://photos.google.com/share/AF1QipN/photo/bad$id?key=abc",
            "https://photos.app.goo.gl:443/AbCdEf12345",
            "http://photos.app.goo.gl:80/AbCdEf12345",
            "https://photos.google.com:8443/share/AF1QipN?key=abc",
            "https://user:pass@photos.app.goo.gl/AbCdEf12345",
            "https://@photos.app.goo.gl/AbCdEf12345",
            "https://photos.app.goo.gl.evil.com/AbCdEf12345",
            "https://evil.com/x https://photos.app.goo.gl/AbCdEf12345",
            "https://127.0.0.1/share/AF1QipN",
            "http://127.0.0.1/share/AF1QipN",
            "https://[::1]/share/AF1QipN",
            "javascript:alert(1)",
        ] {
            assert!(
                parse_google_photos_share_url(bad_share).is_err(),
                "expected share URL rejection for '{bad_share}'"
            );
        }

        assert!(
            validate_google_cdn_url("https://lh3.googleusercontent.com/pw/AP1GczMxyz123=w1600-h1600")
                .is_ok()
        );
        assert!(
            validate_google_cdn_url("https://lh9.googleusercontent.com/p/AP1GczMxyz123").is_ok()
        );
        let metadata_ip_url = format!("https://{}.{}.{}.{}/latest/meta-data/", 169, 254, 169, 254);
        for bad_cdn in [
            "",
            "http://lh3.googleusercontent.com/pw/AP1GczMxyz123",
            "https://lh3.googleusercontent.com/",
            "https://lh3.googleusercontent.com/pw/",
            "https://lh3.googleusercontent.com/pw/../secret",
            "https://lh10.googleusercontent.com/pw/AP1GczMxyz123",
            "https://lhx.googleusercontent.com/pw/AP1GczMxyz123",
            "https://evil.lh3.googleusercontent.com/pw/AP1GczMxyz123",
            "https://lh3.googleusercontent.com.evil.com/pw/AP1GczMxyz123",
            "https://lh3.googleusercontent.com:8443/pw/AP1GczMxyz123",
            "https://lh3.googleusercontent.com:443/pw/AP1GczMxyz123",
            "https://user@lh3.googleusercontent.com/pw/AP1GczMxyz123",
            "https://lh3.googleusercontent.com/pw/AP1GczMxyz123#frag",
            "https://127.0.0.1/pw/AP1GczMxyz123",
            metadata_ip_url.as_str(),
        ] {
            assert!(
                validate_google_cdn_url(bad_cdn).is_err(),
                "expected CDN URL rejection for '{bad_cdn}'"
            );
        }
    }

    #[tokio::test]
    async fn google_photos_mock_redirect_af_init_parse_cache_and_revocation_e2e() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let jpeg1 = Arc::new(make_test_jpeg(1600, 1000, [40, 80, 120]));
        let jpeg2 = Arc::new(make_test_jpeg(900, 1200, [140, 70, 50]));
        let phase = Arc::new(AtomicUsize::new(0));
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let requested_cdn_paths = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let j1_srv = Arc::clone(&jpeg1);
        let j2_srv = Arc::clone(&jpeg2);
        let phase_srv = Arc::clone(&phase);
        let redir_srv = Arc::clone(&redirect_hits);
        let paths_srv = Arc::clone(&requested_cdn_paths);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let j1 = Arc::clone(&j1_srv);
                let j2 = Arc::clone(&j2_srv);
                let ph = Arc::clone(&phase_srv);
                let red = Arc::clone(&redir_srv);
                let paths = Arc::clone(&paths_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target == "/ShortKey123" {
                        red.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/share/MockAlbumId?key=MockShareKey\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/share/MockAlbumId") {
                        let cur_phase = ph.load(Ordering::SeqCst);
                        let data_json = if cur_phase == 0 {
                            json!([
                                null,
                                [
                                    [
                                        "gp-uid-1",
                                        ["https://lh3.googleusercontent.com/pw/TOKEN_ONE=w400-h250-no", 1600, 1000],
                                        1_700_000_000_000_i64
                                    ],
                                    [
                                        "gp-uid-2",
                                        ["https://lh5.googleusercontent.com/pw/TOKEN_TWO=s0", 900, 1200],
                                        1_710_000_000_000_i64
                                    ]
                                ]
                            ])
                        } else {
                            // Phase 1: gp-uid-2 revoked/removed from shared album!
                            json!([
                                null,
                                [
                                    [
                                        "gp-uid-1",
                                        ["https://lh3.googleusercontent.com/pw/TOKEN_ONE=w400-h250-no", 1600, 1000],
                                        1_700_000_000_000_i64
                                    ]
                                ]
                            ])
                        };
                        let html = format!(
                            "<!doctype html><html><head><meta property=\"og:title\" content=\"Summer in Kyoto &amp; Nara\"></head>\
                             <body><script>AF_initDataCallback({{key: 'ds:1', hash: '1', data:{}, sideChannel: {{}}}});</script></body></html>",
                            data_json
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/pw/") {
                        paths.lock().unwrap().push(target.to_string());
                        let bytes = if target.contains("TOKEN_ONE") {
                            &j1
                        } else {
                            &j2
                        };
                        let resp_hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(resp_hdr.as_bytes()).await;
                        let _ = stream.write_all(bytes).await;
                    }
                });
            }
        });

        let cfg = ScreensaverConfig {
            enabled: true,
            sources: vec![ScreensaverSourceConfig::GooglePhotosSharedAlbum {
                id: "gp-test".into(),
                label: "Fallback Label".into(),
                share_url: "https://photos.app.goo.gl/ShortKey123".into(),
                enabled: true,
                priority: 15,
                poll_minutes: 30,
            }],
            ..Default::default()
        };
        let svc = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        svc.set_mock_base_url("gp-test", format!("http://127.0.0.1:{port}"));

        // Phase 0: 302 redirect followed, og:title parsed, AF_initDataCallback parsed, =w1600-h1600 fetched & cached.
        let sum1 = svc.sync_album("gp-test").await.unwrap();
        assert_eq!(redirect_hits.load(Ordering::SeqCst), 1);
        assert_eq!(sum1.kind, "google_photos_shared_album");
        assert_eq!(sum1.label, "Summer in Kyoto & Nara");
        assert_eq!(sum1.photo_count, 2);
        assert_eq!(sum1.cached_count, 2);

        let cdn_paths = requested_cdn_paths.lock().unwrap().clone();
        assert!(cdn_paths.contains(&"/pw/TOKEN_ONE=w1600-h1600".to_string()));
        assert!(cdn_paths.contains(&"/pw/TOKEN_TWO=w1600-h1600".to_string()));

        let (ts1, sha2_before): (i64, String) = {
            let db = svc.db.lock().unwrap();
            let t1 = db
                .query_row(
                    "SELECT taken_at_epoch FROM photos WHERE album_id = 'gp-test' AND guid = 'gp-uid-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let s2 = db
                .query_row(
                    "SELECT asset_sha256 FROM photos WHERE album_id = 'gp-test' AND guid = 'gp-uid-2'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (t1, s2)
        };
        assert_eq!(ts1, 1_700_000_000);
        assert!(cache_dir.join(format!("assets/{sha2_before}.jpg")).is_file());

        // Phase 1: Revoke gp-uid-2 and verify SQLite row + disk file are purged.
        phase.store(1, Ordering::SeqCst);
        let sum2 = svc.sync_album("gp-test").await.unwrap();
        assert_eq!(sum2.photo_count, 1);
        assert_eq!(sum2.cached_count, 1);
        assert!(
            !cache_dir.join(format!("assets/{sha2_before}.jpg")).exists(),
            "revoked Google Photos asset file must be deleted from disk"
        );

        // Also verify omitted-UID fallback in parse_google_photos_share_html.
        let fallback_html = r#"<script>AF_initDataCallback({key: 'ds:1', data: [[["https://lh4.googleusercontent.com/pw/NO_UID_TOKEN=w800-h600", 800, 600], 1720000000000]]});</script>"#;
        let fallback_entries = parse_google_photos_share_html(fallback_html);
        assert_eq!(fallback_entries.len(), 1);
        assert!(fallback_entries[0].guid.starts_with("gp-"));
        assert_eq!(
            fallback_entries[0].base_url,
            "https://lh4.googleusercontent.com/pw/NO_UID_TOKEN"
        );
        assert_eq!(fallback_entries[0].width, 800);
        assert_eq!(fallback_entries[0].height, 600);
        assert_eq!(fallback_entries[0].taken_at_epoch, 1_720_000_000);

        server.abort();
    }

    #[test]
    fn on_this_day_matching_leap_year_and_priority_round_weaving() {
        let mk_utc = |y: i32, m: u32, d: u32| -> i64 {
            Utc.from_utc_datetime(
                &NaiveDate::from_ymd_opt(y, m, d)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .timestamp()
        };

        // Exact month/day match, 1 year vs multi-year vs same-year exclusion vs <= 0.
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2025, 11, 27), (2026, 11, 27)),
            Some(1)
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2023, 11, 27), (2026, 11, 27)),
            Some(3)
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2026, 11, 27), (2026, 11, 27)),
            None
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2027, 11, 27), (2026, 11, 27)),
            None
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2024, 11, 26), (2026, 11, 27)),
            None
        );
        assert_eq!(compute_on_this_day_years_ago(0, (2026, 11, 27)), None);

        // Leap-day Feb 29 -> Feb 28 fallback in non-leap year, NOT in leap year!
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2020, 2, 29), (2025, 2, 28)),
            Some(5)
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2020, 2, 29), (2024, 2, 28)),
            None
        );
        assert_eq!(
            compute_on_this_day_years_ago(mk_utc(2020, 2, 29), (2024, 2, 29)),
            Some(4)
        );

        assert_eq!(format_memory_badge(Some(1)), "1 year ago today");
        assert_eq!(format_memory_badge(Some(3)), "3 years ago today");
        assert_eq!(format_memory_badge(None), "");

        // Round weaving: 2 OTD photos + 7 regular photos across 2 albums.
        let ref_ymd = (2026, 7, 15);
        let mut cands = vec![
            ScheduledPhotoCandidate {
                album_id: "alb-a".into(),
                album_label: "Album A".into(),
                guid: "otd-1".into(),
                caption: "Memory 1".into(),
                taken_at_epoch: mk_utc(2023, 7, 15),
                width: 1600,
                height: 1000,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: "default".into(),
                asset_path: PathBuf::from("/tmp/otd1.jpg"),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            },
            ScheduledPhotoCandidate {
                album_id: "alb-b".into(),
                album_label: "Album B".into(),
                guid: "otd-2".into(),
                caption: "Memory 2".into(),
                taken_at_epoch: mk_utc(2025, 7, 15),
                width: 1600,
                height: 1000,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: "default".into(),
                asset_path: PathBuf::from("/tmp/otd2.jpg"),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            },
        ];
        for i in 0..7 {
            cands.push(ScheduledPhotoCandidate {
                album_id: if i % 2 == 0 { "alb-a" } else { "alb-b" }.into(),
                album_label: "Album".into(),
                guid: format!("reg-{i}"),
                caption: format!("Reg {i}"),
                taken_at_epoch: mk_utc(2024, 3, 1 + i as u32),
                width: 1600,
                height: 1000,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: "default".into(),
                asset_path: PathBuf::from(format!("/tmp/reg{i}.jpg")),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            });
        }

        let mut sched = PhotoScheduler::with_seed(42);
        let hidden = HashSet::new();
        sched.rebuild_with_options(cands.clone(), &[], &hidden, "alternate", true, Some(ref_ymd));
        assert_eq!(sched.on_this_day_count(), 2);

        let mut round1_guids = Vec::new();
        let mut round1_badges = Vec::new();
        for _ in 0..9 {
            let slide = sched.next_presentation(false, "classic").unwrap();
            round1_guids.push(slide.primary.guid);
            round1_badges.push(slide.primary.memory_badge);
        }
        // Round opens with an On This Day memory at index 0, and weaves the 2nd at index 3.
        assert!(
            round1_guids[0].starts_with("otd-"),
            "round must open with On This Day photo: {round1_guids:?}"
        );
        assert!(
            round1_guids[3].starts_with("otd-"),
            "2nd On This Day photo must be woven at slot 3: {round1_guids:?}"
        );
        assert!(
            round1_badges[0] == "3 years ago today" || round1_badges[0] == "1 year ago today",
            "unexpected badge: {:?}",
            round1_badges[0]
        );
        // All 9 unique photos visited without trapping playback in an OTD-only loop!
        let unique: HashSet<&str> = round1_guids.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), 9);

        // Toggling on_this_day_priority = false clears badges & priority.
        sched.rebuild_with_options(cands, &[], &hidden, "alternate", false, Some(ref_ymd));
        assert_eq!(sched.on_this_day_count(), 0);
        for _ in 0..9 {
            let slide = sched.next_presentation(false, "classic").unwrap();
            assert!(slide.primary.memory_badge.is_empty());
        }

        // Demo fixtures also seed live On This Day badges ("2 years ago today" & "4 years ago today").
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig {
                enabled: true,
                ..Default::default()
            },
            &dir.path().join("state"),
            &dir.path().join("cache"),
            true,
        )
        .unwrap();
        let first_demo = svc
            .start(None, Some("classic"), false, "classic", "alternate")
            .unwrap()
            .unwrap();
        assert!(
            first_demo.primary.memory_badge == "2 years ago today"
                || first_demo.primary.memory_badge == "4 years ago today",
            "expected demo round to open with live On This Day badge, got '{}'",
            first_demo.primary.memory_badge
        );
        assert!(
            !first_demo.primary.location_label.is_empty(),
            "expected demo photo to carry coarse location_label"
        );
    }

    #[test]
    fn coarse_location_sanitizer_and_subtitle_formatter() {
        assert_eq!(sanitize_coarse_location("  Rome, Italy  "), "Rome, Italy");
        assert_eq!(sanitize_coarse_location("Zermatt,\x00 Switzerland\n"), "Zermatt, Switzerland");
        // Reject raw GPS coordinate strings so coordinates never leak onto the display.
        assert_eq!(sanitize_coarse_location("32.0853, 34.7818"), "");
        assert_eq!(sanitize_coarse_location("-33.8688, 151.2093"), "");
        assert_eq!(sanitize_coarse_location("32°05'07\"N, 34°46'54\"E"), "");
        assert_eq!(sanitize_coarse_location("32.0853 34.7818"), "");
        // Cap at 48 characters.
        let long_loc = "Very Long Municipality Name That Exceeds Forty Eight Characters, Country";
        let sanitized = sanitize_coarse_location(long_loc);
        assert!(sanitized.chars().count() <= 48);

        let nov_2024 = Utc.with_ymd_and_hms(2024, 11, 15, 12, 0, 0).unwrap().timestamp();
        // 1. location + taken_at -> "City, Country · Mon YYYY"
        assert_eq!(
            format_slide_subtitle("Zermatt, Switzerland", nov_2024, "Landscapes"),
            "Zermatt, Switzerland · Nov 2024"
        );
        // 2. location + album (no valid timestamp) -> "City, Country · Album"
        assert_eq!(
            format_slide_subtitle("Amalfi, Italy", 0, "Trips"),
            "Amalfi, Italy · Trips"
        );
        // 3. taken_at + album (no location / rejected GPS coords) -> "Mon YYYY · Album"
        assert_eq!(
            format_slide_subtitle("32.0853, 34.7818", nov_2024, "Family Favorites"),
            "Nov 2024 · Family Favorites"
        );
        // 4. single non-empty field fallback
        assert_eq!(format_slide_subtitle("Lisbon, Portugal", 0, ""), "Lisbon, Portugal");
        assert_eq!(format_slide_subtitle("", nov_2024, ""), "Nov 2024");
        assert_eq!(format_slide_subtitle("", 0, "Portraits"), "Portraits");
        assert_eq!(format_slide_subtitle("", 0, ""), "");
    }

    #[tokio::test]
    async fn http_plugin_provider_parses_city_and_country_into_location_label() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let body = json!({
                    "album_name": "Travel Feed",
                    "photos": [
                        {
                            "guid": "p-city-country",
                            "caption": "Autumn Canal",
                            "taken_at_epoch": 1731672000,
                            "width": 1600,
                            "height": 1000,
                            "city": "Kyoto",
                            "country": "Japan",
                            "url": format!("http://127.0.0.1:{port}/p1.jpg")
                        },
                        {
                            "guid": "p-gps-rejected",
                            "caption": "Hidden Coords",
                            "taken_at_epoch": 1731672000,
                            "width": 1600,
                            "height": 1000,
                            "location": "32.0853, 34.7818",
                            "url": format!("http://127.0.0.1:{port}/p2.jpg")
                        }
                    ]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let provider = HttpPluginPhotoProvider::new(
            "plug-loc",
            "Travel",
            format!("http://127.0.0.1:{port}"),
            None,
            30,
        )
        .unwrap();
        let manifest = provider.sync_manifest(None).await.unwrap();
        server.abort();
        assert_eq!(manifest.assets.len(), 2);
        assert_eq!(manifest.assets[0].location_label, "Kyoto, Japan");
        assert_eq!(manifest.assets[1].location_label, "");
    }

    #[tokio::test]
    async fn http_plugin_provider_pins_bearer_to_origin_and_blocks_ssrf() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cross_port = listener.local_addr().unwrap().port();
        let saw_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_auth_srv = Arc::clone(&saw_auth);
        let server = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("authorization:") {
                saw_auth_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = b"IMG";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(body).await;
        });

        let make_asset = |url: String| PhotoAsset {
            guid: "g1".into(),
            checksum: "c1".into(),
            caption: String::new(),
            taken_at_epoch: 0,
            width: 100,
            height: 100,
            media_type: "image".into(),
            location_label: String::new(),
            derivative_id: None,
            local_path: None,
            plugin_url: Some(url),
            people: Vec::new(),
            focal_x: None,
            focal_y: None,
            focal_source: None,
        };

        // 1. Cross-origin fetch must NOT receive Bearer token.
        let provider = HttpPluginPhotoProvider::new(
            "plug-pin",
            "Pin",
            "https://photos.example.com",
            Some("super-secret-bearer".into()),
            30,
        )
        .unwrap();
        // Non-loopback endpoint must reject loopback asset URL (127.0.0.1:8765) and link-local IMDS.
        assert!(
            provider
                .fetch_asset(&make_asset("http://127.0.0.1:8765/mcp".into()), 1024)
                .await
                .is_err()
        );
        let imds_url = format!("http://{}.{}.{}.{}/latest/meta-data/", 169, 254, 169, 254);
        assert!(
            provider
                .fetch_asset(&make_asset(imds_url), 1024)
                .await
                .is_err()
        );

        // Loopback endpoint allows loopback cross-port fetch, but MUST NOT send Bearer to different port/origin.
        let loopback_provider = HttpPluginPhotoProvider::new(
            "plug-loop",
            "Loop",
            "http://127.0.0.1:1",
            Some("super-secret-bearer".into()),
            30,
        )
        .unwrap();
        let bytes = loopback_provider
            .fetch_asset(&make_asset(format!("http://127.0.0.1:{cross_port}/p.jpg")), 1024)
            .await
            .unwrap();
        assert_eq!(bytes, b"IMG");
        assert!(!saw_auth.load(std::sync::atomic::Ordering::SeqCst));
        server.await.unwrap();
    }

    fn indexed_portraits(dir: &Path) -> ScreensaverService {
        let photos = dir.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        for i in 0..6 {
            std::fs::write(
                photos.join(format!("frame-{i}.jpg")),
                make_test_jpeg(48, 72, [20 + i * 30, 40, 80]),
            ).unwrap();
        }
        let cfg = ScreensaverConfig {
            sources: vec![ScreensaverSourceConfig::LocalFolder {
                id: "portraits".into(),
                label: "Portraits".into(),
                path: photos,
                enabled: true,
                priority: 10,
            }],
            ..Default::default()
        };
        let svc = ScreensaverService::new(cfg, dir, &dir.join("cache"), false).unwrap();
        svc.sync_local_sources_blocking().unwrap();
        svc.rebuild_scheduler("alternate").unwrap();
        svc
    }

    #[tokio::test]
    async fn neighbor_lookahead_replays_exact_pairs_and_never_counts_as_shown() {
        let dir = tempdir().unwrap();
        let svc = indexed_portraits(dir.path());
        let first = svc.start(None, Some("diptych"), false, "classic", "alternate")
            .unwrap().unwrap();
        svc.flush_shown_timestamps();
        let (prev, next) = svc.peek_neighbors(false, "classic");
        assert!(prev.is_none());
        let next = next.unwrap();
        assert!(next.secondary.is_some());
        assert_eq!(svc.peek_neighbors(false, "classic").1.as_ref(), Some(&next));
        // Force a disk-cache lookup for a path missing from the reservation. Hydration
        // must repair that reservation without replacing the current presentation.
        let cold = {
            let mut pb = svc.playback.lock().unwrap();
            let (_, _, reserved) = pb.scheduler.upcoming.as_mut().unwrap();
            reserved.primary.asset_path.clear();
            reserved.clone()
        };
        assert_eq!(svc.hydrate_neighbor_slide(cold).await.as_ref(), Some(&next));
        assert_eq!(svc.peek_neighbors(false, "classic").1.as_ref(), Some(&next));
        assert_eq!(svc.current_presentation().as_ref(), Some(&first));
        assert!(svc.dirty_shown.lock().unwrap().is_empty());
        assert_eq!(svc.next_slide(false, "classic").as_ref(), Some(&next));
        assert_eq!(svc.dirty_shown.lock().unwrap().len(), 2);
        svc.flush_shown_timestamps();
        let (back, upcoming) = svc.peek_neighbors(false, "classic");
        assert_eq!(back.as_ref(), Some(&first));
        assert!(svc.dirty_shown.lock().unwrap().is_empty());
        assert_eq!(svc.prev_slide(), back);
        assert_eq!(svc.peek_neighbors(false, "classic").1.as_ref(), Some(&next));
        assert_eq!(svc.next_slide(false, "classic"), Some(next));
        assert_eq!(svc.next_slide(false, "classic"), upcoming);

        // A speculative miss must never pick a different photo or advance playback.
        let current = svc.current_presentation().unwrap();
        let mut missing = current.clone();
        missing.primary.asset_path = dir.path().join("missing.jpg");
        missing.primary.guid = "unknown".into();
        svc.flush_shown_timestamps();
        assert!(svc.hydrate_neighbor_slide(missing).await.is_none());
        assert_eq!(svc.current_presentation(), Some(current));
        assert!(svc.dirty_shown.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn album_covers_follow_the_playable_pool_without_advancing_or_fetching() {
        let dir = tempdir().unwrap();
        let svc = indexed_portraits(dir.path());
        let pres = svc.start(None, None, true, "classic", "alternate").unwrap().unwrap();
        let slide = svc.hydrate_slide(pres, true, "classic").await.unwrap();
        assert!(svc.album_cover_paths(0).is_empty());
        let before = svc.current_presentation();
        let covers = svc.album_cover_paths(8);
        assert_eq!(covers.len(), 1);
        assert_eq!(covers[0].0, "portraits");
        assert!(covers[0].1.is_file());
        assert_eq!(svc.current_presentation(), before);
        svc.hide_current_slot_with_on_this_day("primary", true, "classic", "alternate", true).unwrap();
        assert!(!svc.album_cover_paths(8).iter().any(|(_, path)| path == &slide.primary.asset_path));
    }

    #[test]
    fn neighbor_reservation_respects_orientation_style_catalog_and_hide() {
        let dir = tempdir().unwrap();
        let svc = indexed_portraits(dir.path());
        let first = svc.start(None, None, false, "classic", "alternate").unwrap().unwrap();
        let pair = svc.peek_neighbors(false, " Memories ").1.unwrap();
        assert!(pair.secondary.is_some());
        let portrait = svc.peek_neighbors(true, "memories").1.unwrap();
        assert!(portrait.secondary.is_none());
        assert_eq!(portrait.primary.guid, pair.primary.guid);
        let single = svc.peek_neighbors(false, "classic").1.unwrap();
        assert!(single.secondary.is_none());
        assert_eq!(single.primary.guid, pair.primary.guid);
        assert_eq!(svc.current_presentation(), Some(first));
        assert_eq!(svc.next_slide(false, " CLASSIC "), Some(single));
        svc.peek_neighbors(false, "classic");
        svc.apply_style_change(false, "diptych").unwrap();
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
        svc.peek_neighbors(false, "diptych");
        svc.rebuild_scheduler("shuffle").unwrap();
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
        svc.peek_neighbors(false, "classic");
        svc.hide_current_slot_with_on_this_day("primary", false, "classic", "shuffle", true).unwrap();
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
        svc.peek_neighbors(false, "classic");
        svc.unhide_last_with_on_this_day(false, "classic", "shuffle", true).unwrap();
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
        svc.peek_neighbors(false, "classic");
        svc.stop();
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
    }

    #[test]
    fn location_backfill_matches_guid_and_filename_and_refreshes_both_history_slots() {
        let dir = tempdir().unwrap();
        let svc = indexed_portraits(dir.path());
        let slide = svc.start(None, None, false, "diptych", "alternate").unwrap().unwrap();
        let secondary = slide.secondary.as_ref().unwrap();
        let filename: String = svc.db.lock().unwrap().query_row(
            "SELECT local_path FROM photos WHERE album_id = ?1 AND guid = ?2",
            params![secondary.album_id, secondary.guid], |row| row.get(0),
        ).unwrap();
        let name = Path::new(&filename).file_name().unwrap().to_str().unwrap();
        std::fs::remove_file(&filename).unwrap();
        svc.peek_neighbors(false, "diptych");
        let updates = [
            ("portraits".into(), slide.primary.guid.clone(), Some(" Rome ".into()), Some("Italy".into())),
            ("portraits".into(), name.into(), None, Some("Spain".into())),
            ("wrong".into(), name.into(), None, Some("France".into())),
            ("portraits".into(), slide.primary.guid.clone(), Some("32.0853, 34.7818".into()), None),
        ];
        assert_eq!(svc.update_photo_locations(&updates), 2);
        let updated = svc.current_presentation().unwrap();
        assert_eq!(updated.primary.location_label, "Rome, Italy");
        assert_eq!(updated.secondary.as_ref().unwrap().location_label, "Spain");
        assert!(svc.playback.lock().unwrap().scheduler.upcoming.is_none());
        svc.next_slide(false, "diptych").unwrap();
        assert_eq!(svc.prev_slide(), Some(updated));
        let rows = svc.load_rotation_candidates(false).unwrap().photos;
        assert!(rows.iter().any(|(_, c)| c.guid == slide.primary.guid && c.location_label == "Rome, Italy"));
        assert!(rows.iter().any(|(_, c)| c.guid == secondary.guid && c.location_label == "Spain"));
    }

    #[test]
    fn legacy_sidecar_coordinates_are_eligible_for_vision_backfill() {
        let dir = tempdir().unwrap();
        for (name, source) in [("legacy", None), ("manual", Some("manual"))] {
            std::fs::write(dir.path().join(format!("{name}.jpg")), make_test_jpeg(48, 72, [40, 60, 80])).unwrap();
            let mut meta = json!({ "focal_x": 0.3, "focal_y": 0.2 });
            if let Some(src) = source {
                meta["focal_source"] = json!(src);
            }
            std::fs::write(dir.path().join(format!("{name}.jpg.json")), meta.to_string()).unwrap();
        }
        let provider = LocalFolderPhotoProvider::new("local", "Local", dir.path().to_path_buf(), 10);
        let photos = provider.scan_sync().unwrap().assets;
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[0].focal_source.as_deref(), Some(FOCAL_SOURCE_SALIENCY));
        assert!(!is_client_authoritative_focal_source(photos[0].focal_source.as_deref().unwrap()));
        assert_eq!(photos[1].focal_source.as_deref(), Some(FOCAL_SOURCE_MANUAL));
    }

    #[test]
    fn unnamed_shared_albums_keep_distinct_sources_and_stable_retry_ids() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig::default(), dir.path(), &dir.path().join("cache"), false,
        ).unwrap();
        let add = |input| svc.add_album("", input, Some("icloud")).unwrap().id;
        let first = add("ExampleAlbumOne");
        let second = add("ExampleAlbumTwo");
        assert_eq!(second, format!("{first}-2"));
        assert_eq!(add("ExampleAlbumThree"), format!("{first}-3"));
        assert_eq!(add("https://www.icloud.com/sharedalbum/#ExampleAlbumTwo"), second);
        assert_eq!(svc.all_sources().len(), 3);
        assert_eq!(add("ExampleAlbumOne"), first);
        svc.remove_album(&first).unwrap();
        assert_eq!(add("ExampleAlbumTwo"), second);
        assert_eq!(svc.all_sources().len(), 2);
    }

    #[test]
    fn photo_scheduler_bidirectional_50_slide_history() {
        let mut sched = PhotoScheduler::with_seed(98765);
        let cands: Vec<ScheduledPhotoCandidate> = (0..60)
            .map(|i| ScheduledPhotoCandidate {
                album_id: "alb-hist".into(),
                album_label: "History Album".into(),
                guid: format!("h-{i:02}"),
                caption: format!("Slide {i}"),
                taken_at_epoch: 1_700_000_000 + i as i64 * 100,
                width: 1600,
                height: 1000,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: "default".into(),
                asset_path: PathBuf::from(format!("/tmp/h_{i:02}.jpg")),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            })
            .collect();
        sched.rebuild(cands, &[], &HashSet::new(), "alternate");

        // next x 4
        let s0 = sched.next_presentation(false, "classic").unwrap();
        let s1 = sched.next_presentation(false, "classic").unwrap();
        let s2 = sched.next_presentation(false, "classic").unwrap();
        let s3 = sched.next_presentation(false, "classic").unwrap();
        assert_ne!(s0.primary.guid, s1.primary.guid);
        assert_ne!(s2.primary.guid, s3.primary.guid);

        // prev x 2 -> s2, s1
        let back1 = sched.prev_presentation().unwrap();
        assert_eq!(back1.primary.guid, s2.primary.guid);
        let back2 = sched.prev_presentation().unwrap();
        assert_eq!(back2.primary.guid, s1.primary.guid);

        // next x 2 -> exact same s2, s3 without discarding visited slides
        let fwd1 = sched.next_presentation(false, "classic").unwrap();
        assert_eq!(fwd1, s2);
        let fwd2 = sched.next_presentation(false, "classic").unwrap();
        assert_eq!(fwd2, s3);

        // next draws a new slide s4
        let s4 = sched.next_presentation(false, "classic").unwrap();
        assert_ne!(s4.primary.guid, s3.primary.guid);

        // Advance past 50 slides (total 55 slides drawn) and verify history is capped at 50 entries.
        let mut last_drawn = s4;
        for _ in 5..55 {
            last_drawn = sched.next_presentation(false, "classic").unwrap();
        }
        assert_eq!(sched.history.len(), 50);
        let mut steps_back = 0usize;
        let mut cur = last_drawn;
        for _ in 0..60 {
            let prev = sched.prev_presentation().unwrap();
            if prev.primary.guid != cur.primary.guid {
                steps_back += 1;
                cur = prev;
            }
        }
        assert_eq!(steps_back, 49, "50-slide history allows 49 backward steps");
        // Clamping at index 0 returns the earliest kept slide cleanly.
        assert_eq!(sched.prev_presentation().unwrap().primary.guid, cur.primary.guid);
    }

    #[tokio::test]
    async fn diptych_hide_slot_undo_restore_people_and_fuzzy_album() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let portraits_dir = dir.path().join("portraits_album");
        let trips_dir = dir.path().join("summer_trips");
        std::fs::create_dir_all(&portraits_dir).unwrap();
        std::fs::create_dir_all(&trips_dir).unwrap();

        let portrait_bytes = make_test_jpeg(900, 1200, [40, 80, 120]);
        let landscape_bytes = make_test_jpeg(1280, 800, [120, 80, 40]);

        let mut p_meta = serde_json::Map::new();
        for (idx, people) in [
            vec!["Alice", "Bob"],
            vec!["Bob"],
            vec!["Carol"],
            vec![],
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("p{idx}.jpg");
            std::fs::write(portraits_dir.join(&name), &portrait_bytes).unwrap();
            p_meta.insert(name, json!({ "caption": format!("Portrait {idx}"), "people": people }));
        }
        std::fs::write(
            portraits_dir.join("metadata.json"),
            serde_json::to_vec_pretty(&p_meta).unwrap(),
        )
        .unwrap();

        for idx in 0..2 {
            std::fs::write(trips_dir.join(format!("t{idx}.jpg")), &landscape_bytes).unwrap();
        }

        let cfg = ScreensaverConfig {
            enabled: true,
            style: "diptych".to_string(),
            sources: vec![
                ScreensaverSourceConfig::LocalFolder {
                    id: "portraits-main".to_string(),
                    label: "Family Portraits".to_string(),
                    path: portraits_dir,
                    enabled: true,
                    priority: 10,
                },
                ScreensaverSourceConfig::LocalFolder {
                    id: "trips-a1b2c3".to_string(),
                    label: "Summer Trips".to_string(),
                    path: trips_dir,
                    enabled: true,
                    priority: 20,
                },
            ],
            ..Default::default()
        };

        let svc = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        svc.sync_all().await.unwrap();

        // Fuzzy album matching
        assert_eq!(svc.resolve_album_fuzzy("trips").unwrap().id, "trips-a1b2c3");
        assert_eq!(svc.resolve_album_fuzzy("FAMILY PORTRAITS").unwrap().id, "portraits-main");
        assert!(svc.resolve_album_fuzzy("nonexistent").is_none());

        // Start in diptych on portraits-main
        let slide1 = svc
            .start_with_on_this_day(Some("portraits-main"), Some("diptych"), false, "diptych", "alternate", false)
            .unwrap()
            .unwrap();
        assert_eq!(slide1.layout, "diptych");
        let left1 = slide1.primary.guid.clone();
        let right1 = slide1.secondary.as_ref().unwrap().guid.clone();

        // Hide right slot -> only right1 hidden
        let (hidden_r, slide2) = svc
            .hide_current_slot_with_on_this_day("right", false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(hidden_r, vec![right1.clone()]);
        assert_eq!(svc.hidden_count(), 1);
        assert!(slide2.is_some());

        // Undo last -> restores right1 and presents it
        let (restored, res_slide) = svc
            .unhide_last_with_on_this_day(false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(restored, vec![right1.clone()]);
        assert_eq!(svc.hidden_count(), 0);
        assert_eq!(res_slide.unwrap().primary.guid, right1);

        // Hide both on a diptych -> hides 2 guids in one batch, then unhide_last restores both
        let cur = svc
            .start_with_on_this_day(Some("portraits-main"), Some("diptych"), false, "diptych", "alternate", false)
            .unwrap()
            .unwrap();
        let expected_both = vec![
            cur.primary.guid.clone(),
            cur.secondary.as_ref().unwrap().guid.clone(),
        ];
        let (hidden_both, _) = svc
            .hide_current_slot_with_on_this_day("both", false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(hidden_both, expected_both);
        assert_eq!(svc.hidden_count(), 2);

        let (restored_both, _) = svc
            .unhide_last_with_on_this_day(false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(restored_both, expected_both);
        assert_eq!(svc.hidden_count(), 0);

        // Hide left then restore_all_hidden
        let (hidden_l, _) = svc
            .hide_current_slot_with_on_this_day("left", false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(hidden_l.len(), 1);
        assert_ne!(hidden_l[0], "");
        let _ = left1;
        assert_eq!(svc.hidden_count(), 1);
        let restored_all = svc.restore_all_hidden_with_on_this_day("alternate", false).unwrap();
        assert_eq!(restored_all, 1);
        assert_eq!(svc.hidden_count(), 0);

        // People filtering: hiding "Bob" excludes the 2 photos tagged with Bob (4 -> 2 left in portraits-main)
        let (hidden_p, _) = svc
            .hide_person("Bob", false, "diptych", "alternate", false)
            .unwrap();
        assert_eq!(hidden_p, "Bob");
        assert_eq!(svc.hidden_people_list(), vec!["Bob".to_string()]);
        assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), 2);

        let unhid = svc.unhide_person("bob", "alternate", false).unwrap();
        assert!(unhid);
        assert!(svc.hidden_people_list().is_empty());
        assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), 4);

        let settings = crate::state::DeviceSettings::default();
        let status = svc.status_json(&settings);
        assert_eq!(status["hidden_count"], 0);
        assert_eq!(status["hidden_people"], json!([]));
        let summary = svc.compact_summary(&settings);
        assert_eq!(summary["hidden_count"], 0);
        assert_eq!(summary["hidden_people"], json!([]));
    }

    #[test]
    fn rebuild_scheduler_preserves_active_slide_for_hide_current() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig::default(),
            dir.path(),
            &dir.path().join("cache"),
            true,
        )
        .unwrap();
        let started = svc
            .start_with_on_this_day(None, None, false, "memories", "alternate", true)
            .unwrap()
            .expect("started slide");
        let shown_guid = started.primary.guid.clone();

        // Simulate a background periodic sync or settings rebuild while the slide is visible.
        svc.rebuild_scheduler_with_on_this_day("alternate", true)
            .unwrap();
        let cur = svc
            .playback
            .lock()
            .unwrap()
            .scheduler
            .current_presentation()
            .cloned()
            .expect("active slide must remain current after non-invalidating rebuild");
        assert_eq!(cur.primary.guid, shown_guid);

        // Hiding the currently visible photo right after a rebuild must still succeed.
        let (hidden_guids, _) = svc
            .hide_current_slot_with_on_this_day("primary", false, "memories", "alternate", true)
            .unwrap();
        assert_eq!(hidden_guids, vec![shown_guid]);
        assert_eq!(svc.hidden_count(), 1);
    }

    #[test]
    fn infer_album_kind_auto_overrides_mismatched_dropdown_and_handles_share_links() {
        assert_eq!(
            infer_album_kind(
                "https://photos.app.goo.gl/AbCdEf12345",
                Some("icloud_shared_album")
            ),
            "google_photos_shared_album"
        );
        assert_eq!(
            infer_album_kind(
                "https://photos.google.com/share/AF1QipN/photo/AF1QipM?key=Gv1sRgCK",
                Some("icloud_shared_album")
            ),
            "google_photos_shared_album"
        );
        assert_eq!(
            infer_album_kind(
                "https://www.icloud.com/sharedalbum/he-il/#B0N59UlCqEPDuj;12345",
                Some("google_photos_shared_album")
            ),
            "icloud_shared_album"
        );
        assert_eq!(
            infer_album_kind(
                "https://share.icloud.com/photos/0a1B2c3D4e5F",
                Some("auto")
            ),
            "icloud_shared_album"
        );
        assert_eq!(
            infer_album_kind("Summer Trip photos.app.goo.gl/AbCdEf12345", None),
            "google_photos_shared_album"
        );
        assert_eq!(
            infer_album_kind("www.icloud.com/sharedalbum/#B0N59UlCqEPDuj", Some("http_plugin")),
            "icloud_shared_album"
        );
        assert_eq!(
            infer_album_kind("http://192.0.2.10:8080/photos", Some("auto")),
            "http_plugin"
        );
    }

    #[test]
    fn icloud_derivative_selector_skips_heic_and_prefers_jpeg_derivatives() {
        let photo: WebstreamPhoto = serde_json::from_value(json!({
            "photoGuid": "guid-heic",
            "derivatives": {
                "2048_HEIC": { "checksum": "cs-heic", "width": 2048, "height": 1536, "fileSize": 180000 },
                "2048": { "checksum": "cs-jpeg", "width": 2048, "height": 1536, "fileSize": 320000 },
                "LivePhotoVideo": { "checksum": "cs-live", "width": 1920, "height": 1080, "fileSize": 900000 }
            }
        }))
        .unwrap();
        let (key, deriv) = select_image_derivative(&photo).expect("selected jpeg derivative");
        assert_eq!(key, "2048");
        assert_eq!(deriv.checksum, "cs-jpeg");

        // Fallback when width/height metadata are omitted on derivatives.
        let unsized_photo: WebstreamPhoto = serde_json::from_value(json!({
            "photoGuid": "guid-unsized",
            "derivatives": {
                "720p": { "checksum": "cs-vid" },
                "2048": { "checksum": "cs-unsized-jpg" }
            }
        }))
        .unwrap();
        let (key2, deriv2) = select_image_derivative(&unsized_photo).expect("unsized fallback");
        assert_eq!(key2, "2048");
        assert_eq!(deriv2.checksum, "cs-unsized-jpg");
    }

    #[test]
    fn google_photos_html_parser_handles_single_quoted_data_and_dedups_cover() {
        let html = r#"<script>AF_initDataCallback({key: 'ds:1', hash: '2', 'data':function(){return [null, [["uid-1", ["https://lh3.googleusercontent.com/pw/COVER_AND_FIRST=w400-h300", 1600, 1200], 1720000000000]], ["album-id", "Title", ["https://lh3.googleusercontent.com/pw/COVER_AND_FIRST=w800-h600", 1600, 1200]]]}});</script>"#;
        let entries = parse_google_photos_share_html(html);
        assert_eq!(entries.len(), 1, "cover photo must not duplicate first photo");
        assert_eq!(entries[0].guid, "uid-1");
        assert_eq!(
            entries[0].base_url,
            "https://lh3.googleusercontent.com/pw/COVER_AND_FIRST"
        );
    }

    #[tokio::test]
    async fn google_photos_follows_multi_hop_redirect_with_fragment_and_blocks_signin() {
        let dir = tempdir().unwrap();
        let jpeg = Arc::new(make_test_jpeg(1280, 800, [50, 90, 130]));
        let hops = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let jpeg_srv = Arc::clone(&jpeg);
        let hops_srv = Arc::clone(&hops);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let j = Arc::clone(&jpeg_srv);
                let h = Arc::clone(&hops_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");
                    let resp = match target {
                        "/HopStart" => {
                            h.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 302 Found\r\nLocation: https://photos.app.goo.gl/HopOne#frag1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        }
                        "/HopOne" => {
                            h.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 302 Found\r\nLocation: http://photos.google.com/u/0/share/MultiHopAlbum/photo/Photo123?key=ValidKey#frag2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        }
                        "/share/MultiHopAlbum?key=ValidKey" => {
                            h.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 302 Found\r\nLocation: https://photos.google.com/share/MultiHopFinal?key=ValidKey\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        }
                        "/share/MultiHopFinal?key=ValidKey" => {
                            let html = r#"<html><head><meta property="og:title" content="Multi Hop Album"></head><body><script>AF_initDataCallback({key:'ds:1',data:[null,[["gp-mh-1",["https://lh3.googleusercontent.com/pw/MH_PHOTO=w400",1280,800],1700000000000]]]});</script></body></html>"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", html.len(), html)
                        }
                        "/SignInRedirect" => {
                            "HTTP/1.1 302 Found\r\nLocation: https://accounts.google.com/ServiceLogin?continue=https://photos.google.com\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        }
                        p if p.starts_with("/pw/MH_PHOTO") => {
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", j.len());
                            let _ = stream.write_all(hdr.as_bytes()).await;
                            let _ = stream.write_all(&j).await;
                            return;
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let provider = GooglePhotosSharedAlbumProvider::new(
            "gp-mh",
            "Multi Hop",
            "https://photos.app.goo.gl/HopStart",
            15,
            Some(format!("http://127.0.0.1:{port}")),
        )
        .unwrap();
        let manifest = provider.sync_manifest(None).await.unwrap();
        assert_eq!(hops.load(Ordering::SeqCst), 3);
        assert_eq!(manifest.album_name, "Multi Hop Album");
        assert_eq!(manifest.assets.len(), 1);

        let signin_provider = GooglePhotosSharedAlbumProvider::new(
            "gp-signin",
            "Private",
            "https://photos.app.goo.gl/SignInRedirect",
            15,
            Some(format!("http://127.0.0.1:{port}")),
        )
        .unwrap();
        let err = signin_provider.sync_manifest(None).await.unwrap_err().to_string();
        assert!(
            err.contains("sign-in"),
            "expected sign-in guidance without following accounts.google.com, got '{err}'"
        );
        let _ = dir;
        server.abort();
    }

    #[tokio::test]
    async fn handle_qr_link_auto_overrides_mismatched_kind_and_enforces_form_and_ssrf_invariants() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig::default(),
            &dir.path().join("state"),
            &dir.path().join("cache"),
            false,
        )
        .unwrap();

        let session = svc.start_qr_link_session(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 8080);

        // 1. GET form defaults to auto-detect and permits long Google Photos URLs (>= 1024).
        let (status, form_html) =
            handle_qr_link(&svc, "GET", &format!("s={}", session.session_id), "", b"").await;
        assert_eq!(status, "200 OK");
        assert!(form_html.contains(r#"<option value="auto" selected>"#));
        assert!(form_html.contains(r#"maxlength="2048""#));

        // 2. Pasting an Apple iCloud Photos link (not Shared Album) surfaces clear guidance.
        let (status, body) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session.session_id),
            "application/x-www-form-urlencoded",
            b"kind=icloud_shared_album&label=&url_or_token=https%3A%2F%2Fshare.icloud.com%2Fphotos%2F0a1B2c3D4e5F",
        )
        .await;
        assert_eq!(status, "400 Bad Request");
        assert!(body.contains("Shared Album") && body.contains("Public Website"));

        // 3. LAN QR form still rejects loopback HTTP plugin endpoints and local_folder.
        let (status, _) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session.session_id),
            "application/x-www-form-urlencoded",
            b"kind=http_plugin&label=Local&url_or_token=http%3A%2F%2F127.0.0.1%3A8765%2Fmcp",
        )
        .await;
        assert_eq!(status, "400 Bad Request");

        let (status, _) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session.session_id),
            "application/x-www-form-urlencoded",
            b"kind=local_folder&label=Etc&url_or_token=%2Fetc",
        )
        .await;
        assert_eq!(status, "400 Bad Request");

        // 4. Dropdown left on icloud_shared_album while pasting a Google Photos URL succeeds!
        let jpeg = Arc::new(make_test_jpeg(1280, 800, [80, 100, 140]));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let jpeg_srv = Arc::clone(&jpeg);
        let gp_server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let j = Arc::clone(&jpeg_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");
                    if target == "/MismatchKey123" {
                        let html = r#"<html><head><meta property="og:title" content="Auto Detected Google Album"></head><body><script>AF_initDataCallback({key:'ds:1',data:[null,[["gp-auto-1",["https://lh3.googleusercontent.com/pw/AUTO_PHOTO=w400",1280,800],1700000000000]]]});</script></body></html>"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/pw/AUTO_PHOTO") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            j.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes()).await;
                        let _ = stream.write_all(&j).await;
                    } else if target == "/B0PublicOff123/sharedstreams/webstream" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if target == "/B0MismatchTok1/sharedstreams/webstream" {
                        let body = json!({
                            "streamName": "iCloud Locale Album",
                            "photos": [{
                                "photoGuid": "ic-1",
                                "derivatives": {
                                    "1600": { "checksum": "cs-ic-1", "width": 1280, "height": 800, "fileSize": j.len() }
                                }
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if target == "/B0MismatchTok1/sharedstreams/webasseturls" {
                        let body = json!({
                            "locations": { "cvws.icloud-content.com": { "hosts": ["cvws.icloud-content.com"] } },
                            "items": { "cs-ic-1": { "url_location": "cvws.icloud-content.com", "url_path": "/pw/AUTO_PHOTO" } }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        svc.set_mock_base_url(
            "https://photos.app.goo.gl/MismatchKey123",
            format!("http://127.0.0.1:{port}"),
        );
        let (status, ok_html) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session.session_id),
            "application/x-www-form-urlencoded",
            b"kind=icloud_shared_album&label=&url_or_token=https%3A%2F%2Fphotos.app.goo.gl%2FMismatchKey123",
        )
        .await;
        assert_eq!(status, "200 OK", "mismatched dropdown must auto-override to Google Photos: {ok_html}");
        assert!(ok_html.contains("Auto Detected Google Album"));
        let albums = svc.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].kind, "google_photos_shared_album");
        assert_eq!(albums[0].label, "Auto Detected Google Album");
        assert_eq!(albums[0].cached_count, 1);

        // 5. Reverse dropdown mismatch (google_photos_shared_album + iCloud locale deep-link)
        //    verifies both iCloud 404 Public Website guidance and successful override import.
        let session2 =
            svc.start_qr_link_session(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 8080);
        svc.set_mock_base_url("B0PublicOff123", format!("http://127.0.0.1:{port}"));
        let (status, err_html) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session2.session_id),
            "application/x-www-form-urlencoded",
            b"kind=google_photos_shared_album&label=&url_or_token=https%3A%2F%2Fwww.icloud.com%2Fsharedalbum%2Fhe-il%2F%23B0PublicOff123%3Bphoto-uuid",
        )
        .await;
        assert_eq!(status, "422 Unprocessable Content");
        assert!(
            err_html.contains("No photo could be imported") && err_html.contains("Public Website"),
            "expected Public Website guidance on iCloud 404, got: {err_html}"
        );

        svc.set_mock_base_url("B0MismatchTok1", format!("http://127.0.0.1:{port}"));
        let (status, ok_ic_html) = handle_qr_link(
            &svc,
            "POST",
            &format!("s={}", session2.session_id),
            "application/x-www-form-urlencoded",
            b"kind=google_photos_shared_album&label=&url_or_token=https%3A%2F%2Fwww.icloud.com%2Fsharedalbum%2Fhe-il%2F%23B0MismatchTok1%3Bphoto-uuid",
        )
        .await;
        assert_eq!(status, "200 OK", "mismatched dropdown must auto-override to iCloud: {ok_ic_html}");
        assert!(ok_ic_html.contains("iCloud Locale Album"));

        gp_server.abort();
    }

    #[test]
    fn google_photos_html_parser_handles_short_shape_2b_arrays_without_panic() {
        let html_len1 = r#"<script>AF_initDataCallback({key: 'ds:1', data: [["https://lh3.googleusercontent.com/pw/ABC_LEN1"]]});</script>"#;
        let e1 = parse_google_photos_share_html(html_len1);
        assert_eq!(e1.len(), 1);
        assert_eq!(e1[0].base_url, "https://lh3.googleusercontent.com/pw/ABC_LEN1");
        assert_eq!(e1[0].taken_at_epoch, 0);

        let html_len2 = r#"<script>AF_initDataCallback({key: 'ds:1', data: [["https://lh3.googleusercontent.com/pw/ABC_LEN2", 1200]]});</script>"#;
        let e2 = parse_google_photos_share_html(html_len2);
        assert_eq!(e2.len(), 1);
        assert_eq!(e2[0].width, 1200);
        assert_eq!(e2[0].height, 0);
        assert_eq!(e2[0].taken_at_epoch, 0);
    }

    #[test]
    fn google_photos_html_parser_bounds_unbalanced_brackets_in_linear_time() {
        let payload = "[".repeat(512 * 1024);
        let started = std::time::Instant::now();
        let entries = parse_google_photos_share_html(&payload);
        let elapsed = started.elapsed();
        assert!(entries.is_empty());
        assert!(
            elapsed < Duration::from_millis(100),
            "unbalanced brackets took {elapsed:?}, expected < 100ms"
        );
    }

    #[test]
    fn validate_plugin_url_blocks_internal_metadata_and_env_placeholders() {
        let metadata_url = Url::parse("http://metadata.google.internal/computeMetadata/v1/").unwrap();
        assert!(validate_plugin_url(&metadata_url, true).is_err());

        let placeholder_url = Url::parse("https://photos.example.com/${SECRET}").unwrap();
        assert!(validate_plugin_url(&placeholder_url, true).is_err());

        assert!(
            HttpPluginPhotoProvider::new(
                "p1",
                "Plugin",
                "https://photos.example.com/${SECRET}",
                None,
                1,
            )
            .is_err()
        );
        assert!(
            HttpPluginPhotoProvider::new(
                "p2",
                "Plugin",
                "http://metadata.google.internal/",
                None,
                1,
            )
            .is_err()
        );
    }

    #[test]
    fn is_opaque_filename_stem_suppresses_hashes_uuids_camera_names_and_digits() {
        for opaque in [
            "",
            "   ",
            "40020262309f1ca78e6d5884dfc1fc011b8dbff740020262309f1ca78e6d5884",
            "0123456789abcdef",
            "550e8400-e29b-41d4-a716-446655440000",
            "550E8400-E29B-41D4-A716-446655440000_L0_001",
            "550e8400 e29b 41d4 a716 446655440000",
            "IMG_8668",
            "img_8668",
            "IMG 8668",
            "IMG_E8668",
            "IMG-20250615-WA0012",
            "DSC_0042",
            "DSC0042",
            "DSCF1234",
            "DSCN0099",
            "PXL_20250615_142301234",
            "PXL_20250615_142301234.MP",
            "VID_20250615_142301",
            "DCIM_0001",
            "MVIMG_20250615_142301",
            "PANO_20250615_142301",
            "20250615_142301",
            "00012345",
        ] {
            assert!(
                is_opaque_filename_stem(opaque),
                "expected opaque filename stem for {opaque:?}"
            );
        }

        for human in [
            "Alpine_Golden_Hour",
            "Sunset at Gordon Beach",
            "Tel Aviv 2026",
            "Portrait 0",
            "Beach_Sunset",
            "IMG_Sunset_In_Rome",
            "Cafe",
        ] {
            assert!(
                !is_opaque_filename_stem(human),
                "expected human-readable filename stem for {human:?}"
            );
        }
    }

    #[test]
    fn local_folder_scan_suppresses_sha256_sibling_meta_and_camera_names_but_keeps_human_captions() {
        let dir = tempfile::tempdir().unwrap();
        let jpeg = make_test_jpeg(64, 48, [120, 160, 200]);

        // 1. Companion iPhone upload: <sha256>.jpg + sibling <sha256>.jpg.json (`caption: None`, `city: "Tel Aviv"`).
        let sha_name = "40020262309f1ca78e6d5884dfc1fc011b8dbff740020262309f1ca78e6d5884.jpg";
        std::fs::write(dir.path().join(sha_name), &jpeg).unwrap();
        std::fs::write(
            dir.path().join(format!("{sha_name}.json")),
            serde_json::to_vec_pretty(&json!({
                "city": "Tel Aviv",
                "taken_at_epoch": 1731628800i64,
                "caption": null,
                "people": []
            }))
            .unwrap(),
        )
        .unwrap();

        // 2. Sibling metadata with non-hash filename still omits caption when `caption: None`
        //    (companion uploads intentionally omit caption, showing only coarse location).
        let sibling_named = "Vacation_Cover.jpg";
        std::fs::write(dir.path().join(sibling_named), &jpeg).unwrap();
        std::fs::write(
            dir.path().join(format!("{sibling_named}.json")),
            serde_json::to_vec_pretty(&json!({
                "city": "Haifa",
                "country": "Israel",
                "caption": null
            }))
            .unwrap(),
        )
        .unwrap();

        // 3. Raw camera auto-name without sibling metadata (`IMG_8668.jpg`).
        std::fs::write(dir.path().join("IMG_8668.jpg"), &jpeg).unwrap();

        // 4. Explicit human caption in sibling metadata on a SHA-256 filename IS preserved.
        let captioned_sha = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789.jpg";
        std::fs::write(dir.path().join(captioned_sha), &jpeg).unwrap();
        std::fs::write(
            dir.path().join(format!("{captioned_sha}.json")),
            serde_json::to_vec_pretty(&json!({
                "city": "Tel Aviv",
                "caption": "Sunset at Gordon Beach"
            }))
            .unwrap(),
        )
        .unwrap();

        // 5. Genuinely descriptive filename without sibling metadata stays human-readable.
        std::fs::write(dir.path().join("Alpine_Golden_Hour.jpg"), &jpeg).unwrap();

        let provider = LocalFolderPhotoProvider::new(
            "companion-iphone",
            "iPhone Photos",
            dir.path().to_path_buf(),
            10,
        );
        let manifest = provider.scan_sync().expect("scan local folder");
        let by_name = |fname: &str| {
            manifest
                .assets
                .iter()
                .find(|a| {
                    a.local_path
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        == Some(fname)
                })
                .unwrap_or_else(|| panic!("missing scanned asset {fname}"))
        };

        let sha_asset = by_name(sha_name);
        assert_eq!(sha_asset.caption, "", "SHA-256 upload must never print hash as caption");
        assert_eq!(sha_asset.location_label, "Tel Aviv");
        assert_eq!(
            format_slide_subtitle(&sha_asset.location_label, sha_asset.taken_at_epoch, "iPhone Photos"),
            "Tel Aviv · Nov 2024"
        );

        let sibling_asset = by_name(sibling_named);
        assert_eq!(
            sibling_asset.caption, "",
            "sibling .json with caption: None must never fall back to filename stem"
        );
        assert_eq!(sibling_asset.location_label, "Haifa, Israel");
        assert_eq!(
            format_slide_subtitle(&sibling_asset.location_label, 0, ""),
            "Haifa, Israel"
        );

        let img_asset = by_name("IMG_8668.jpg");
        assert_eq!(img_asset.caption, "", "IMG_8668.jpg must not leak as caption");
        assert_eq!(img_asset.location_label, "");

        let captioned_asset = by_name(captioned_sha);
        assert_eq!(captioned_asset.caption, "Sunset at Gordon Beach");
        assert_eq!(captioned_asset.location_label, "Tel Aviv");

        let descriptive_asset = by_name("Alpine_Golden_Hour.jpg");
        assert_eq!(descriptive_asset.caption, "Alpine Golden Hour");
    }

    #[tokio::test]
    async fn managed_photo_rotation_deduplicates_after_album_selection_and_survives_unlink() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig::default(),
            dir.path(),
            &dir.path().join("cache"),
            false,
        )
        .unwrap();
        let mut identities = HashMap::new();
        for (id, count, color) in [
            ("linked_peer", 337, [50, 80, 140]),
            ("companion_local", 116, [51, 79, 138]),
        ] {
            let folder = dir.path().join(id);
            std::fs::create_dir(&folder).unwrap();
            svc.ensure_companion_local_album(id, id, folder.clone())
                .unwrap();
            // The peer re-encodes the JPEG but keeps the original source filename.
            let jpeg = make_test_jpeg(12, 8, color);
            for i in 0..count {
                let name = format!("{i:064x}.jpg");
                std::fs::write(folder.join(&name), &jpeg).unwrap();
                identities.insert(local_folder_photo_guid(id, &name, jpeg.len() as u64), i);
            }
        }
        svc.set_cache_budget_bytes_override(2 * ESTIMATED_CACHED_PHOTO_BYTES);
        let albums = svc.sync_all().await.unwrap();
        assert!(albums.iter().all(|a| a.cached_count == 1));
        let status = svc.status_json(&crate::state::DeviceSettings::default());
        assert_eq!(status["photo_count"], 453);
        assert_eq!(status["scheduler_pool_count"], 337);
        let mut seen = HashSet::new();
        let mut evicted_peer = None;
        for _ in 0..337 {
            let slide = svc.next_slide(false, "classic").unwrap();
            let id = identities[&slide.primary.guid];
            assert!(seen.insert(id), "same source appeared twice in a cycle");
            if id < 116 {
                assert_eq!(slide.primary.album_id, "companion_local");
                assert!(slide.primary.asset_path.is_file());
            } else if !slide.primary.asset_path.is_file() {
                evicted_peer = Some(slide);
            }
        }
        let evicted = evicted_peer.unwrap();
        let expected = evicted.primary.guid.clone();
        let hydrated = svc.hydrate_slide(evicted, false, "classic").await.unwrap();
        assert_eq!(hydrated.primary.guid, expected);
        assert!(hydrated.primary.asset_path.is_file());
        for (album, count) in [("linked_peer", 337), ("companion_local", 116)] {
            let slide = svc
                .start(Some(album), None, false, "classic", "alternate")
                .unwrap()
                .unwrap();
            assert_eq!(slide.primary.album_id, album);
            assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), count);
        }
        svc.set_selected_albums(
            vec!["linked_peer".into(), "companion_local".into()],
            "alternate",
        )
        .unwrap();
        assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), 337);
        assert!(svc.remove_album("linked_peer").unwrap());
        assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), 116);
        let remaining = svc.next_slide(false, "classic").unwrap();
        assert_eq!(remaining.primary.album_id, "companion_local");
        assert!(remaining.primary.asset_path.is_file());
    }

    #[tokio::test]
    async fn overlapping_direct_albums_keep_both_originals_and_each_unique_photo() {
        let dir = tempdir().unwrap();
        let svc = ScreensaverService::new(
            ScreensaverConfig::default(),
            dir.path(),
            &dir.path().join("cache"),
            false,
        )
        .unwrap();
        let mut paths = Vec::new();
        for (album, unique) in [("companion_first", 1), ("companion_second", 2)] {
            let folder = dir.path().join(album);
            std::fs::create_dir(&folder).unwrap();
            for color in [0, unique] {
                let jpeg = make_test_jpeg(12, 8, [color * 80, 40, 100]);
                let path = folder.join(format!("{}.jpg", sha256_hex(&jpeg)));
                std::fs::write(&path, &jpeg).unwrap();
                paths.push((path, jpeg));
            }
            svc.ensure_companion_local_album(album, album, folder).unwrap();
        }
        svc.sync_all().await.unwrap();
        let status = svc.status_json(&crate::state::DeviceSettings::default());
        assert_eq!(status["photo_count"], 4);
        assert_eq!(status["scheduler_pool_count"], 3);
        for album in ["companion_first", "companion_second"] {
            svc.set_selected_albums(vec![album.into()], "shuffle").unwrap();
            let pb = svc.playback.lock().unwrap();
            assert_eq!(pb.scheduler.pool_len(), 2);
            assert!(pb.scheduler.pool.iter().all(|p| p.album_id == album));
        }
        for (path, original) in paths {
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn managed_photo_hides_apply_to_selection_and_cached_fallback_across_unlink() {
        let dir = tempdir().unwrap();
        let open = || {
            ScreensaverService::new(
                ScreensaverConfig::default(),
                dir.path(),
                &dir.path().join("cache"),
                false,
            )
            .unwrap()
        };
        let svc = open();
        // Start from the installed schema and exercise the real upgrade path.
        svc.db.lock().unwrap()
            .execute("ALTER TABLE hidden_guids DROP COLUMN source_sha256", [])
            .unwrap();
        drop(svc);
        let svc = open();
        let jpeg = make_test_jpeg(12, 8, [40, 72, 120]);
        let name = format!("{}.jpg", sha256_hex(&jpeg));
        for id in ["linked_peer", "companion_local", "ordinary"] {
            let folder = dir.path().join(id);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join(&name), &jpeg).unwrap();
            if id == "companion_local" {
                std::fs::write(folder.join(format!("{name}.json")), r#"{"people":["Sam"]}"#).unwrap();
            }
            svc.ensure_companion_local_album(id, id, folder).unwrap();
        }
        svc.sync_all().await.unwrap();
        assert_eq!(svc.playback.lock().unwrap().scheduler.pool_len(), 2);
        svc.db.lock().unwrap()
            .execute(
                "UPDATE photos SET asset_sha256 = NULL, cached_bytes = 0 WHERE album_id = 'companion_local'",
                [],
            )
            .unwrap();
        let peer = svc
            .start(Some("linked_peer"), None, false, "classic", "alternate")
            .unwrap()
            .unwrap()
            .primary;
        assert!(peer.asset_path.is_file());
        svc.hide_person("Sam", false, "classic", "alternate", false)
            .unwrap();
        assert!(svc.next_slide(false, "classic").is_none());
        assert!(svc.next_cached_fallback_slide(false, "classic", None).is_none());
        assert!(svc.unhide_person("Sam", "alternate", false).unwrap());

        let local = svc
            .start(Some("companion_local"), None, false, "classic", "alternate")
            .unwrap()
            .unwrap()
            .primary;
        let (hidden, next) = svc.hide_current(false, "classic", "alternate").unwrap();
        assert_eq!(hidden.as_deref(), Some(local.guid.as_str()));
        // The previous binary reads only the GUID, including after a rollback.
        let stored: String = svc.db.lock().unwrap()
            .query_row("SELECT guid FROM hidden_guids", [], |r| r.get(0)).unwrap();
        assert_eq!(stored, local.guid);
        assert!(next.is_none());
        assert_eq!(svc.hidden_count(), 1);
        svc.set_selected_albums(vec![], "alternate").unwrap();
        let ordinary = svc.next_slide(false, "classic").unwrap();
        assert_eq!(ordinary.primary.album_id, "ordinary");
        svc.set_selected_albums(vec!["linked_peer".into()], "alternate")
            .unwrap();
        assert!(svc.next_slide(false, "classic").is_none());
        assert!(svc.next_cached_fallback_slide(false, "classic", None).is_none());
        let (restored, slide) = svc
            .unhide_last_with_on_this_day(false, "classic", "alternate", false)
            .unwrap();
        assert_eq!(restored, vec![peer.guid.clone()]);
        assert_eq!(slide.unwrap().primary.guid, peer.guid);

        // Existing installations have GUID-only hides. Preserve those on unlink too.
        svc.db.lock().unwrap()
            .execute(
                "INSERT INTO hidden_guids (guid, hidden_at_epoch) VALUES (?1, ?2)",
                params![local.guid, now_epoch()],
            )
            .unwrap();
        svc.rebuild_scheduler("alternate").unwrap();
        assert!(svc.next_slide(false, "classic").is_none());
        assert!(svc.remove_album("companion_local").unwrap());
        drop(svc);

        let svc = open();
        assert_eq!(svc.hidden_count(), 1);
        assert!(svc.start(None, None, false, "classic", "alternate").unwrap().is_none());
        assert!(svc.next_cached_fallback_slide(false, "classic", None).is_none());
        let (restored, slide) = svc
            .unhide_last_with_on_this_day(false, "classic", "alternate", false)
            .unwrap();
        assert_eq!(restored, vec![peer.guid.clone()]);
        assert_eq!(slide.unwrap().primary.guid, peer.guid);
        assert_eq!(svc.hidden_count(), 0);
        let fallback = svc.next_cached_fallback_slide(false, "classic", None).unwrap();
        assert_eq!(fallback.primary.guid, peer.guid);
    }

    #[tokio::test]
    async fn companion_evicted_photos_resolve_directly_from_local_path_without_reencode() {
        let dir = tempfile::tempdir().unwrap();
        let album_dir = dir.path().join("companion-photos").join("favorites-demo");
        std::fs::create_dir_all(&album_dir).unwrap();
        let photo_path = album_dir.join("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.jpg");
        std::fs::write(&photo_path, make_test_jpeg(640, 480, [80, 120, 200])).unwrap();

        let cfg = ScreensaverConfig {
            cache_budget_mib: 1,
            sources: vec![ScreensaverSourceConfig::LocalFolder {
                id: "companion_favorites-demo".into(),
                label: "Favorites".into(),
                path: album_dir.clone(),
                enabled: true,
                priority: 10,
            }],
            ..Default::default()
        };
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let svc = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        svc.sync_all().await.unwrap();

        // Simulate 64 MiB cache eviction of the duplicate copy under `assets/`.
        for entry in std::fs::read_dir(&svc.assets_dir).unwrap().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
        assert_eq!(
            std::fs::read_dir(&svc.assets_dir).unwrap().count(),
            0,
            "assets cache must start empty after simulated eviction"
        );

        // Case A: Mid-session cache eviction (scheduler still holds stale deleted cache path) ->
        // `hydrate_slide` must fall back directly to `local_path` without re-encoding into `assets_dir`.
        let slide = svc
            .start(None, None, false, "classic", "alternate")
            .unwrap()
            .expect("evicted companion photo must still start immediately");
        assert!(
            !slide.primary.asset_path.is_file(),
            "simulated mid-session eviction leaves stale cache path absent on disk"
        );
        let hydrated = svc
            .hydrate_slide(slide, false, "classic")
            .await
            .expect("hydrate_slide succeeds directly from local_path");
        assert_eq!(hydrated.primary.asset_path, photo_path);
        assert_eq!(
            std::fs::read_dir(&svc.assets_dir).unwrap().count(),
            0,
            "direct companion read must not re-encode or duplicate into assets_dir"
        );

        // Case B: Fresh reload from SQLite after restart -> `load_rotation_candidates`
        // points directly to `local_path` before `hydrate_slide` even runs.
        drop(svc);
        let cfg_reload = ScreensaverConfig {
            cache_budget_mib: 1,
            sources: vec![ScreensaverSourceConfig::LocalFolder {
                id: "companion_favorites-demo".into(),
                label: "Favorites".into(),
                path: album_dir,
                enabled: true,
                priority: 10,
            }],
            ..Default::default()
        };
        let svc_reloaded = ScreensaverService::new(cfg_reload, &state_dir, &cache_dir, false).unwrap();
        let reloaded_slide = svc_reloaded
            .start(None, None, false, "classic", "alternate")
            .unwrap()
            .expect("reloaded companion photo starts immediately");
        assert_eq!(
            reloaded_slide.primary.asset_path, photo_path,
            "reloaded candidate must point directly to local_path when cache file is absent"
        );
    }

    #[test]
    fn rust_saliency_fallback_biases_flat_portraits_upper_third_and_tracks_offcenter_subjects() {
        // 1. Flat portrait (600x900) -> upper-third headroom default (0.5, 0.30).
        let flat_portrait = DynamicImage::ImageRgb8(RgbImage::from_pixel(600, 900, Rgb([48, 56, 70])));
        let (pf_x, pf_y) = compute_focal_saliency(&flat_portrait);
        assert!((pf_x - 0.5).abs() < 1e-4);
        assert!((pf_y - 0.30).abs() < 1e-4, "flat portrait must bias upper third (0.30), got {pf_y}");

        // 2. Flat landscape (900x600) -> gentle upper-center default (0.5, 0.38).
        let flat_land = DynamicImage::ImageRgb8(RgbImage::from_pixel(900, 600, Rgb([48, 56, 70])));
        let (lf_x, lf_y) = compute_focal_saliency(&flat_land);
        assert!((lf_x - 0.5).abs() < 1e-4);
        assert!((lf_y - 0.38).abs() < 1e-4, "flat landscape must bias upper-center (0.38), got {lf_y}");

        // 3. Off-center high-contrast warm skin/subject block near top-right (x=0.75..0.95, y=0.08..0.32).
        let mut img = RgbImage::from_pixel(640, 480, Rgb([28, 36, 48]));
        for y in 40..160 {
            for x in 480..600 {
                let stripe = if (x + y) % 8 < 4 { 235 } else { 195 };
                img.put_pixel(x, y, Rgb([stripe, 145, 110]));
            }
        }
        let (sx, sy) = compute_focal_saliency(&DynamicImage::ImageRgb8(img));
        assert!(sx > 0.72, "off-center right subject should pull focal_x > 0.72, got {sx}");
        assert!(sy < 0.32, "upper subject should pull focal_y < 0.32, got {sy}");
    }

    #[tokio::test]
    async fn vision_sidecar_focal_overrides_saliency_and_survives_companion_direct_read() {
        let dir = tempfile::tempdir().unwrap();
        let album_dir = dir.path().join("companion-photos").join("vision-family");
        std::fs::create_dir_all(&album_dir).unwrap();
        let sha_name = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210.jpg";
        let photo_path = album_dir.join(sha_name);
        // Create an image whose luminance saliency would pull toward bottom-right, while Vision
        // sidecar pins a face near top-left (0.19, 0.14).
        let mut img = RgbImage::from_pixel(600, 900, Rgb([25, 30, 40]));
        for y in 650..850 {
            for x in 400..560 {
                img.put_pixel(x, y, Rgb([240, 150, 110]));
            }
        }
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 88)
            .encode(img.as_raw(), 600, 900, ExtendedColorType::Rgb8)
            .unwrap();
        std::fs::write(&photo_path, &jpeg_bytes).unwrap();
        std::fs::write(
            album_dir.join(format!("{sha_name}.json")),
            serde_json::to_vec_pretty(&LocalPhotoMeta {
                city: Some("Haifa".into()),
                country: Some("Israel".into()),
                focal_x: Some(0.19),
                focal_y: Some(0.14),
                focal_source: Some(FOCAL_SOURCE_VISION_FACE.into()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        let cfg = ScreensaverConfig {
            cache_budget_mib: 1,
            sources: vec![ScreensaverSourceConfig::LocalFolder {
                id: "companion_vision-family".into(),
                label: "Vision Family".into(),
                path: album_dir.clone(),
                enabled: true,
                priority: 10,
            }],
            ..Default::default()
        };
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let svc = ScreensaverService::new(cfg.clone(), &state_dir, &cache_dir, false).unwrap();
        svc.sync_all().await.unwrap();

        // Status JSON reports zero-PII focal_coverage breakdown.
        let status = svc.status_json(&crate::state::DeviceSettings::default());
        assert_eq!(status["focal_coverage"]["total"], 1);
        assert_eq!(status["focal_coverage"]["vision_face"], 1);
        assert_eq!(status["focal_coverage"]["saliency"], 0);

        // Simulate cache eviction -> companion_* direct-read path must preserve Vision focal point.
        for entry in std::fs::read_dir(&svc.assets_dir).unwrap().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
        let slide = svc
            .start(None, None, false, "classic", "alternate")
            .unwrap()
            .expect("slide starts");
        let hydrated = svc
            .hydrate_slide(slide, false, "classic")
            .await
            .expect("direct-read hydrate succeeds");
        assert_eq!(hydrated.primary.asset_path, photo_path);
        assert!((hydrated.primary.focal_x - 0.19).abs() < 1e-4);
        assert!((hydrated.primary.focal_y - 0.14).abs() < 1e-4);
        assert_eq!(hydrated.primary.focal_source, FOCAL_SOURCE_VISION_FACE);

        // Fresh restart reload also preserves Vision focal point on direct-read candidate.
        drop(svc);
        let svc_reloaded = ScreensaverService::new(cfg, &state_dir, &cache_dir, false).unwrap();
        let reloaded = svc_reloaded
            .start(None, None, false, "classic", "alternate")
            .unwrap()
            .expect("reloaded slide");
        assert_eq!(reloaded.primary.asset_path, photo_path);
        assert!((reloaded.primary.focal_x - 0.19).abs() < 1e-4);
        assert!((reloaded.primary.focal_y - 0.14).abs() < 1e-4);
        assert_eq!(reloaded.primary.focal_source, FOCAL_SOURCE_VISION_FACE);
    }

    #[tokio::test]
    async fn rebuild_and_targeted_focal_update_refresh_live_current_slide_and_history_zero() {
        // Part A: PhotoScheduler::rebuild_with_options refreshes primary + secondary focal coords
        // on preserved history[0] and recomputes Ken Burns motion only when shifted by > 1e-3.
        let base_cands = vec![
            ScheduledPhotoCandidate {
                album_id: "alb-1".into(),
                album_label: "Family".into(),
                guid: "p1".into(),
                caption: String::new(),
                taken_at_epoch: 1_700_000_000,
                width: 600,
                height: 900,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: FOCAL_SOURCE_DEFAULT.into(),
                asset_path: PathBuf::from("/tmp/p1.jpg"),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            },
            ScheduledPhotoCandidate {
                album_id: "alb-1".into(),
                album_label: "Family".into(),
                guid: "p2".into(),
                caption: String::new(),
                taken_at_epoch: 1_700_000_010,
                width: 600,
                height: 900,
                focal_x: 0.5,
                focal_y: 0.5,
                focal_source: FOCAL_SOURCE_DEFAULT.into(),
                asset_path: PathBuf::from("/tmp/p2.jpg"),
                years_ago: None,
                location_label: String::new(),
                people: Vec::new(),
            },
        ];

        let mut sched = PhotoScheduler::with_seed(7);
        let hidden = HashSet::new();
        sched.rebuild_with_options(base_cands.clone(), &[], &hidden, "alternate", false, None);
        let initial = sched
            .next_presentation(false, "diptych")
            .expect("diptych presentation");
        let initial_sec = initial
            .secondary
            .as_ref()
            .expect("two portrait candidates pair into a diptych");
        let prim_guid = initial.primary.guid.clone();
        let sec_guid = initial_sec.guid.clone();
        let initial_prim_motion = initial.primary.motion.clone();
        let initial_sec_motion = initial_sec.motion.clone();
        assert_eq!(initial.primary.focal_source, FOCAL_SOURCE_DEFAULT);
        assert!((initial.primary.focal_x - 0.5).abs() < 1e-4);
        assert!((initial.primary.focal_y - 0.5).abs() < 1e-4);

        let mut updated_cands = base_cands;
        for c in &mut updated_cands {
            if c.guid == prim_guid {
                c.focal_x = 0.22;
                c.focal_y = 0.16;
                c.focal_source = FOCAL_SOURCE_VISION_FACE.into();
            } else if c.guid == sec_guid {
                c.focal_x = 0.81;
                c.focal_y = 0.24;
                c.focal_source = FOCAL_SOURCE_VISION_ATTENTION.into();
            }
        }
        sched.rebuild_with_options(updated_cands.clone(), &[], &hidden, "alternate", false, None);

        let cur = sched
            .current_presentation()
            .cloned()
            .expect("rebuild preserves current slide at history[0]");
        assert_eq!(cur.primary.guid, prim_guid);
        assert!((cur.primary.focal_x - 0.22).abs() < 1e-4);
        assert!((cur.primary.focal_y - 0.16).abs() < 1e-4);
        assert_eq!(cur.primary.focal_source, FOCAL_SOURCE_VISION_FACE);
        assert_ne!(cur.primary.motion, initial_prim_motion);

        let cur_sec = cur.secondary.as_ref().expect("secondary preserved");
        assert_eq!(cur_sec.guid, sec_guid);
        assert!((cur_sec.focal_x - 0.81).abs() < 1e-4);
        assert!((cur_sec.focal_y - 0.24).abs() < 1e-4);
        assert_eq!(cur_sec.focal_source, FOCAL_SOURCE_VISION_ATTENTION);
        assert_ne!(cur_sec.motion, initial_sec_motion);

        let prev = sched
            .prev_presentation()
            .expect("prev_presentation returns updated history[0]");
        assert!((prev.primary.focal_x - 0.22).abs() < 1e-4);
        assert!((prev.primary.focal_y - 0.16).abs() < 1e-4);
        assert_eq!(prev.primary.focal_source, FOCAL_SOURCE_VISION_FACE);
        assert!((prev.secondary.as_ref().unwrap().focal_x - 0.81).abs() < 1e-4);

        // Non-shifting rebuild (delta <= 1e-3) must preserve existing motion without churn.
        let stable_prim_motion = cur.primary.motion.clone();
        let stable_sec_motion = cur_sec.motion.clone();
        sched.rebuild_with_options(updated_cands, &[], &hidden, "alternate", false, None);
        let cur_stable = sched.current_presentation().unwrap();
        assert_eq!(cur_stable.primary.motion, stable_prim_motion);
        assert_eq!(cur_stable.secondary.as_ref().unwrap().motion, stable_sec_motion);

        // Part B: Active ScreensaverService displaying a photo at (0.5, 0.5, "default") updates
        // current_presentation() and prev_slide() / history[0] immediately without restart or
        // rescanning JPEGs on disk.
        let dir = tempfile::tempdir().unwrap();
        let album_dir = dir.path().join("companion-photos").join("live-focal");
        std::fs::create_dir_all(&album_dir).unwrap();
        let fname = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff.jpg";
        std::fs::write(album_dir.join(fname), make_test_jpeg(640, 480, [48, 56, 70])).unwrap();

        let cfg = ScreensaverConfig {
            cache_budget_mib: 1,
            sources: vec![ScreensaverSourceConfig::LocalFolder {
                id: "companion_live-focal".into(),
                label: "Live Focal".into(),
                path: album_dir.clone(),
                enabled: true,
                priority: 10,
            }],
            ..Default::default()
        };
        let svc = ScreensaverService::new(
            cfg,
            &dir.path().join("state"),
            &dir.path().join("cache"),
            false,
        )
        .unwrap();
        svc.sync_all().await.unwrap();

        // Pin initial SQLite row to exact (0.5, 0.5, "default") before starting screensaver.
        {
            let db = svc.db.lock().unwrap();
            db.execute(
                "UPDATE photos SET focal_x = 0.5, focal_y = 0.5, focal_source = 'default'
                 WHERE album_id = 'companion_live-focal'",
                [],
            )
            .unwrap();
        }
        svc.rebuild_scheduler("alternate").unwrap();

        let started = svc
            .start(None, Some("classic"), false, "classic", "alternate")
            .unwrap()
            .expect("screensaver starts");
        assert!((started.primary.focal_x - 0.5).abs() < 1e-4);
        assert!((started.primary.focal_y - 0.5).abs() < 1e-4);
        assert_eq!(started.primary.focal_source, FOCAL_SOURCE_DEFAULT);
        let live_guid = started.primary.guid.clone();
        let live_initial_motion = started.primary.motion.clone();

        // Drop an untracked JPEG into the folder to verify targeted update never rescans disk.
        std::fs::write(
            album_dir.join("untracked_disk_sentinel.jpg"),
            make_test_jpeg(320, 240, [90, 90, 90]),
        )
        .unwrap();

        let matched = svc
            .update_photo_focal_points(
                "companion_live-focal",
                &[PhotoFocalUpdate {
                    guid: live_guid.clone(),
                    focal_x: 0.24,
                    focal_y: 0.17,
                    focal_source: FOCAL_SOURCE_VISION_FACE.into(),
                }],
            )
            .unwrap();
        assert_eq!(matched, 1);

        // Immediately reflected on live current_presentation() and prev_slide() without restart.
        let cur_live = svc
            .current_presentation()
            .expect("active slide remains live");
        assert_eq!(cur_live.primary.guid, live_guid);
        assert!((cur_live.primary.focal_x - 0.24).abs() < 1e-4);
        assert!((cur_live.primary.focal_y - 0.17).abs() < 1e-4);
        assert_eq!(cur_live.primary.focal_source, FOCAL_SOURCE_VISION_FACE);
        assert_ne!(cur_live.primary.motion, live_initial_motion);

        let prev_live = svc
            .prev_slide()
            .expect("prev_slide returns updated history[0]");
        assert_eq!(prev_live.primary.guid, live_guid);
        assert!((prev_live.primary.focal_x - 0.24).abs() < 1e-4);
        assert!((prev_live.primary.focal_y - 0.17).abs() < 1e-4);
        assert_eq!(prev_live.primary.focal_source, FOCAL_SOURCE_VISION_FACE);

        let status = svc.status_json(&crate::state::DeviceSettings::default());
        assert_eq!(
            status["photo_count"], 1,
            "metadata-only focal update must not scan untracked JPEGs on disk"
        );
        assert_eq!(status["focal_coverage"]["vision_face"], 1);
        assert_eq!(status["focal_coverage"]["default"], 0);
        assert_eq!(
            status["current_slide"]["primary"]["focal_source"],
            FOCAL_SOURCE_VISION_FACE
        );

        // A subsequent scheduler rebuild preserves the updated focal coordinates from SQLite.
        svc.rebuild_scheduler("alternate").unwrap();
        let after_rebuild = svc.current_presentation().unwrap();
        assert!((after_rebuild.primary.focal_x - 0.24).abs() < 1e-4);
        assert!((after_rebuild.primary.focal_y - 0.17).abs() < 1e-4);
        assert_eq!(after_rebuild.primary.focal_source, FOCAL_SOURCE_VISION_FACE);
    }
}
