// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Declarative, abstract, pluggable music provider architecture (`ARCHITECTURE.md` / `DECISIONS.md`).
//!
//! Supports:
//! - **Spotify**: native Spotify Connect Zeroconf (`_spotify-connect._tcp`) same-Wi-Fi zero-login
//!   multi-user handoff + optional Spotify Web API OAuth 2.0 PKCE QR login (with configurable
//!   stateless `https://` bounce redirect -> local LAN callback).
//! - **YouTube Music** (alongside regular **YouTube**): native DIAL (`urn:dial-multiscreen-org:service:dial:1`,
//!   `/apps/YouTube` with `theme=m` for YouTube Music and `theme=cl` for YouTube) + Lounge `ctt`
//!   zero-login casting + RFC 8628 Google OAuth Device Flow (`google.com/device` QR + short code,
//!   explicitly excluding Calendar scopes) for multi-account voice/on-device playback.
//! - **Apple Music**: native AirPlay 2 (`_airplay._tcp` / `_raop._tcp` via `UxPlay`) zero-login
//!   iOS/macOS discovery + keyless iTunes Search API catalog lookup + optional external plugin bridge.
//! - **Open `http_plugin`**: vendor-neutral **Quack Music Plugin v1** HTTP+JSON contract for
//!   external bridges (Music Assistant, Snapcast, custom servers) with `${ENV_VAR}` bearer auth.
//!
//! Includes multi-account persistence (`music-accounts.json`, `0600`), 3-tier voice default-player
//! & account routing, and `PlaybackClock` timeline anchoring for LRCLIB synced lyrics.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;
use crate::youtube::{
    DEFAULT_GOOGLE_DEVICE_CODE_URL, DEFAULT_GOOGLE_TOKEN_URL, DEFAULT_YOUTUBE_INNERTUBE_BASE_URL,
    MAX_YOUTUBE_JSON_BYTES, is_valid_youtube_video_id, query_innertube_search, read_bounded_json,
};

pub const DEFAULT_SPOTIFY_ZEROCONF_PORT: u16 = 57621;
pub const DEFAULT_SPOTIFY_AUTH_URL: &str = "https://accounts.spotify.com/authorize";
pub const DEFAULT_SPOTIFY_API_BASE: &str = "https://api.spotify.com/v1";
pub const DEFAULT_ITUNES_SEARCH_URL: &str = "https://itunes.apple.com/search";
pub const DEFAULT_MUSIC_HTTP_TIMEOUT: Duration = Duration::from_secs(6);
pub const YOUTUBE_MUSIC_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/youtube";
pub const SPOTIFY_OAUTH_SCOPES: &str =
    "user-read-playback-state user-modify-playback-state user-read-currently-playing user-library-read";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MusicError {
    #[error("music provider not found: {0}")]
    ProviderNotFound(String),
    #[error("no music providers enabled")]
    NoProviders,
    #[error("invalid music provider configuration: {0}")]
    InvalidConfig(String),
    #[error("account not found: {0}")]
    AccountNotFound(String),
    #[error("authentication required: {0}")]
    AuthRequired(String),
    #[error("music service unavailable: {0}")]
    Unavailable(String),
    #[error("unsupported operation for {provider}: {detail}")]
    Unsupported { provider: String, detail: String },
    #[error("music backend error: {0}")]
    Backend(String),
    #[error("persistence error: {0}")]
    Storage(String),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicProviderKind {
    Spotify,
    YouTubeMusic,
    YouTube,
    #[default]
    AppleMusic,
    HttpPlugin,
}

impl MusicProviderKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spotify => "spotify",
            Self::YouTubeMusic => "youtube_music",
            Self::YouTube => "youtube",
            Self::AppleMusic => "apple_music",
            Self::HttpPlugin => "http_plugin",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Spotify => "Spotify",
            Self::YouTubeMusic => "YouTube Music",
            Self::YouTube => "YouTube",
            Self::AppleMusic => "Apple Music",
            Self::HttpPlugin => "Music Plugin",
        }
    }

    /// Match household voice/CLI aliases across EN / HE / RU.
    pub fn from_alias(raw: &str) -> Option<Self> {
        let norm = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        match norm.as_str() {
            "spotify" | "spotify connect" | "spotify_connect" | "spotify-connect" | "ספוטיפיי"
            | "спотифай" => Some(Self::Spotify),
            "youtube_music" | "youtube music" | "youtube-music" | "yt music" | "yt-music"
            | "yt_music" | "ytm" | "ytmusic" | "יוטיוב מיוזיק" | "יוטיוב מוזיקה"
            | "ютуб мьюзик" | "ютуб музыка" => Some(Self::YouTubeMusic),
            "youtube" | "yt" | "יוטיוב" | "ютуб" => Some(Self::YouTube),
            "apple_music" | "apple music" | "apple-music" | "apple" | "airplay" | "אפל מיוזיק"
            | "אפל מוזיקה" | "эппл мьюзик" | "эппл музыка" => Some(Self::AppleMusic),
            "http_plugin" | "http-plugin" | "plugin" | "music_assistant" | "music assistant"
            | "music-assistant" => Some(Self::HttpPlugin),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryMode {
    #[default]
    Native,
    AirPlay,
    Dial,
    None,
}

/// Auth configuration using environment variable names only (never raw secrets in TOML).
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MusicAuthConfig {
    /// Env var holding the OAuth client ID (e.g. `SPOTIFY_CLIENT_ID` or `YTM_OAUTH_CLIENT_ID`).
    pub client_id_env: Option<String>,
    /// Optional env var holding OAuth client secret (for Google TV/Limited Input Device Flow).
    pub client_secret_env: Option<String>,
    /// Stateless `https://` redirect bounce URL for Spotify PKCE QR onboarding
    /// (redirects top-level to `http://<lan-ip>:<port>/music/callback`).
    pub redirect_bounce_url: Option<String>,
    /// Optional override for OAuth device code endpoint (testing / custom IdP).
    pub device_code_url: Option<String>,
    /// Optional override for OAuth token endpoint (testing / custom IdP).
    pub token_url: Option<String>,
}

impl fmt::Debug for MusicAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MusicAuthConfig")
            .field("client_id_env", &self.client_id_env)
            .field(
                "has_client_secret_env",
                &self.client_secret_env.as_ref().is_some_and(|s| !s.is_empty()),
            )
            .field("has_redirect_bounce", &self.redirect_bounce_url.is_some())
            .finish()
    }
}

/// Declarative `[[quack.music.sources]]` entry.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MusicSourceConfig {
    pub id: String,
    pub kind: MusicProviderKind,
    pub name: String,
    pub enabled: bool,
    /// Lower priority wins during default selection and multi-provider search ranking.
    pub priority: u8,
    pub discovery: DiscoveryMode,
    /// LAN cast/Connect display name override (empty = satellite name).
    pub device_name: String,
    /// Static Zeroconf TCP port for Spotify Connect (`librespot --zeroconf-port`).
    pub zeroconf_port: u16,
    /// Optional `librespot` binary path override (empty = search `PATH`).
    pub librespot_bin: String,
    /// Base URL for `http_plugin` (or optional plugin delegation URL for `apple_music` / `youtube_music`).
    pub plugin_url: Option<String>,
    /// Optional YouTube Innertube base URL override (defaults to `https://www.youtube.com`).
    #[serde(default)]
    pub innertube_base_url: Option<String>,
    /// Optional Spotify Web API base URL override (defaults to `https://api.spotify.com/v1`).
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// Optional iTunes Search API URL override (defaults to `https://itunes.apple.com/search`).
    #[serde(default)]
    pub itunes_search_url: Option<String>,
    /// Env var holding optional Bearer token for `http_plugin`.
    pub bearer_env: Option<String>,
    /// OAuth configuration (env var references only).
    pub auth: MusicAuthConfig,
}

impl Default for MusicSourceConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: MusicProviderKind::AppleMusic,
            name: String::new(),
            enabled: true,
            priority: 50,
            discovery: DiscoveryMode::Native,
            device_name: String::new(),
            zeroconf_port: DEFAULT_SPOTIFY_ZEROCONF_PORT,
            librespot_bin: String::new(),
            plugin_url: None,
            innertube_base_url: None,
            api_base_url: None,
            itunes_search_url: None,
            bearer_env: None,
            auth: MusicAuthConfig::default(),
        }
    }
}

impl fmt::Debug for MusicSourceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MusicSourceConfig")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("priority", &self.priority)
            .field("discovery", &self.discovery)
            .field("has_plugin_url", &self.plugin_url.is_some())
            .field("has_innertube_base_url", &self.innertube_base_url.is_some())
            .field("has_api_base_url", &self.api_base_url.is_some())
            .field("has_itunes_search_url", &self.itunes_search_url.is_some())
            .field("has_bearer_env", &self.bearer_env.is_some())
            .field("auth", &self.auth)
            .finish()
    }
}

/// Top-level `[quack.music]` configuration.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MusicConfig {
    /// Default player ID or kind alias for unqualified voice requests (e.g. `"spotify"`).
    pub default_provider: Option<String>,
    /// Default household account name/ID for unqualified voice requests (e.g. `"household"`).
    pub default_account: Option<String>,
    /// Minutes of playback inactivity before a temporary personal account reverts to default.
    pub idle_revert_minutes: u32,
    /// Declarative list of active music providers (`[[quack.music.sources]]`).
    pub sources: Vec<MusicSourceConfig>,
    /// Enable zero-config YouTube / YouTube Music Innertube catalog search & WPE TV launch.
    /// Enabled by runtime configuration when web/viewer support is active; defaults to `false`
    /// so unconfigured test runtimes stay strictly offline.
    #[serde(default)]
    pub innertube_enabled: bool,
    /// Test/eval-only fallback to deterministic fixture tracks when no real music account or
    /// HTTP plugin backend is connected. Must remain `false` in production.
    #[serde(default)]
    pub allow_fixture_fallback: bool,
}

impl Default for MusicConfig {
    fn default() -> Self {
        Self {
            default_provider: None,
            default_account: None,
            idle_revert_minutes: 45,
            sources: Vec::new(),
            innertube_enabled: false,
            allow_fixture_fallback: false,
        }
    }
}

impl MusicConfig {
    /// Default multi-provider household set when no explicit `[[quack.music.sources]]` are listed.
    pub fn default_sources() -> Vec<MusicSourceConfig> {
        vec![
            MusicSourceConfig {
                id: "spotify".into(),
                kind: MusicProviderKind::Spotify,
                name: "Spotify".into(),
                enabled: true,
                priority: 10,
                discovery: DiscoveryMode::Native,
                zeroconf_port: DEFAULT_SPOTIFY_ZEROCONF_PORT,
                ..Default::default()
            },
            MusicSourceConfig {
                id: "youtube_music".into(),
                kind: MusicProviderKind::YouTubeMusic,
                name: "YouTube Music".into(),
                enabled: true,
                priority: 20,
                discovery: DiscoveryMode::Dial,
                ..Default::default()
            },
            MusicSourceConfig {
                id: "apple_music".into(),
                kind: MusicProviderKind::AppleMusic,
                name: "Apple Music".into(),
                enabled: true,
                priority: 30,
                discovery: DiscoveryMode::AirPlay,
                ..Default::default()
            },
            MusicSourceConfig {
                id: "youtube".into(),
                kind: MusicProviderKind::YouTube,
                name: "YouTube".into(),
                enabled: true,
                priority: 40,
                discovery: DiscoveryMode::Dial,
                ..Default::default()
            },
        ]
    }

    pub fn effective_sources(&self) -> Vec<MusicSourceConfig> {
        if self.sources.is_empty() {
            Self::default_sources()
        } else {
            self.sources.clone()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCapabilities {
    pub native_lan_discovery: bool,
    pub same_wifi_zero_login: bool,
    pub multi_account_qr: bool,
    pub catalog_search: bool,
    pub direct_playback: bool,
    pub remote_transport: bool,
    pub exact_lyrics_clock: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveryAdvertisement {
    pub protocol: String,
    pub service_type: String,
    pub port: Option<u16>,
    pub active: bool,
    pub same_wifi_hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrack {
    pub track_id: String,
    pub provider_id: String,
    pub provider_kind: MusicProviderKind,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub cover_url: Option<String>,
    pub play_uri: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MusicTransportAction {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    Seek { position_ms: u64 },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    SameWifiZeroLogin,
    DeviceCodeQr,
    PkceBounceQr,
    AirPlayDirect,
    PluginQr,
}

/// Returned when initiating frictionless QR/code account linking.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountLinkChallenge {
    pub challenge_id: String,
    pub provider_id: String,
    pub provider_kind: MusicProviderKind,
    pub auth_method: AuthMethod,
    /// URL encoded into the on-screen QR code (e.g. `verification_uri_complete` or PKCE URL).
    pub qr_url: Option<String>,
    /// Short human-readable fallback code (e.g. `ABCD-EFGH`) for `google.com/device`.
    pub user_code: Option<String>,
    pub expires_in_secs: u64,
    pub instructions: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AccountLinkPoll {
    Pending,
    Linked {
        display_name: String,
        handle: Option<String>,
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_at_epoch: Option<u64>,
    },
    Expired,
    Failed {
        reason: String,
    },
}

/// Outcome of dispatching a track to a provider.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackDispatch {
    pub started: bool,
    pub mode: String,
    pub message: String,
    pub handoff_url: Option<String>,
}

/// Stored multi-account entry (persisted in `0600` `music-accounts.json`; tokens redacted in Debug).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAccount {
    pub account_id: String,
    pub provider_id: String,
    pub provider_kind: MusicProviderKind,
    pub display_name: String,
    pub handle: Option<String>,
    pub auth_method: AuthMethod,
    pub active: bool,
    pub linked_at_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_epoch: Option<u64>,
}

impl fmt::Debug for MusicAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MusicAccount")
            .field("account_id", &self.account_id)
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("active", &self.active)
            .field("has_access_token", &self.access_token.is_some())
            .field("has_refresh_token", &self.refresh_token.is_some())
            .finish()
    }
}

/// Public, token-free projection safe for Slint UI, logs, and MCP tool responses.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAccountPublic {
    pub account_id: String,
    pub provider_id: String,
    pub provider_kind: MusicProviderKind,
    pub display_name: String,
    pub handle: Option<String>,
    pub auth_method: AuthMethod,
    pub active: bool,
    pub linked_at_epoch: u64,
}

impl From<&MusicAccount> for MusicAccountPublic {
    fn from(a: &MusicAccount) -> Self {
        Self {
            account_id: a.account_id.clone(),
            provider_id: a.provider_id.clone(),
            provider_kind: a.provider_kind,
            display_name: a.display_name.clone(),
            handle: a.handle.clone(),
            auth_method: a.auth_method,
            active: a.active,
            linked_at_epoch: a.linked_at_epoch,
        }
    }
}

/// Persistent multi-account store backed by `<state_dir>/music-accounts.json` (`0600`).
pub struct MusicAccountStore {
    path: PathBuf,
    accounts: Mutex<Vec<MusicAccount>>,
}

impl MusicAccountStore {
    pub fn open(state_dir: &Path) -> Result<Self, MusicError> {
        std::fs::create_dir_all(state_dir).map_err(|e| MusicError::Storage(e.to_string()))?;
        let path = state_dir.join("music-accounts.json");
        let accounts = if path.exists() {
            let raw =
                std::fs::read_to_string(&path).map_err(|e| MusicError::Storage(e.to_string()))?;
            serde_json::from_str::<Vec<MusicAccount>>(&raw).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Self {
            path,
            accounts: Mutex::new(accounts),
        })
    }

    pub fn list_public(&self) -> Vec<MusicAccountPublic> {
        self.accounts
            .lock()
            .unwrap()
            .iter()
            .map(MusicAccountPublic::from)
            .collect()
    }

    pub fn active_for(&self, provider_id: &str) -> Option<MusicAccount> {
        let guard = self.accounts.lock().unwrap();
        guard
            .iter()
            .find(|a| a.provider_id == provider_id && a.active)
            .or_else(|| guard.iter().find(|a| a.provider_id == provider_id))
            .cloned()
    }

    pub fn find_for(&self, provider_id: &str, query: &str) -> Option<MusicAccount> {
        let q = query.trim().to_ascii_lowercase();
        let guard = self.accounts.lock().unwrap();
        guard
            .iter()
            .find(|a| {
                a.provider_id == provider_id
                    && (a.account_id.eq_ignore_ascii_case(&q)
                        || a.display_name.to_ascii_lowercase() == q
                        || a.handle
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&q)))
            })
            .cloned()
    }

    /// Link a new account (or update an existing handle/name) and mark it active for that provider.
    pub fn upsert_and_activate(
        &self,
        mut account: MusicAccount,
    ) -> Result<MusicAccountPublic, MusicError> {
        let mut guard = self.accounts.lock().unwrap();
        for existing in guard.iter_mut() {
            if existing.provider_id == account.provider_id {
                existing.active = false;
            }
        }
        account.active = true;
        if let Some(pos) = guard.iter().position(|a| {
            a.provider_id == account.provider_id
                && (a.account_id == account.account_id
                    || (a.handle.is_some() && a.handle == account.handle))
        }) {
            guard[pos] = account.clone();
        } else {
            guard.push(account.clone());
        }
        let public = MusicAccountPublic::from(&account);
        self.persist_locked(&guard)?;
        Ok(public)
    }

    pub fn switch_active(
        &self,
        provider_id: &str,
        account_query: &str,
    ) -> Result<MusicAccountPublic, MusicError> {
        let q = account_query.trim().to_ascii_lowercase();
        let mut guard = self.accounts.lock().unwrap();
        let target_idx = guard
            .iter()
            .position(|a| {
                a.provider_id == provider_id
                    && (a.account_id.eq_ignore_ascii_case(&q)
                        || a.display_name.to_ascii_lowercase() == q
                        || a.handle
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&q)))
            })
            .ok_or_else(|| MusicError::AccountNotFound(account_query.to_string()))?;
        for a in guard.iter_mut() {
            if a.provider_id == provider_id {
                a.active = false;
            }
        }
        guard[target_idx].active = true;
        let public = MusicAccountPublic::from(&guard[target_idx]);
        self.persist_locked(&guard)?;
        Ok(public)
    }

    pub fn remove(&self, provider_id: &str, account_query: &str) -> Result<bool, MusicError> {
        let q = account_query.trim().to_ascii_lowercase();
        let mut guard = self.accounts.lock().unwrap();
        let before = guard.len();
        guard.retain(|a| {
            !(a.provider_id == provider_id
                && (a.account_id.eq_ignore_ascii_case(&q)
                    || a.display_name.to_ascii_lowercase() == q
                    || a.handle
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&q))))
        });
        let removed = guard.len() < before;
        if removed {
            if !guard
                .iter()
                .any(|a| a.provider_id == provider_id && a.active)
                && let Some(first) = guard.iter_mut().find(|a| a.provider_id == provider_id)
            {
                first.active = true;
            }
            self.persist_locked(&guard)?;
        }
        Ok(removed)
    }

    /// Auto-match an incoming Zeroconf `USER_NAME` (e.g. Spotify Connect `session_connected`).
    pub fn match_zeroconf_username(
        &self,
        provider_id: &str,
        username: &str,
    ) -> Option<MusicAccountPublic> {
        let clean = username.trim();
        if clean.is_empty() {
            return None;
        }
        self.switch_active(provider_id, clean).ok()
    }

    fn persist_locked(&self, accounts: &[MusicAccount]) -> Result<(), MusicError> {
        let payload =
            serde_json::to_string_pretty(accounts).map_err(|e| MusicError::Storage(e.to_string()))?;
        crate::backup::write_file_atomic_durable(&self.path, payload.as_bytes(), 0o600)
            .map_err(|e| MusicError::Storage(e.to_string()))
    }
}

/// Timeline sync confidence for LRCLIB synced lyrics.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClockConfidence {
    Exact,
    Estimated,
    #[default]
    Unsynced,
}

/// Pure playback timeline anchor (zero UI-thread I/O; ticks in <10 us).
#[derive(Clone, Debug)]
pub struct PlaybackClock {
    pub anchor_pos_ms: u64,
    pub anchor_mono: Instant,
    pub rate: f32,
    pub output_latency_ms: i64,
    pub confidence: ClockConfidence,
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self {
            anchor_pos_ms: 0,
            anchor_mono: Instant::now(),
            rate: 0.0,
            output_latency_ms: 0,
            confidence: ClockConfidence::Unsynced,
        }
    }
}

impl PlaybackClock {
    pub fn anchored(
        position_ms: u64,
        playing: bool,
        output_latency_ms: i64,
        confidence: ClockConfidence,
    ) -> Self {
        Self {
            anchor_pos_ms: position_ms,
            anchor_mono: Instant::now(),
            rate: if playing { 1.0 } else { 0.0 },
            output_latency_ms,
            confidence,
        }
    }

    pub fn current_pos_ms(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.anchor_mono).as_millis() as f64;
        let advanced = (elapsed * f64::from(self.rate)) as i64;
        (self.anchor_pos_ms as i64 + advanced - self.output_latency_ms).max(0) as u64
    }
}

/// Unified Now Playing projection shared by all music providers and the Mint Slint UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NowPlayingState {
    pub active_provider_id: Option<String>,
    pub provider_kind: Option<MusicProviderKind>,
    pub source_label: String,
    pub active_account_name: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub track_id: Option<String>,
    pub playing: bool,
    pub paused: bool,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub lyrics_visible: bool,
    pub clock_confidence: ClockConfidence,
}

/// Narrow, testable async provider trait.
#[async_trait]
pub trait MusicProvider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> MusicProviderKind;
    fn display_name(&self) -> &str;
    fn priority(&self) -> u8;
    fn capabilities(&self) -> MusicCapabilities;
    fn discovery_info(&self) -> DiscoveryAdvertisement;
    fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
        false
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        account: Option<&MusicAccount>,
    ) -> Result<Vec<MusicTrack>, MusicError>;

    async fn play(
        &self,
        track: &MusicTrack,
        account: Option<&MusicAccount>,
    ) -> Result<PlaybackDispatch, MusicError>;

    async fn control(
        &self,
        action: MusicTransportAction,
        account: Option<&MusicAccount>,
    ) -> Result<(), MusicError>;

    async fn start_account_link(
        &self,
        label: Option<&str>,
        lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError>;

    async fn poll_account_link(&self, challenge_id: &str) -> Result<AccountLinkPoll, MusicError>;
}

// ---------------------------------------------------------------------------
// Built-in Providers
// ---------------------------------------------------------------------------

fn build_music_http_client() -> reqwest::Client {
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .timeout(DEFAULT_MUSIC_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn normalized_http_base(override_url: Option<&str>, default_url: &str) -> String {
    override_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| default_url.to_string())
}

fn validate_http_endpoint(url: &str, label: &str) -> Result<(), MusicError> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(MusicError::InvalidConfig(format!(
            "{label} must start with http:// or https://"
        )));
    }
    Ok(())
}

fn resolve_bearer_env(bearer_env: Option<&str>) -> Option<String> {
    bearer_env
        .and_then(|env_name| std::env::var(env_name).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

async fn post_plugin_play(
    client: &reqwest::Client,
    plugin_url: &str,
    bearer_env: Option<&str>,
    provider_label: &str,
    mode: &str,
    message: String,
    track: &MusicTrack,
    account: Option<&MusicAccount>,
) -> Result<PlaybackDispatch, MusicError> {
    let base = plugin_url.trim().trim_end_matches('/');
    validate_http_endpoint(base, "music plugin_url")?;
    let mut req = client
        .post(format!("{base}/v1/music/play"))
        .json(&json!({
            "provider": provider_label,
            "track_id": track.track_id,
            "play_uri": track.play_uri,
            "uri": track.play_uri,
            "title": track.title,
            "artist": track.artist,
            "account_id": account.map(|a| &a.account_id),
        }));
    if let Some(token) = resolve_bearer_env(bearer_env) {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| MusicError::Backend(format!("plugin play: {}", e.without_url())))?;
    if !resp.status().is_success() {
        return Err(MusicError::Backend(format!(
            "plugin play HTTP {}",
            resp.status()
        )));
    }
    Ok(PlaybackDispatch {
        started: true,
        mode: mode.into(),
        message,
        handoff_url: None,
    })
}

async fn post_plugin_control(
    client: &reqwest::Client,
    plugin_url: &str,
    bearer_env: Option<&str>,
    action: MusicTransportAction,
    account: Option<&MusicAccount>,
) -> Result<(), MusicError> {
    let base = plugin_url.trim().trim_end_matches('/');
    validate_http_endpoint(base, "music plugin_url")?;
    let mut req = client
        .post(format!("{base}/v1/music/control"))
        .json(&json!({
            "action": action,
            "account_id": account.map(|a| &a.account_id),
        }));
    if let Some(token) = resolve_bearer_env(bearer_env) {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| MusicError::Backend(format!("plugin control: {}", e.without_url())))?;
    if !resp.status().is_success() {
        return Err(MusicError::Backend(format!(
            "plugin control HTTP {}",
            resp.status()
        )));
    }
    Ok(())
}

/// Spotify provider: native Spotify Connect Zeroconf (`librespot`) + optional Web API PKCE.
pub struct SpotifyProvider {
    cfg: MusicSourceConfig,
    client: reqwest::Client,
    api_base: String,
    allow_fixture_fallback: bool,
    fixture_tracks: Vec<MusicTrack>,
}

impl SpotifyProvider {
    pub fn new(cfg: MusicSourceConfig) -> Self {
        Self::with_fixture_fallback(cfg, false)
    }

    pub fn with_fixture_fallback(cfg: MusicSourceConfig, allow_fixture_fallback: bool) -> Self {
        let api_base = normalized_http_base(cfg.api_base_url.as_deref(), DEFAULT_SPOTIFY_API_BASE);
        Self::with_api_base(cfg, allow_fixture_fallback, api_base)
    }

    pub fn with_api_base(
        cfg: MusicSourceConfig,
        allow_fixture_fallback: bool,
        api_base: impl Into<String>,
    ) -> Self {
        let client = build_music_http_client();
        let api_base = normalized_http_base(Some(&api_base.into()), DEFAULT_SPOTIFY_API_BASE);
        let id = if cfg.id.is_empty() {
            "spotify".to_string()
        } else {
            cfg.id.clone()
        };
        let fixture_tracks = vec![
            MusicTrack {
                track_id: "spotify:track:qkJazz01".into(),
                provider_id: id.clone(),
                provider_kind: MusicProviderKind::Spotify,
                title: "Midnight Kitchen Jazz".into(),
                artist: "Quack Quartet".into(),
                album: Some("Late Counter Sessions".into()),
                duration_ms: Some(214_000),
                cover_url: None,
                play_uri: "spotify:track:qkJazz01".into(),
            },
            MusicTrack {
                track_id: "spotify:track:qkBohemian02".into(),
                provider_id: id,
                provider_kind: MusicProviderKind::Spotify,
                title: "Bohemian Rhapsody".into(),
                artist: "Queen".into(),
                album: Some("A Night at the Opera".into()),
                duration_ms: Some(354_000),
                cover_url: None,
                play_uri: "spotify:track:qkBohemian02".into(),
            },
        ];
        Self {
            cfg,
            client,
            api_base,
            allow_fixture_fallback,
            fixture_tracks,
        }
    }

    fn client_id(&self) -> Option<String> {
        self.cfg
            .auth
            .client_id_env
            .as_deref()
            .and_then(|env_name| std::env::var(env_name).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

#[async_trait]
impl MusicProvider for SpotifyProvider {
    fn id(&self) -> &str {
        if self.cfg.id.is_empty() {
            "spotify"
        } else {
            &self.cfg.id
        }
    }

    fn kind(&self) -> MusicProviderKind {
        MusicProviderKind::Spotify
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Spotify"
        } else {
            &self.cfg.name
        }
    }

    fn priority(&self) -> u8 {
        self.cfg.priority
    }

    fn capabilities(&self) -> MusicCapabilities {
        MusicCapabilities {
            native_lan_discovery: self.cfg.discovery != DiscoveryMode::None,
            same_wifi_zero_login: self.cfg.discovery != DiscoveryMode::None,
            multi_account_qr: true,
            catalog_search: true,
            direct_playback: true,
            remote_transport: true,
            exact_lyrics_clock: true,
        }
    }

    fn discovery_info(&self) -> DiscoveryAdvertisement {
        let name = if self.cfg.device_name.is_empty() {
            "Quack"
        } else {
            &self.cfg.device_name
        };
        DiscoveryAdvertisement {
            protocol: "Spotify Connect (Zeroconf)".into(),
            service_type: "_spotify-connect._tcp".into(),
            port: Some(self.cfg.zeroconf_port),
            active: self.cfg.enabled && self.cfg.discovery != DiscoveryMode::None,
            same_wifi_hint: format!(
                "Open Spotify on the same Wi-Fi and select '{name}' in Connect — zero login required."
            ),
        }
    }

    fn has_usable_backend(&self, account: Option<&MusicAccount>) -> bool {
        self.allow_fixture_fallback
            || account
                .and_then(|a| a.access_token.as_deref())
                .is_some_and(|t| !t.trim().is_empty())
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        account: Option<&MusicAccount>,
    ) -> Result<Vec<MusicTrack>, MusicError> {
        let limit = limit.clamp(1, 20);
        if let Some(token) = account
            .and_then(|a| a.access_token.as_deref())
            .filter(|t| !t.trim().is_empty())
        {
            validate_http_endpoint(&self.api_base, "spotify api_base_url")?;
            let url = format!("{}/search", self.api_base);
            let resp = self
                .client
                .get(&url)
                .bearer_auth(token)
                .query(&[
                    ("q", query),
                    ("type", "track"),
                    ("limit", &limit.to_string()),
                ])
                .send()
                .await
                .map_err(|e| MusicError::Backend(format!("spotify search: {}", e.without_url())))?;
            if resp.status().is_success() {
                let body = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "spotify search")
                    .await
                    .map_err(MusicError::Backend)?;
                return Ok(parse_spotify_tracks(&body, self.id(), limit));
            }
            if !self.allow_fixture_fallback {
                return Err(MusicError::Backend(format!(
                    "spotify search HTTP {}",
                    resp.status()
                )));
            }
        }
        if self.allow_fixture_fallback {
            Ok(filter_fixture_tracks(&self.fixture_tracks, query, limit))
        } else {
            Err(MusicError::AuthRequired(
                "Spotify account is not linked for voice search; cast from Spotify on the same Wi-Fi or link an account first.".into(),
            ))
        }
    }

    async fn play(
        &self,
        track: &MusicTrack,
        account: Option<&MusicAccount>,
    ) -> Result<PlaybackDispatch, MusicError> {
        if let Some(token) = account
            .and_then(|a| a.access_token.as_deref())
            .filter(|t| !t.trim().is_empty())
        {
            validate_http_endpoint(&self.api_base, "spotify api_base_url")?;
            let url = format!("{}/me/player/play", self.api_base);
            let resp = self
                .client
                .put(&url)
                .bearer_auth(token)
                .json(&json!({ "uris": [track.play_uri] }))
                .send()
                .await
                .map_err(|e| MusicError::Backend(format!("spotify play: {}", e.without_url())))?;
            if resp.status().is_success() || resp.status().as_u16() == 204 {
                return Ok(PlaybackDispatch {
                    started: true,
                    mode: "spotify_connect_api".into(),
                    message: format!("Playing {} by {} on Spotify", track.title, track.artist),
                    handoff_url: None,
                });
            }
            if !self.allow_fixture_fallback {
                return Err(MusicError::Backend(format!(
                    "spotify play HTTP {}",
                    resp.status()
                )));
            }
        }
        if !self.allow_fixture_fallback {
            return Err(MusicError::AuthRequired(
                "Spotify account is not linked for voice playback; cast from Spotify on the same Wi-Fi or link an account first.".into(),
            ));
        }
        Ok(PlaybackDispatch {
            started: true,
            mode: "spotify_connect_zeroconf".into(),
            message: format!("Queued {} by {} on Spotify", track.title, track.artist),
            handoff_url: None,
        })
    }

    async fn control(
        &self,
        action: MusicTransportAction,
        account: Option<&MusicAccount>,
    ) -> Result<(), MusicError> {
        if let Some(token) = account
            .and_then(|a| a.access_token.as_deref())
            .filter(|t| !t.trim().is_empty())
        {
            validate_http_endpoint(&self.api_base, "spotify api_base_url")?;
            let (method, url) = match action {
                MusicTransportAction::Play | MusicTransportAction::Toggle => (
                    reqwest::Method::PUT,
                    format!("{}/me/player/play", self.api_base),
                ),
                MusicTransportAction::Pause | MusicTransportAction::Stop => (
                    reqwest::Method::PUT,
                    format!("{}/me/player/pause", self.api_base),
                ),
                MusicTransportAction::Next => (
                    reqwest::Method::POST,
                    format!("{}/me/player/next", self.api_base),
                ),
                MusicTransportAction::Previous => (
                    reqwest::Method::POST,
                    format!("{}/me/player/previous", self.api_base),
                ),
                MusicTransportAction::Seek { position_ms } => (
                    reqwest::Method::PUT,
                    format!("{}/me/player/seek?position_ms={position_ms}", self.api_base),
                ),
            };
            let resp = self
                .client
                .request(method, url)
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| MusicError::Backend(format!("spotify control: {}", e.without_url())))?;
            if !resp.status().is_success() && resp.status().as_u16() != 204 {
                return Err(MusicError::Backend(format!(
                    "spotify control HTTP {}",
                    resp.status()
                )));
            }
        }
        Ok(())
    }

    async fn start_account_link(
        &self,
        _label: Option<&str>,
        lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError> {
        let challenge_id = Uuid::new_v4().to_string();
        let Some(client_id) = self.client_id() else {
            return Ok(AccountLinkChallenge {
                challenge_id,
                provider_id: self.id().into(),
                provider_kind: MusicProviderKind::Spotify,
                auth_method: AuthMethod::SameWifiZeroLogin,
                qr_url: None,
                user_code: None,
                expires_in_secs: 300,
                instructions: "Open Spotify on the same Wi-Fi and select this speaker in Connect (zero login). To enable voice catalog search, configure [quack.music] Spotify client_id_env + redirect_bounce_url.".into(),
            });
        };
        let verifier = generate_pkce_verifier();
        let challenge = pkce_s256_challenge(&verifier);
        let redirect_uri = self
            .cfg
            .auth
            .redirect_bounce_url
            .as_deref()
            .or(lan_callback_url)
            .unwrap_or("http://127.0.0.1:8766/music/callback");
        let state = match lan_callback_url {
            Some(lan) if self.cfg.auth.redirect_bounce_url.is_some() => {
                format!("{challenge_id}|{lan}")
            }
            _ => challenge_id.clone(),
        };
        let qr_url = build_spotify_pkce_url(&client_id, redirect_uri, &challenge, &state);
        Ok(AccountLinkChallenge {
            challenge_id,
            provider_id: self.id().into(),
            provider_kind: MusicProviderKind::Spotify,
            auth_method: AuthMethod::PkceBounceQr,
            qr_url: Some(qr_url),
            user_code: None,
            expires_in_secs: 600,
            instructions: "Scan the QR code with your phone to link your Spotify Premium account."
                .into(),
        })
    }

    async fn poll_account_link(&self, _challenge_id: &str) -> Result<AccountLinkPoll, MusicError> {
        Ok(AccountLinkPoll::Pending)
    }
}

/// YouTube Music & regular YouTube provider: native DIAL (`theme=m` / `theme=cl`), zero-config
/// Innertube catalog search + WPE YouTube TV launch, and RFC 8628 Device Flow QR.
pub struct YouTubeMusicProvider {
    cfg: MusicSourceConfig,
    client: reqwest::Client,
    innertube_base_url: String,
    innertube_enabled: bool,
    allow_fixture_fallback: bool,
    fixture_tracks: Vec<MusicTrack>,
}

impl YouTubeMusicProvider {
    pub fn new(cfg: MusicSourceConfig) -> Self {
        Self::with_options(cfg, false, false)
    }

    pub fn with_fixture_fallback(cfg: MusicSourceConfig, allow_fixture_fallback: bool) -> Self {
        Self::with_options(cfg, allow_fixture_fallback, false)
    }

    pub fn with_options(
        cfg: MusicSourceConfig,
        allow_fixture_fallback: bool,
        innertube_enabled: bool,
    ) -> Self {
        let client = build_music_http_client();
        let has_explicit_innertube = cfg
            .innertube_base_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let innertube_base_url = normalized_http_base(
            cfg.innertube_base_url.as_deref(),
            DEFAULT_YOUTUBE_INNERTUBE_BASE_URL,
        );
        let kind = if cfg.kind == MusicProviderKind::YouTube {
            MusicProviderKind::YouTube
        } else {
            MusicProviderKind::YouTubeMusic
        };
        let id = if cfg.id.is_empty() {
            kind.as_str().to_string()
        } else {
            cfg.id.clone()
        };
        let fixture_tracks = vec![
            MusicTrack {
                track_id: "dQw4w9WgXcQ".into(),
                provider_id: id.clone(),
                provider_kind: kind,
                title: "Cozy Kitchen Jazz & Rain".into(),
                artist: "Quack Lounge".into(),
                album: Some("Countertop Chill".into()),
                duration_ms: Some(240_000),
                cover_url: Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into()),
                play_uri: if kind == MusicProviderKind::YouTubeMusic {
                    "https://music.youtube.com/watch?v=dQw4w9WgXcQ".into()
                } else {
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()
                },
            },
            MusicTrack {
                track_id: "qkChillBeats01".into(),
                provider_id: id,
                provider_kind: kind,
                title: "Warm Acoustic Chill Beats".into(),
                artist: "Evening Studio".into(),
                album: Some("Focus Flow".into()),
                duration_ms: Some(195_000),
                cover_url: Some("https://i.ytimg.com/vi/qkChillBeats01/hqdefault.jpg".into()),
                play_uri: if kind == MusicProviderKind::YouTubeMusic {
                    "https://music.youtube.com/watch?v=qkChillBeats01".into()
                } else {
                    "https://www.youtube.com/watch?v=qkChillBeats01".into()
                },
            },
        ];
        Self {
            cfg,
            client,
            innertube_base_url,
            innertube_enabled: innertube_enabled || has_explicit_innertube,
            allow_fixture_fallback,
            fixture_tracks,
        }
    }

    pub fn with_innertube_base_url(
        mut cfg: MusicSourceConfig,
        innertube_base_url: impl Into<String>,
        allow_fixture_fallback: bool,
    ) -> Self {
        cfg.innertube_base_url = Some(innertube_base_url.into());
        Self::with_options(cfg, allow_fixture_fallback, true)
    }

    fn client_id(&self) -> Option<String> {
        self.cfg
            .auth
            .client_id_env
            .as_deref()
            .and_then(|e| std::env::var(e).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

#[async_trait]
impl MusicProvider for YouTubeMusicProvider {
    fn id(&self) -> &str {
        if self.cfg.id.is_empty() {
            self.kind().as_str()
        } else {
            &self.cfg.id
        }
    }

    fn kind(&self) -> MusicProviderKind {
        if self.cfg.kind == MusicProviderKind::YouTube {
            MusicProviderKind::YouTube
        } else {
            MusicProviderKind::YouTubeMusic
        }
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            self.kind().display_name()
        } else {
            &self.cfg.name
        }
    }

    fn priority(&self) -> u8 {
        self.cfg.priority
    }

    fn capabilities(&self) -> MusicCapabilities {
        MusicCapabilities {
            native_lan_discovery: self.cfg.discovery != DiscoveryMode::None,
            same_wifi_zero_login: self.cfg.discovery != DiscoveryMode::None,
            multi_account_qr: true,
            catalog_search: true,
            direct_playback: true,
            remote_transport: true,
            exact_lyrics_clock: true,
        }
    }

    fn discovery_info(&self) -> DiscoveryAdvertisement {
        let theme = if self.kind() == MusicProviderKind::YouTubeMusic {
            "theme=m"
        } else {
            "theme=cl"
        };
        DiscoveryAdvertisement {
            protocol: format!("DIAL + YouTube Lounge ({theme})"),
            service_type: "urn:dial-multiscreen-org:service:dial:1".into(),
            port: Some(8008),
            active: self.cfg.enabled && self.cfg.discovery != DiscoveryMode::None,
            same_wifi_hint: format!(
                "Open {} on the same Wi-Fi and tap the Cast icon — private playlists transfer automatically via Lounge.",
                self.display_name()
            ),
        }
    }

    fn has_usable_backend(&self, account: Option<&MusicAccount>) -> bool {
        self.cfg.enabled
            && (self.innertube_enabled
                || self
                    .cfg
                    .innertube_base_url
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty())
                || self
                    .cfg
                    .plugin_url
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty())
                || self.allow_fixture_fallback
                || account
                    .and_then(|a| a.access_token.as_deref())
                    .is_some_and(|t| !t.trim().is_empty()))
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        account: Option<&MusicAccount>,
    ) -> Result<Vec<MusicTrack>, MusicError> {
        if !self.has_usable_backend(account) {
            return Err(MusicError::Unavailable(
                "No music service is connected on this device".into(),
            ));
        }
        let limit = limit.clamp(1, 20);
        let explicit_innertube = self
            .cfg
            .innertube_base_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        if self.allow_fixture_fallback && !self.innertube_enabled && !explicit_innertube {
            return Ok(filter_fixture_tracks(&self.fixture_tracks, query, limit));
        }
        validate_http_endpoint(&self.innertube_base_url, "youtube innertube_base_url")?;
        let videos = query_innertube_search(&self.client, &self.innertube_base_url, query, limit)
            .await
            .map_err(MusicError::Backend)?;
        let kind = self.kind();
        let provider_id = self.id().to_string();
        Ok(videos
            .into_iter()
            .map(|v| {
                let play_uri = if kind == MusicProviderKind::YouTubeMusic {
                    format!("https://music.youtube.com/watch?v={}", v.video_id)
                } else {
                    format!("https://www.youtube.com/watch?v={}", v.video_id)
                };
                MusicTrack {
                    track_id: v.video_id,
                    provider_id: provider_id.clone(),
                    provider_kind: kind,
                    title: v.title,
                    artist: v.channel,
                    album: None,
                    duration_ms: (v.duration_secs > 0)
                        .then(|| v.duration_secs.saturating_mul(1000)),
                    cover_url: Some(v.thumb_url),
                    play_uri,
                }
            })
            .collect())
    }

    async fn play(
        &self,
        track: &MusicTrack,
        account: Option<&MusicAccount>,
    ) -> Result<PlaybackDispatch, MusicError> {
        if !self.has_usable_backend(account) {
            return Err(MusicError::Unavailable(
                "No music service is connected on this device".into(),
            ));
        }
        if let Some(plugin_url) = self
            .cfg
            .plugin_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return post_plugin_play(
                &self.client,
                plugin_url,
                self.cfg.bearer_env.as_deref(),
                self.kind().as_str(),
                "youtube_music_plugin",
                format!("Playing {} on {}", track.title, self.display_name()),
                track,
                account,
            )
            .await;
        }
        let vid = track.track_id.trim();
        if !self.allow_fixture_fallback && !is_valid_youtube_video_id(vid) {
            return Err(MusicError::Backend(format!(
                "invalid YouTube video_id '{vid}'"
            )));
        }
        Ok(PlaybackDispatch {
            started: true,
            mode: "youtube_wpe".into(),
            message: format!("Playing {} on {}", track.title, self.display_name()),
            handoff_url: Some(format!("https://www.youtube.com/tv?v={vid}")),
        })
    }

    async fn control(
        &self,
        action: MusicTransportAction,
        account: Option<&MusicAccount>,
    ) -> Result<(), MusicError> {
        if let Some(plugin_url) = self
            .cfg
            .plugin_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return post_plugin_control(
                &self.client,
                plugin_url,
                self.cfg.bearer_env.as_deref(),
                action,
                account,
            )
            .await;
        }
        Ok(())
    }

    async fn start_account_link(
        &self,
        _label: Option<&str>,
        _lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError> {
        let challenge_id = Uuid::new_v4().to_string();
        let Some(client_id) = self.client_id() else {
            return Ok(AccountLinkChallenge {
                challenge_id,
                provider_id: self.id().into(),
                provider_kind: self.kind(),
                auth_method: AuthMethod::SameWifiZeroLogin,
                qr_url: None,
                user_code: None,
                expires_in_secs: 300,
                instructions: format!(
                    "Tap Cast in the {} app on the same Wi-Fi for instant zero-login casting, or configure client_id_env (Google TV/Limited Input OAuth) for QR multi-account login.",
                    self.display_name()
                ),
            });
        };
        // RFC 8628 Device Authorization Grant (explicitly omits Google Calendar scopes).
        let endpoint = self
            .cfg
            .auth
            .device_code_url
            .as_deref()
            .unwrap_or(DEFAULT_GOOGLE_DEVICE_CODE_URL);
        let form_body = encode_form_pairs(&[
            ("client_id", client_id.as_str()),
            ("scope", YOUTUBE_MUSIC_OAUTH_SCOPE),
        ]);
        let resp = self
            .client
            .post(endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(|e| MusicError::Backend(format!("google device code: {e}")))?;
        if !resp.status().is_success() {
            return Err(MusicError::Backend(format!(
                "google device code HTTP {}",
                resp.status()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MusicError::Backend(format!("google device code json: {e}")))?;
        let user_code = body
            .get("user_code")
            .and_then(Value::as_str)
            .map(String::from);
        let verification_url = body
            .get("verification_url_complete")
            .or_else(|| body.get("verification_uri_complete"))
            .or_else(|| body.get("verification_url"))
            .or_else(|| body.get("verification_uri"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| "https://www.google.com/device".into());
        let device_code = body
            .get("device_code")
            .and_then(Value::as_str)
            .unwrap_or(&challenge_id)
            .to_string();
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(1800);
        Ok(AccountLinkChallenge {
            challenge_id: device_code,
            provider_id: self.id().into(),
            provider_kind: self.kind(),
            auth_method: AuthMethod::DeviceCodeQr,
            qr_url: Some(verification_url),
            user_code: user_code.clone(),
            expires_in_secs: expires_in,
            instructions: format!(
                "Scan the QR code (or visit google.com/device) and confirm code {}.",
                user_code.as_deref().unwrap_or("shown on screen")
            ),
        })
    }

    async fn poll_account_link(&self, challenge_id: &str) -> Result<AccountLinkPoll, MusicError> {
        let Some(client_id) = self.client_id() else {
            return Ok(AccountLinkPoll::Pending);
        };
        let endpoint = self
            .cfg
            .auth
            .token_url
            .as_deref()
            .unwrap_or(DEFAULT_GOOGLE_TOKEN_URL);
        let mut form = vec![
            ("client_id", client_id),
            ("device_code", challenge_id.to_string()),
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code".to_string(),
            ),
        ];
        if let Some(secret) = self
            .cfg
            .auth
            .client_secret_env
            .as_deref()
            .and_then(|e| std::env::var(e).ok())
            .filter(|v| !v.trim().is_empty())
        {
            form.push(("client_secret", secret));
        }
        let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let form_body = encode_form_pairs(&pairs);
        let resp = self
            .client
            .post(endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(|e| MusicError::Backend(format!("google device poll: {e}")))?;
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MusicError::Backend(format!("google device poll json: {e}")))?;
        if let Some(access) = body.get("access_token").and_then(Value::as_str) {
            let refresh = body
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(String::from);
            let expires_in = body
                .get("expires_in")
                .and_then(Value::as_u64)
                .unwrap_or(3600);
            return Ok(AccountLinkPoll::Linked {
                display_name: "YouTube Account".into(),
                handle: None,
                access_token: Some(access.to_string()),
                refresh_token: refresh,
                expires_at_epoch: Some(now_epoch().saturating_add(expires_in)),
            });
        }
        match body.get("error").and_then(Value::as_str) {
            Some("authorization_pending") | Some("slow_down") => Ok(AccountLinkPoll::Pending),
            Some("expired_token") => Ok(AccountLinkPoll::Expired),
            Some(err) => Ok(AccountLinkPoll::Failed {
                reason: err.to_string(),
            }),
            None => Ok(AccountLinkPoll::Pending),
        }
    }
}

/// Apple Music provider: native AirPlay 2 (`UxPlay`) discovery + keyless iTunes Search API
/// + optional off-device plugin bridge (e.g. Music Assistant) for autonomous voice playback.
pub struct AppleMusicProvider {
    cfg: MusicSourceConfig,
    client: reqwest::Client,
    itunes_url: String,
    allow_fixture_fallback: bool,
    fixture_tracks: Vec<MusicTrack>,
}

impl AppleMusicProvider {
    pub fn new(cfg: MusicSourceConfig) -> Self {
        Self::with_fixture_fallback(cfg, false)
    }

    pub fn with_fixture_fallback(cfg: MusicSourceConfig, allow_fixture_fallback: bool) -> Self {
        let itunes_url =
            normalized_http_base(cfg.itunes_search_url.as_deref(), DEFAULT_ITUNES_SEARCH_URL);
        Self::with_itunes_url(cfg, allow_fixture_fallback, itunes_url)
    }

    pub fn with_itunes_url(
        cfg: MusicSourceConfig,
        allow_fixture_fallback: bool,
        itunes_url: impl Into<String>,
    ) -> Self {
        let client = build_music_http_client();
        let itunes_url = normalized_http_base(Some(&itunes_url.into()), DEFAULT_ITUNES_SEARCH_URL);
        let id = if cfg.id.is_empty() {
            "apple_music".to_string()
        } else {
            cfg.id.clone()
        };
        let fixture_tracks = vec![MusicTrack {
            track_id: "itunes:1440857781".into(),
            provider_id: id,
            provider_kind: MusicProviderKind::AppleMusic,
            title: "Get Lucky".into(),
            artist: "Daft Punk".into(),
            album: Some("Random Access Memories".into()),
            duration_ms: Some(369_000),
            cover_url: None,
            play_uri: "https://music.apple.com/us/album/get-lucky/617154241?i=617154366".into(),
        }];
        Self {
            cfg,
            client,
            itunes_url,
            allow_fixture_fallback,
            fixture_tracks,
        }
    }
}

#[async_trait]
impl MusicProvider for AppleMusicProvider {
    fn id(&self) -> &str {
        if self.cfg.id.is_empty() {
            "apple_music"
        } else {
            &self.cfg.id
        }
    }

    fn kind(&self) -> MusicProviderKind {
        MusicProviderKind::AppleMusic
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Apple Music"
        } else {
            &self.cfg.name
        }
    }

    fn priority(&self) -> u8 {
        self.cfg.priority
    }

    fn capabilities(&self) -> MusicCapabilities {
        MusicCapabilities {
            native_lan_discovery: self.cfg.discovery != DiscoveryMode::None,
            same_wifi_zero_login: true,
            multi_account_qr: self.cfg.plugin_url.is_some(),
            catalog_search: true,
            direct_playback: self.cfg.plugin_url.is_some(),
            remote_transport: true,
            exact_lyrics_clock: true,
        }
    }

    fn discovery_info(&self) -> DiscoveryAdvertisement {
        let name = if self.cfg.device_name.is_empty() {
            "Quack"
        } else {
            &self.cfg.device_name
        };
        DiscoveryAdvertisement {
            protocol: "AirPlay 2 (UxPlay / DACP)".into(),
            service_type: "_airplay._tcp".into(),
            port: Some(7000),
            active: self.cfg.enabled && self.cfg.discovery != DiscoveryMode::None,
            same_wifi_hint: format!(
                "Open Apple Music on iPhone/iPad/Mac on the same Wi-Fi and tap AirPlay → '{name}' for lossless ALAC + synced lyrics (zero login)."
            ),
        }
    }

    fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
        self.cfg.enabled
            && (self.allow_fixture_fallback
                || self
                    .cfg
                    .plugin_url
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty()))
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        _account: Option<&MusicAccount>,
    ) -> Result<Vec<MusicTrack>, MusicError> {
        let has_plugin = self
            .cfg
            .plugin_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let has_custom_itunes = self.itunes_url != DEFAULT_ITUNES_SEARCH_URL
            || self
                .cfg
                .itunes_search_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty());
        if !self.allow_fixture_fallback && !has_plugin && !has_custom_itunes {
            return Err(MusicError::Unavailable(
                "Apple Music works via AirPlay from your iPhone, iPad, or Mac on the same Wi-Fi, or attach a music plugin for autonomous voice playback.".into(),
            ));
        }
        let limit = limit.clamp(1, 20);
        if self.allow_fixture_fallback && !has_plugin && !has_custom_itunes {
            return Ok(filter_fixture_tracks(&self.fixture_tracks, query, limit));
        }
        validate_http_endpoint(&self.itunes_url, "apple_music itunes_search_url")?;
        if let Ok(resp) = self
            .client
            .get(&self.itunes_url)
            .query(&[
                ("media", "music"),
                ("entity", "song"),
                ("term", query),
                ("limit", &limit.to_string()),
            ])
            .send()
            .await
            && resp.status().is_success()
            && let Ok(body) = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "itunes search").await
        {
            let tracks = parse_itunes_tracks(&body, self.id(), limit);
            if !tracks.is_empty() {
                return Ok(tracks);
            }
        }
        if self.allow_fixture_fallback && !has_custom_itunes {
            Ok(filter_fixture_tracks(&self.fixture_tracks, query, limit))
        } else {
            Err(MusicError::Unavailable(
                "Apple Music search returned no results".into(),
            ))
        }
    }

    async fn play(
        &self,
        track: &MusicTrack,
        _account: Option<&MusicAccount>,
    ) -> Result<PlaybackDispatch, MusicError> {
        if let Some(plugin_url) = self
            .cfg
            .plugin_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return post_plugin_play(
                &self.client,
                plugin_url,
                self.cfg.bearer_env.as_deref(),
                "apple_music",
                "apple_music_plugin",
                format!("Playing {} by {} on Apple Music", track.title, track.artist),
                track,
                None,
            )
            .await;
        }
        Ok(PlaybackDispatch {
            started: false,
            mode: "airplay_handoff".into(),
            message: format!(
                "Ready for AirPlay from Apple Music: {} by {} (or attach a Music Assistant plugin for autonomous playback).",
                track.title, track.artist
            ),
            handoff_url: Some(track.play_uri.clone()),
        })
    }

    async fn control(
        &self,
        action: MusicTransportAction,
        account: Option<&MusicAccount>,
    ) -> Result<(), MusicError> {
        if let Some(plugin_url) = self
            .cfg
            .plugin_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return post_plugin_control(
                &self.client,
                plugin_url,
                self.cfg.bearer_env.as_deref(),
                action,
                account,
            )
            .await;
        }
        // Live DACP control is executed by the home-companion AirPlay bridge.
        Ok(())
    }

    async fn start_account_link(
        &self,
        _label: Option<&str>,
        _lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError> {
        Ok(AccountLinkChallenge {
            challenge_id: Uuid::new_v4().to_string(),
            provider_id: self.id().into(),
            provider_kind: MusicProviderKind::AppleMusic,
            auth_method: AuthMethod::AirPlayDirect,
            qr_url: None,
            user_code: None,
            expires_in_secs: 300,
            instructions: "Apple Music works on the same Wi-Fi via AirPlay with zero login — tap AirPlay inside Apple Music on any iPhone, iPad, or Mac.".into(),
        })
    }

    async fn poll_account_link(&self, _challenge_id: &str) -> Result<AccountLinkPoll, MusicError> {
        Ok(AccountLinkPoll::Pending)
    }
}

/// Open **Quack Music Plugin v1** HTTP+JSON adapter (e.g. Music Assistant, Snapcast, custom servers).
pub struct HttpPluginMusicProvider {
    cfg: MusicSourceConfig,
    base_url: String,
    client: reqwest::Client,
}

impl HttpPluginMusicProvider {
    pub fn new(cfg: MusicSourceConfig) -> Result<Self, MusicError> {
        let base_url = cfg
            .plugin_url
            .as_deref()
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .ok_or_else(|| {
                MusicError::InvalidConfig(format!(
                    "http_plugin '{}' requires http:// or https:// plugin_url",
                    cfg.id
                ))
            })?
            .trim_end_matches('/')
            .to_string();
        let client = build_music_http_client();
        Ok(Self {
            cfg,
            base_url,
            client,
        })
    }

    fn bearer(&self) -> Option<String> {
        resolve_bearer_env(self.cfg.bearer_env.as_deref())
    }
}

#[async_trait]
impl MusicProvider for HttpPluginMusicProvider {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn kind(&self) -> MusicProviderKind {
        MusicProviderKind::HttpPlugin
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            &self.cfg.id
        } else {
            &self.cfg.name
        }
    }

    fn priority(&self) -> u8 {
        self.cfg.priority
    }

    fn capabilities(&self) -> MusicCapabilities {
        MusicCapabilities {
            native_lan_discovery: false,
            same_wifi_zero_login: false,
            multi_account_qr: true,
            catalog_search: true,
            direct_playback: true,
            remote_transport: true,
            exact_lyrics_clock: true,
        }
    }

    fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
        true
    }

    fn discovery_info(&self) -> DiscoveryAdvertisement {
        DiscoveryAdvertisement {
            protocol: "Quack Music Plugin v1 (HTTP/JSON)".into(),
            service_type: "http_plugin".into(),
            port: None,
            active: self.cfg.enabled,
            same_wifi_hint: format!("Connected to external music plugin '{}'.", self.display_name()),
        }
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        account: Option<&MusicAccount>,
    ) -> Result<Vec<MusicTrack>, MusicError> {
        let mut req = self
            .client
            .get(format!("{}/v1/music/search", self.base_url))
            .query(&[("q", query), ("limit", &limit.clamp(1, 20).to_string())]);
        if let Some(a) = account {
            req = req.header("X-Quack-Account", &a.account_id);
        }
        if let Some(token) = self.bearer() {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| MusicError::Backend(format!("plugin search: {e}")))?;
        if !resp.status().is_success() {
            return Err(MusicError::Backend(format!(
                "plugin search HTTP {}",
                resp.status()
            )));
        }
        let body = read_bounded_json(resp, MAX_YOUTUBE_JSON_BYTES, "plugin search")
            .await
            .map_err(MusicError::Backend)?;
        let items = body
            .get("tracks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for item in items.into_iter().take(limit.clamp(1, 20)) {
            let Some(track_id) = item.get("track_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(title) = item.get("title").and_then(Value::as_str) else {
                continue;
            };
            out.push(MusicTrack {
                track_id: track_id.to_string(),
                provider_id: self.id().to_string(),
                provider_kind: MusicProviderKind::HttpPlugin,
                title: sanitize_text(title, 160),
                artist: sanitize_text(
                    item.get("artist").and_then(Value::as_str).unwrap_or(""),
                    120,
                ),
                album: item
                    .get("album")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s, 120)),
                duration_ms: item.get("duration_ms").and_then(Value::as_u64),
                cover_url: item
                    .get("cover_url")
                    .and_then(Value::as_str)
                    .map(String::from),
                play_uri: item
                    .get("play_uri")
                    .and_then(Value::as_str)
                    .unwrap_or(track_id)
                    .to_string(),
            });
        }
        Ok(out)
    }

    async fn play(
        &self,
        track: &MusicTrack,
        account: Option<&MusicAccount>,
    ) -> Result<PlaybackDispatch, MusicError> {
        post_plugin_play(
            &self.client,
            &self.base_url,
            self.cfg.bearer_env.as_deref(),
            "http_plugin",
            "http_plugin",
            format!("Playing {} via {}", track.title, self.display_name()),
            track,
            account,
        )
        .await
    }

    async fn control(
        &self,
        action: MusicTransportAction,
        account: Option<&MusicAccount>,
    ) -> Result<(), MusicError> {
        post_plugin_control(
            &self.client,
            &self.base_url,
            self.cfg.bearer_env.as_deref(),
            action,
            account,
        )
        .await
    }

    async fn start_account_link(
        &self,
        label: Option<&str>,
        lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError> {
        let mut req = self
            .client
            .post(format!("{}/v1/music/auth/start", self.base_url))
            .json(&json!({
                "label": label,
                "callback_url": lan_callback_url,
            }));
        if let Some(token) = self.bearer() {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| MusicError::Backend(format!("plugin auth start: {e}")))?;
        if !resp.status().is_success() {
            return Err(MusicError::Backend(format!(
                "plugin auth start HTTP {}",
                resp.status()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MusicError::Backend(format!("plugin auth start json: {e}")))?;
        Ok(AccountLinkChallenge {
            challenge_id: body
                .get("challenge_id")
                .and_then(Value::as_str)
                .unwrap_or("plugin")
                .to_string(),
            provider_id: self.id().to_string(),
            provider_kind: MusicProviderKind::HttpPlugin,
            auth_method: AuthMethod::PluginQr,
            qr_url: body.get("qr_url").and_then(Value::as_str).map(String::from),
            user_code: body
                .get("user_code")
                .and_then(Value::as_str)
                .map(String::from),
            expires_in_secs: body
                .get("expires_in_secs")
                .and_then(Value::as_u64)
                .unwrap_or(600),
            instructions: body
                .get("instructions")
                .and_then(Value::as_str)
                .unwrap_or("Scan the QR code to link your music account.")
                .to_string(),
        })
    }

    async fn poll_account_link(&self, challenge_id: &str) -> Result<AccountLinkPoll, MusicError> {
        let mut req = self.client.get(format!(
            "{}/v1/music/auth/poll/{}",
            self.base_url, challenge_id
        ));
        if let Some(token) = self.bearer() {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| MusicError::Backend(format!("plugin auth poll: {e}")))?;
        if !resp.status().is_success() {
            return Err(MusicError::Backend(format!(
                "plugin auth poll HTTP {}",
                resp.status()
            )));
        }
        resp.json::<AccountLinkPoll>()
            .await
            .map_err(|e| MusicError::Backend(format!("plugin auth poll json: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Multi-Source Aggregator & 3-Tier Default Voice Routing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct ProviderSummary {
    pub id: String,
    pub kind: MusicProviderKind,
    pub name: String,
    pub priority: u8,
    pub is_default: bool,
    pub capabilities: MusicCapabilities,
    pub discovery: DiscoveryAdvertisement,
    pub accounts: Vec<MusicAccountPublic>,
}

/// Live external receiver snapshot (e.g. AirPlay 2) reported to `MusicService` without
/// clobbering any background Spotify/plugin state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalPlaybackSummary {
    pub provider_id: String,
    pub provider_kind: MusicProviderKind,
    pub source_label: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub playing: bool,
    pub paused: bool,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
}

/// Unified multi-provider music service shared by voice, touch, CLI, MCP, and LAN receivers.
pub struct MusicService {
    providers: Vec<Arc<dyn MusicProvider>>,
    accounts: Arc<MusicAccountStore>,
    default_provider: Mutex<Option<String>>,
    default_account: Mutex<Option<String>>,
    now_playing: Mutex<NowPlayingState>,
    external_session: Mutex<Option<ExternalPlaybackSummary>>,
    pending_external_controls: Mutex<Vec<MusicTransportAction>>,
    pending_lyrics_open: Mutex<Option<bool>>,
    clock: Mutex<PlaybackClock>,
    active_challenge: Mutex<Option<AccountLinkChallenge>>,
    state_revision: AtomicU64,
}

impl MusicService {
    pub fn from_config(config: &MusicConfig, state_dir: &Path) -> Result<Self, MusicError> {
        let accounts = Arc::new(MusicAccountStore::open(state_dir)?);
        let mut providers: Vec<Arc<dyn MusicProvider>> = Vec::new();
        for src in config.effective_sources() {
            if !src.enabled {
                continue;
            }
            let provider: Arc<dyn MusicProvider> = match src.kind {
                MusicProviderKind::Spotify => {
                    Arc::new(SpotifyProvider::with_fixture_fallback(src, config.allow_fixture_fallback))
                }
                MusicProviderKind::YouTubeMusic | MusicProviderKind::YouTube => Arc::new(
                    YouTubeMusicProvider::with_options(
                        src,
                        config.allow_fixture_fallback,
                        config.innertube_enabled,
                    ),
                ),
                MusicProviderKind::AppleMusic => Arc::new(
                    AppleMusicProvider::with_fixture_fallback(src, config.allow_fixture_fallback),
                ),
                MusicProviderKind::HttpPlugin => Arc::new(HttpPluginMusicProvider::new(src)?),
            };
            providers.push(provider);
        }
        providers.sort_by_key(|p| p.priority());
        Ok(Self {
            providers,
            accounts,
            default_provider: Mutex::new(config.default_provider.clone()),
            default_account: Mutex::new(config.default_account.clone()),
            now_playing: Mutex::new(NowPlayingState::default()),
            external_session: Mutex::new(None),
            pending_external_controls: Mutex::new(Vec::new()),
            pending_lyrics_open: Mutex::new(None),
            clock: Mutex::new(PlaybackClock::default()),
            active_challenge: Mutex::new(None),
            state_revision: AtomicU64::new(0),
        })
    }

    pub fn with_providers(
        providers: Vec<Arc<dyn MusicProvider>>,
        accounts: Arc<MusicAccountStore>,
        default_provider: Option<String>,
        default_account: Option<String>,
    ) -> Self {
        let mut sorted = providers;
        sorted.sort_by_key(|p| p.priority());
        Self {
            providers: sorted,
            accounts,
            default_provider: Mutex::new(default_provider),
            default_account: Mutex::new(default_account),
            now_playing: Mutex::new(NowPlayingState::default()),
            external_session: Mutex::new(None),
            pending_external_controls: Mutex::new(Vec::new()),
            pending_lyrics_open: Mutex::new(None),
            clock: Mutex::new(PlaybackClock::default()),
            active_challenge: Mutex::new(None),
            state_revision: AtomicU64::new(0),
        }
    }

    pub fn accounts(&self) -> &Arc<MusicAccountStore> {
        &self.accounts
    }

    pub fn state_revision(&self) -> u64 {
        self.state_revision.load(Ordering::Acquire)
    }

    pub fn set_external_session(&self, session: Option<ExternalPlaybackSummary>) {
        *self.external_session.lock().unwrap() = session;
        self.state_revision.fetch_add(1, Ordering::AcqRel);
    }

    pub fn take_pending_external_controls(&self) -> Vec<MusicTransportAction> {
        std::mem::take(&mut *self.pending_external_controls.lock().unwrap())
    }

    pub fn take_pending_lyrics_open(&self) -> Option<bool> {
        self.pending_lyrics_open.lock().unwrap().take()
    }

    pub fn has_catalog_provider(&self) -> bool {
        self.providers.iter().any(|p| {
            let account = self.accounts.active_for(p.id());
            p.has_usable_backend(account.as_ref())
        })
    }

    /// True ONLY when at least one enabled provider has a real usable voice backend
    /// (`allow_fixture_fallback`, configured `HttpPlugin` / Apple plugin bridge, a linked
    /// account with an active credential, or an active receiver playback session).
    pub fn is_voice_configured(&self) -> bool {
        {
            let np = self.now_playing.lock().unwrap();
            if np.playing || np.paused {
                return true;
            }
        }
        if self.external_session.lock().unwrap().is_some() {
            return true;
        }
        self.has_catalog_provider()
    }

    pub fn default_provider_id(&self) -> Option<String> {
        let explicit = self.default_provider.lock().unwrap().clone();
        if let Some(ref raw) = explicit
            && let Ok(p) = self.find_provider(raw)
        {
            return Some(p.id().to_string());
        }
        self.providers.first().map(|p| p.id().to_string())
    }

    pub fn default_account_name(&self) -> Option<String> {
        self.default_account.lock().unwrap().clone()
    }

    pub fn set_default_provider(&self, provider_ref: &str) -> Result<String, MusicError> {
        let p = self.find_provider(provider_ref)?;
        let id = p.id().to_string();
        *self.default_provider.lock().unwrap() = Some(id.clone());
        Ok(id)
    }

    pub fn set_default_account(&self, account_name: Option<String>) {
        *self.default_account.lock().unwrap() = account_name
            .map(|s| sanitize_text(&s, 80))
            .filter(|s| !s.is_empty());
    }

    pub fn list_providers(&self) -> Vec<ProviderSummary> {
        let default_id = self.default_provider_id();
        let all_accounts = self.accounts.list_public();
        self.providers
            .iter()
            .map(|p| ProviderSummary {
                id: p.id().to_string(),
                kind: p.kind(),
                name: p.display_name().to_string(),
                priority: p.priority(),
                is_default: default_id.as_deref() == Some(p.id()),
                capabilities: p.capabilities(),
                discovery: p.discovery_info(),
                accounts: all_accounts
                    .iter()
                    .filter(|a| a.provider_id == p.id())
                    .cloned()
                    .collect(),
            })
            .collect()
    }

    pub fn find_provider(&self, raw: &str) -> Result<Arc<dyn MusicProvider>, MusicError> {
        let q = raw.trim().to_ascii_lowercase();
        if let Some(p) = self
            .providers
            .iter()
            .find(|p| p.id().eq_ignore_ascii_case(&q) || p.display_name().eq_ignore_ascii_case(&q))
        {
            return Ok(Arc::clone(p));
        }
        if let Some(kind) = MusicProviderKind::from_alias(&q)
            && let Some(p) = self.providers.iter().find(|p| p.kind() == kind)
        {
            return Ok(Arc::clone(p));
        }
        Err(MusicError::ProviderNotFound(raw.to_string()))
    }

    /// 3-tier voice routing:
    /// 1. Explicit provider + explicit account
    /// 2. Explicit provider + active/default/sole linked account
    /// 3. Unqualified -> default_provider (or highest priority) + active/default account
    pub fn resolve_target(
        &self,
        explicit_provider: Option<&str>,
        explicit_account: Option<&str>,
    ) -> Result<(Arc<dyn MusicProvider>, Option<MusicAccount>), MusicError> {
        let provider = match explicit_provider.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => self.find_provider(p)?,
            None => {
                let explicit_default = self.default_provider.lock().unwrap().clone();
                if let Some(ref raw) = explicit_default {
                    self.find_provider(raw)?
                } else if let Some(usable) = self.providers.iter().find(|p| {
                    let acc = self.accounts.active_for(p.id());
                    p.has_usable_backend(acc.as_ref())
                }) {
                    Arc::clone(usable)
                } else {
                    let default_id = self
                        .default_provider_id()
                        .ok_or(MusicError::NoProviders)?;
                    self.find_provider(&default_id)?
                }
            }
        };
        let account = if let Some(acc_q) = explicit_account.map(str::trim).filter(|s| !s.is_empty())
        {
            self.accounts
                .find_for(provider.id(), acc_q)
                .or_else(|| self.accounts.active_for(provider.id()))
        } else if let Some(def_acc) = self.default_account_name() {
            self.accounts
                .find_for(provider.id(), &def_acc)
                .or_else(|| self.accounts.active_for(provider.id()))
        } else {
            self.accounts.active_for(provider.id())
        };
        Ok((provider, account))
    }

    /// Search one provider (if specified) or aggregate across all enabled providers with failure isolation.
    pub async fn search(
        &self,
        query: &str,
        provider_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MusicTrack>, MusicError> {
        let limit = limit.clamp(1, 20);
        if let Some(pref) = provider_filter.map(str::trim).filter(|s| !s.is_empty()) {
            let (provider, account) = self.resolve_target(Some(pref), None)?;
            return provider.search(query, limit, account.as_ref()).await;
        }
        let mut combined = Vec::new();
        let mut seen = BTreeMap::<String, ()>::new();
        let mut last_err: Option<MusicError> = None;
        for p in &self.providers {
            let account = self.accounts.active_for(p.id());
            // Isolated failure domain: one offline provider never blocks the rest.
            match p.search(query, limit, account.as_ref()).await {
                Ok(tracks) => {
                    for t in tracks {
                        let key = format!(
                            "{}::{}",
                            t.title.to_ascii_lowercase(),
                            t.artist.to_ascii_lowercase()
                        );
                        if seen.insert(key, ()).is_none() {
                            combined.push(t);
                            if combined.len() >= limit {
                                return Ok(combined);
                            }
                        }
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if combined.is_empty()
            && let Some(err) = last_err
        {
            return Err(err);
        }
        Ok(combined)
    }

    /// Play a query or explicit track on the resolved provider + account.
    pub async fn play(
        &self,
        query: &str,
        explicit_provider: Option<&str>,
        explicit_account: Option<&str>,
    ) -> Result<(MusicTrack, PlaybackDispatch, NowPlayingState), MusicError> {
        self.play_with_history(query, explicit_provider, explicit_account, None)
            .await
    }

    /// Discovery uses room history in newest-first order. Explicit playback keeps provider ranking.
    pub(crate) async fn play_with_history(
        &self,
        query: &str,
        explicit_provider: Option<&str>,
        explicit_account: Option<&str>,
        recent: Option<&[String]>,
    ) -> Result<(MusicTrack, PlaybackDispatch, NowPlayingState), MusicError> {
        let (provider, account) = self.resolve_target(explicit_provider, explicit_account)?;
        let query = if recent.is_some() && query.trim().is_empty() {
            "popular music"
        } else {
            query
        };
        let mut tracks = provider
            .search(query, 5, account.as_ref())
            .await?
            .into_iter();
        let track = match recent {
            None => tracks.next(),
            Some(recent) => tracks
                .enumerate()
                .max_by_key(|(index, track)| {
                    let key = format!("{} {}", track.title, track.artist)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase();
                    let age = recent.iter().position(|previous| previous == &key);
                    (age.unwrap_or(usize::MAX), std::cmp::Reverse(*index))
                })
                .map(|(_, track)| track),
        }
        .ok_or_else(|| {
            MusicError::Backend(format!(
                "no results for '{query}' on {}",
                provider.display_name()
            ))
        })?;
        let dispatch = provider.play(&track, account.as_ref()).await?;
        let np = {
            let mut state = self.now_playing.lock().unwrap();
            if dispatch.started {
                state.active_provider_id = Some(provider.id().to_string());
                state.provider_kind = Some(provider.kind());
                state.source_label = provider.display_name().to_string();
                state.active_account_name = account.as_ref().map(|a| a.display_name.clone());
                state.title = track.title.clone();
                state.artist = track.artist.clone();
                state.album = track.album.clone();
                state.cover_url = track.cover_url.clone();
                state.track_id = Some(track.track_id.clone());
                state.playing = true;
                state.paused = false;
                state.position_ms = 0;
                state.duration_ms = track.duration_ms;
                state.clock_confidence = if provider.capabilities().exact_lyrics_clock {
                    ClockConfidence::Exact
                } else {
                    ClockConfidence::Estimated
                };
                *self.clock.lock().unwrap() =
                    PlaybackClock::anchored(0, true, 100, state.clock_confidence);
                self.state_revision.fetch_add(1, Ordering::AcqRel);
                state.clone()
            } else {
                NowPlayingState {
                    active_provider_id: Some(provider.id().to_string()),
                    provider_kind: Some(provider.kind()),
                    source_label: provider.display_name().to_string(),
                    active_account_name: account.as_ref().map(|a| a.display_name.clone()),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone(),
                    cover_url: track.cover_url.clone(),
                    track_id: Some(track.track_id.clone()),
                    playing: false,
                    paused: false,
                    position_ms: 0,
                    duration_ms: track.duration_ms,
                    lyrics_visible: state.lyrics_visible,
                    clock_confidence: ClockConfidence::Unsynced,
                }
            }
        };
        Ok((track, dispatch, np))
    }

    pub async fn control(
        &self,
        action: MusicTransportAction,
        explicit_provider: Option<&str>,
    ) -> Result<NowPlayingState, MusicError> {
        let local_active = {
            let state = self.now_playing.lock().unwrap();
            state.playing || state.paused
        };
        if !local_active {
            let mut ext_guard = self.external_session.lock().unwrap();
            if let Some(ext) = ext_guard.as_mut() {
                let matches_explicit = explicit_provider
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|p| {
                        p.eq_ignore_ascii_case(&ext.provider_id)
                            || MusicProviderKind::from_alias(p) == Some(ext.provider_kind)
                    });
                if matches_explicit {
                    self.pending_external_controls.lock().unwrap().push(action);
                    match action {
                        MusicTransportAction::Play => {
                            ext.playing = true;
                            ext.paused = false;
                        }
                        MusicTransportAction::Pause => {
                            ext.playing = false;
                            ext.paused = true;
                        }
                        MusicTransportAction::Toggle => {
                            ext.playing = !ext.playing;
                            ext.paused = !ext.playing;
                        }
                        MusicTransportAction::Stop => {
                            let lyrics_visible = self.now_playing.lock().unwrap().lyrics_visible;
                            *ext_guard = None;
                            let mut idle = NowPlayingState::default();
                            idle.lyrics_visible = lyrics_visible;
                            return Ok(idle);
                        }
                        MusicTransportAction::Seek { position_ms } => {
                            ext.position_ms = position_ms;
                        }
                        MusicTransportAction::Next | MusicTransportAction::Previous => {
                            ext.position_ms = 0;
                        }
                    }
                    let lyrics_visible = self.now_playing.lock().unwrap().lyrics_visible;
                    return Ok(external_summary_to_state(ext, lyrics_visible));
                }
            }
        }

        let active_id = explicit_provider
            .map(String::from)
            .or_else(|| self.now_playing.lock().unwrap().active_provider_id.clone());
        if !local_active && explicit_provider.is_none() {
            if action == MusicTransportAction::Stop {
                return Ok(self.now_playing());
            }
            return Err(MusicError::Unavailable(
                "No active music playback to control".into(),
            ));
        }
        if let Some(ref pid) = active_id
            && let Ok(provider) = self.find_provider(pid)
        {
            let account = self.accounts.active_for(provider.id());
            let _ = provider.control(action, account.as_ref()).await;
        }
        let mut state = self.now_playing.lock().unwrap();
        self.apply_transport(&mut state, action);
        self.state_revision.fetch_add(1, Ordering::AcqRel);
        Ok(state.clone())
    }

    /// Control the matching Quack plugin session using its configured endpoint.
    /// A native Spotify Connect sender has no local command API. Spotify's Web API
    /// can target a different active device on the account.
    pub async fn control_now_playing(
        &self,
        expected_provider: &str,
        action: MusicTransportAction,
    ) -> Result<(), MusicError> {
        let state_before = self.now_playing.lock().unwrap().clone();
        if state_before.provider_kind != Some(MusicProviderKind::HttpPlugin)
            || state_before.active_provider_id.as_deref() != Some(expected_provider)
            || !(state_before.playing || state_before.paused)
        {
            return Ok(());
        }
        let provider = self.find_provider(expected_provider)?;
        let account = self.accounts.active_for(provider.id());
        let action = match action {
            MusicTransportAction::Toggle if state_before.playing => MusicTransportAction::Pause,
            MusicTransportAction::Toggle => MusicTransportAction::Play,
            action => action,
        };
        provider.control(action, account.as_ref()).await?;
        let mut state = self.now_playing.lock().unwrap();
        if *state == state_before {
            self.apply_transport(&mut state, action);
            self.state_revision.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn apply_transport(&self, state: &mut NowPlayingState, action: MusicTransportAction) {
        let mut clock = self.clock.lock().unwrap();
        let now = Instant::now();
        match action {
            MusicTransportAction::Play => {
                state.playing = true;
                state.paused = false;
                *clock = PlaybackClock::anchored(
                    state.position_ms,
                    true,
                    clock.output_latency_ms,
                    clock.confidence,
                );
            }
            MusicTransportAction::Pause => {
                state.position_ms = clock.current_pos_ms(now);
                state.playing = false;
                state.paused = true;
                *clock = PlaybackClock::anchored(
                    state.position_ms,
                    false,
                    clock.output_latency_ms,
                    clock.confidence,
                );
            }
            MusicTransportAction::Toggle => {
                if state.playing {
                    state.position_ms = clock.current_pos_ms(now);
                    state.playing = false;
                    state.paused = true;
                } else {
                    state.playing = true;
                    state.paused = false;
                }
                *clock = PlaybackClock::anchored(
                    state.position_ms,
                    state.playing,
                    clock.output_latency_ms,
                    clock.confidence,
                );
            }
            MusicTransportAction::Stop => {
                state.playing = false;
                state.paused = false;
                state.position_ms = 0;
                *clock = PlaybackClock::default();
            }
            MusicTransportAction::Seek { position_ms } => {
                state.position_ms = position_ms;
                *clock = PlaybackClock::anchored(
                    position_ms,
                    state.playing,
                    clock.output_latency_ms,
                    clock.confidence,
                );
            }
            MusicTransportAction::Next | MusicTransportAction::Previous => {
                state.position_ms = 0;
                *clock = PlaybackClock::anchored(
                    0,
                    state.playing,
                    clock.output_latency_ms,
                    clock.confidence,
                );
            }
        }
    }

    pub fn stop_local(&self) -> bool {
        self.stop_local_for(None)
    }

    pub fn stop_receiver(&self, provider: &str) -> bool {
        self.stop_local_for(Some(provider))
    }

    fn stop_local_for(&self, provider: Option<&str>) -> bool {
        let mut was_external = false;
        if provider.is_none()
            && self.external_session.lock().unwrap().take().is_some()
        {
            self.pending_external_controls
                .lock()
                .unwrap()
                .push(MusicTransportAction::Stop);
            was_external = true;
        }
        let mut state = self.now_playing.lock().unwrap();
        if provider.is_some() && state.active_provider_id.as_deref() != provider {
            return was_external;
        }
        let was_playing = state.playing || state.paused;
        state.playing = false;
        state.paused = false;
        state.position_ms = 0;
        *self.clock.lock().unwrap() = PlaybackClock::default();
        if was_playing || was_external {
            self.state_revision.fetch_add(1, Ordering::AcqRel);
        }
        was_playing || was_external
    }

    pub fn set_lyrics_visible(&self, visible: bool) -> NowPlayingState {
        let mut state = self.now_playing.lock().unwrap();
        state.lyrics_visible = visible;
        *self.pending_lyrics_open.lock().unwrap() = Some(visible);
        self.state_revision.fetch_add(1, Ordering::AcqRel);
        let mut snap = state.clone();
        drop(state);
        if !(snap.playing || snap.paused)
            && let Some(ext) = self.external_session.lock().unwrap().as_ref()
        {
            snap = external_summary_to_state(ext, visible);
        }
        snap
    }

    pub fn toggle_lyrics(&self) -> NowPlayingState {
        let mut state = self.now_playing.lock().unwrap();
        state.lyrics_visible = !state.lyrics_visible;
        let visible = state.lyrics_visible;
        *self.pending_lyrics_open.lock().unwrap() = Some(visible);
        self.state_revision.fetch_add(1, Ordering::AcqRel);
        let mut snap = state.clone();
        drop(state);
        if !(snap.playing || snap.paused)
            && let Some(ext) = self.external_session.lock().unwrap().as_ref()
        {
            snap = external_summary_to_state(ext, visible);
        }
        snap
    }

    pub fn now_playing(&self) -> NowPlayingState {
        let state = self.now_playing.lock().unwrap();
        if state.playing || state.paused {
            let mut snapshot = state.clone();
            if snapshot.playing {
                snapshot.position_ms = self.clock.lock().unwrap().current_pos_ms(Instant::now());
            }
            return snapshot;
        }
        let lyrics_visible = state.lyrics_visible;
        drop(state);
        if let Some(ext) = self.external_session.lock().unwrap().as_ref() {
            return external_summary_to_state(ext, lyrics_visible);
        }
        NowPlayingState {
            lyrics_visible,
            ..NowPlayingState::default()
        }
    }

    /// Ingest live track and timeline updates from a music receiver.
    pub fn ingest_receiver_state(
        &self,
        provider_id: &str,
        kind: MusicProviderKind,
        source_label: &str,
        title: &str,
        artist: &str,
        album: Option<String>,
        cover_url: Option<String>,
        playing: bool,
        position_ms: u64,
        duration_ms: Option<u64>,
        output_latency_ms: i64,
        confidence: ClockConfidence,
        zeroconf_username: Option<&str>,
    ) {
        let matched_account = zeroconf_username
            .and_then(|u| self.accounts.match_zeroconf_username(provider_id, u))
            .map(|a| a.display_name)
            .or_else(|| zeroconf_username.map(String::from));
        let mut state = self.now_playing.lock().unwrap();
        let owner_changed = state.active_provider_id.as_deref() != Some(provider_id);
        if owner_changed || matched_account.is_some() {
            state.active_account_name = matched_account;
        }
        if owner_changed || state.title != title || state.artist != artist {
            state.track_id = None;
        }
        state.active_provider_id = Some(provider_id.to_string());
        state.provider_kind = Some(kind);
        state.source_label = source_label.to_string();
        state.title = sanitize_text(title, 160);
        state.artist = sanitize_text(artist, 120);
        state.album = album.map(|s| sanitize_text(&s, 120));
        state.cover_url = cover_url;
        state.playing = playing;
        state.paused = !playing && !title.is_empty();
        state.position_ms = position_ms;
        state.duration_ms = duration_ms;
        state.clock_confidence = confidence;
        *self.clock.lock().unwrap() =
            PlaybackClock::anchored(position_ms, playing, output_latency_ms, confidence);
        self.state_revision.fetch_add(1, Ordering::AcqRel);
    }

    pub async fn start_account_link(
        &self,
        provider_ref: &str,
        label: Option<&str>,
        lan_callback_url: Option<&str>,
    ) -> Result<AccountLinkChallenge, MusicError> {
        let provider = self.find_provider(provider_ref)?;
        let challenge = provider.start_account_link(label, lan_callback_url).await?;
        *self.active_challenge.lock().unwrap() = Some(challenge.clone());
        Ok(challenge)
    }

    pub fn active_challenge(&self) -> Option<AccountLinkChallenge> {
        self.active_challenge.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn external_summary_to_state(
    ext: &ExternalPlaybackSummary,
    lyrics_visible: bool,
) -> NowPlayingState {
    NowPlayingState {
        active_provider_id: Some(ext.provider_id.clone()),
        provider_kind: Some(ext.provider_kind),
        source_label: ext.source_label.clone(),
        active_account_name: None,
        title: ext.title.clone(),
        artist: ext.artist.clone(),
        album: ext.album.clone(),
        cover_url: None,
        track_id: None,
        playing: ext.playing,
        paused: ext.paused,
        position_ms: ext.position_ms,
        duration_ms: ext.duration_ms,
        lyrics_visible,
        clock_confidence: if ext.duration_ms.is_some() {
            ClockConfidence::Exact
        } else {
            ClockConfidence::Unsynced
        },
    }
}

fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("https://localhost/").expect("valid base url");
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in pairs {
            qp.append_pair(k, v);
        }
    }
    url.query().unwrap_or_default().to_string()
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn filter_fixture_tracks(tracks: &[MusicTrack], query: &str, limit: usize) -> Vec<MusicTrack> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return tracks.iter().take(limit).cloned().collect();
    }
    let tokens: Vec<&str> = q.split_whitespace().collect();
    let mut matched: Vec<MusicTrack> = tracks
        .iter()
        .filter(|t| {
            let hay = format!(
                "{} {} {}",
                t.title.to_ascii_lowercase(),
                t.artist.to_ascii_lowercase(),
                t.album.as_deref().unwrap_or("").to_ascii_lowercase()
            );
            tokens.iter().any(|tok| hay.contains(tok))
        })
        .cloned()
        .collect();
    if matched.is_empty() {
        matched = tracks.iter().take(limit).cloned().collect();
    } else {
        matched.truncate(limit);
    }
    matched
}

pub fn generate_pkce_verifier() -> String {
    let mut raw = Vec::with_capacity(32);
    raw.extend_from_slice(Uuid::new_v4().as_bytes());
    raw.extend_from_slice(Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

const MAX_COVER_ART_BYTES: usize = 2 << 20;

/// Fetch remote album cover bytes for Now Playing UI (bounded 4 s timeout, 2 MiB max).
/// Returns `None` silently when offline, invalid, or oversized so UI never surfaces errors.
pub async fn fetch_cover_art_bytes(url: &str) -> Option<Vec<u8>> {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    ensure_rustls_crypto_provider();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .user_agent("ProjectQuack/0.3 (Music cover)")
        .build()
        .ok()?;
    let mut resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_COVER_ART_BYTES) {
        return None;
    }
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if out.len().saturating_add(chunk.len()) > MAX_COVER_ART_BYTES {
            return None;
        }
        out.extend_from_slice(&chunk);
    }
    (!out.is_empty()).then_some(out)
}

pub fn build_spotify_pkce_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> String {
    let mut url = reqwest::Url::parse(DEFAULT_SPOTIFY_AUTH_URL).expect("valid spotify auth url");
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", code_challenge)
        .append_pair("state", state)
        .append_pair("scope", SPOTIFY_OAUTH_SCOPES);
    url.to_string()
}

pub fn parse_spotify_tracks(body: &Value, provider_id: &str, limit: usize) -> Vec<MusicTrack> {
    let Some(items) = body
        .get("tracks")
        .and_then(|t| t.get("items"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            let title = item.get("name").and_then(Value::as_str)?;
            let artist = item
                .get("artists")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let album = item
                .get("album")
                .and_then(|a| a.get("name"))
                .and_then(Value::as_str)
                .map(String::from);
            let cover_url = item
                .get("album")
                .and_then(|a| a.get("images"))
                .and_then(Value::as_array)
                .and_then(|imgs| imgs.first())
                .and_then(|img| img.get("url"))
                .and_then(Value::as_str)
                .map(String::from);
            let uri = item
                .get("uri")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("spotify:track:{id}"));
            Some(MusicTrack {
                track_id: id.to_string(),
                provider_id: provider_id.to_string(),
                provider_kind: MusicProviderKind::Spotify,
                title: sanitize_text(title, 160),
                artist: sanitize_text(&artist, 120),
                album: album.map(|s| sanitize_text(&s, 120)),
                duration_ms: item.get("duration_ms").and_then(Value::as_u64),
                cover_url,
                play_uri: uri,
            })
        })
        .take(limit)
        .collect()
}

pub fn parse_itunes_tracks(body: &Value, provider_id: &str, limit: usize) -> Vec<MusicTrack> {
    let Some(items) = body.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("trackId").and_then(Value::as_u64)?;
            let title = item.get("trackName").and_then(Value::as_str)?;
            let artist = item.get("artistName").and_then(Value::as_str).unwrap_or("");
            let album = item
                .get("collectionName")
                .and_then(Value::as_str)
                .map(|s| sanitize_text(s, 120));
            let cover_url = item
                .get("artworkUrl100")
                .and_then(Value::as_str)
                .map(|u| u.replace("100x100bb", "600x600bb"));
            let play_uri = item
                .get("trackViewUrl")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("music://music.apple.com/song/{id}"));
            Some(MusicTrack {
                track_id: format!("itunes:{id}"),
                provider_id: provider_id.to_string(),
                provider_kind: MusicProviderKind::AppleMusic,
                title: sanitize_text(title, 160),
                artist: sanitize_text(artist, 120),
                album,
                duration_ms: item.get("trackTimeMillis").and_then(Value::as_u64),
                cover_url,
                play_uri,
            })
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn provider_alias_matches_en_he_ru() {
        assert_eq!(
            MusicProviderKind::from_alias("Spotify"),
            Some(MusicProviderKind::Spotify)
        );
        assert_eq!(
            MusicProviderKind::from_alias("ספוטיפיי"),
            Some(MusicProviderKind::Spotify)
        );
        assert_eq!(
            MusicProviderKind::from_alias("YouTube Music"),
            Some(MusicProviderKind::YouTubeMusic)
        );
        assert_eq!(
            MusicProviderKind::from_alias("ytm"),
            Some(MusicProviderKind::YouTubeMusic)
        );
        assert_eq!(
            MusicProviderKind::from_alias("יוטיוב מיוזיק"),
            Some(MusicProviderKind::YouTubeMusic)
        );
        assert_eq!(
            MusicProviderKind::from_alias("Apple Music"),
            Some(MusicProviderKind::AppleMusic)
        );
        assert_eq!(
            MusicProviderKind::from_alias("эппл мьюзик"),
            Some(MusicProviderKind::AppleMusic)
        );
        assert_eq!(
            MusicProviderKind::from_alias("YouTube"),
            Some(MusicProviderKind::YouTube)
        );
    }

    #[test]
    fn account_store_persists_switches_redacts_and_matches_zeroconf() {
        let dir = tempfile::tempdir().unwrap();
        let store = MusicAccountStore::open(dir.path()).unwrap();
        let a1 = MusicAccount {
            account_id: "acc-1".into(),
            provider_id: "spotify".into(),
            provider_kind: MusicProviderKind::Spotify,
            display_name: "Alice".into(),
            handle: Some("alice_sp".into()),
            auth_method: AuthMethod::PkceBounceQr,
            active: false,
            linked_at_epoch: 1_700_000_000,
            access_token: Some("secret-access-token".into()),
            refresh_token: Some("secret-refresh-token".into()),
            expires_at_epoch: None,
        };
        let a2 = MusicAccount {
            account_id: "acc-2".into(),
            provider_id: "spotify".into(),
            provider_kind: MusicProviderKind::Spotify,
            display_name: "Bob".into(),
            handle: Some("bob_sp".into()),
            auth_method: AuthMethod::PkceBounceQr,
            active: false,
            linked_at_epoch: 1_700_000_001,
            access_token: Some("bob-secret".into()),
            refresh_token: None,
            expires_at_epoch: None,
        };
        // Debug formatting must never leak tokens.
        let dbg = format!("{a1:?}");
        assert!(!dbg.contains("secret-access-token"));
        assert!(!dbg.contains("secret-refresh-token"));

        store.upsert_and_activate(a1).unwrap();
        store.upsert_and_activate(a2).unwrap();
        assert_eq!(store.active_for("spotify").unwrap().display_name, "Bob");

        // Zeroconf USER_NAME auto-matches Alice.
        let matched = store.match_zeroconf_username("spotify", "alice_sp").unwrap();
        assert_eq!(matched.display_name, "Alice");
        assert_eq!(store.active_for("spotify").unwrap().display_name, "Alice");

        // Reload from disk preserves active selection.
        let reloaded = MusicAccountStore::open(dir.path()).unwrap();
        assert_eq!(
            reloaded.active_for("spotify").unwrap().display_name,
            "Alice"
        );
        assert!(reloaded.remove("spotify", "Alice").unwrap());
        assert_eq!(reloaded.active_for("spotify").unwrap().display_name, "Bob");
    }

    #[tokio::test]
    async fn three_tier_default_player_and_lyrics_routing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig {
            default_provider: Some("youtube_music".into()),
            default_account: Some("Household".into()),
            allow_fixture_fallback: true,
            ..Default::default()
        };
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();

        // Tier 3: unqualified -> resolves to default_provider (youtube_music).
        let (track, _disp, np) = svc.play("chill beats", None, None).await.unwrap();
        assert_eq!(track.provider_kind, MusicProviderKind::YouTubeMusic);
        assert_eq!(np.source_label, "YouTube Music");
        assert!(np.playing);

        // Tier 2: explicit provider override -> Spotify.
        let (track_sp, _disp_sp, np_sp) = svc
            .play("bohemian rhapsody", Some("spotify"), None)
            .await
            .unwrap();
        assert_eq!(track_sp.provider_kind, MusicProviderKind::Spotify);
        assert_eq!(np_sp.source_label, "Spotify");

        // Lyrics toggle ("show lyrics").
        let np_lyrics = svc.set_lyrics_visible(true);
        assert!(np_lyrics.lyrics_visible);
        assert!(svc.now_playing().lyrics_visible);

        // Change default provider dynamically.
        assert_eq!(svc.set_default_provider("Spotify").unwrap(), "spotify");
        let (p, _) = svc.resolve_target(None, None).unwrap();
        assert_eq!(p.kind(), MusicProviderKind::Spotify);
    }

    #[test]
    fn playback_clock_advances_and_compensates_latency() {
        let base = Instant::now();
        let clock = PlaybackClock {
            anchor_pos_ms: 10_000,
            anchor_mono: base,
            rate: 1.0,
            output_latency_ms: 250,
            confidence: ClockConfidence::Exact,
        };
        let later = base + Duration::from_millis(1_500);
        assert_eq!(clock.current_pos_ms(later), 11_250);
    }

    #[test]
    fn pkce_url_and_itunes_parser_work() {
        let verifier = generate_pkce_verifier();
        let challenge = pkce_s256_challenge(&verifier);
        let url = build_spotify_pkce_url(
            "cid123",
            "https://auth.example.com/callback",
            &challenge,
            "st1",
        );
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("client_id=cid123"));

        let itunes_json = json!({
            "results": [{
                "trackId": 42,
                "trackName": "Around the World",
                "artistName": "Daft Punk",
                "collectionName": "Homework",
                "trackTimeMillis": 429000,
                "artworkUrl100": "https://example.com/100x100bb.jpg",
                "trackViewUrl": "https://music.apple.com/song/42"
            }]
        });
        let tracks = parse_itunes_tracks(&itunes_json, "apple_music", 5);
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].cover_url.as_deref(),
            Some("https://example.com/600x600bb.jpg")
        );
    }

    #[tokio::test]
    async fn music_discovery_rotates_provider_candidates_and_preserves_explicit_play() {
        use tokio::io::AsyncBufReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for expected in ["fixture:a", "fixture:b", "fixture:a", "fixture:b"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                tokio::io::BufReader::new(&mut socket)
                    .read_line(&mut request)
                    .await
                    .unwrap();
                assert!(request.starts_with("GET /v1/music/search?"));
                let mut tracks = vec![
                    json!({"track_id": "fixture:a", "title": "First Song", "artist": "Artist"}),
                    json!({"track_id": "fixture:b", "title": "Second Song", "artist": "Artist"}),
                ];
                if request.contains("q=Second+Song") {
                    tracks.reverse();
                }
                let body = json!({ "tracks": tracks }).to_string();
                reply(&mut socket, &body).await;

                let (mut socket, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("POST /v1/music/play "));
                let mut content_length = 0;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(length) = line
                        .trim()
                        .to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                    {
                        content_length = length.parse().unwrap();
                    }
                }
                let mut body = vec![0; content_length];
                reader.read_exact(&mut body).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["track_id"], expected);
                reply(&mut socket, "{}").await;
            }
        });

        async fn reply(socket: &mut tokio::net::TcpStream, body: &str) {
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let config = MusicConfig {
            sources: vec![MusicSourceConfig {
                id: "test_plugin".into(),
                kind: MusicProviderKind::HttpPlugin,
                enabled: true,
                plugin_url: Some(format!("http://{addr}")),
                ..Default::default()
            }],
            default_provider: Some("test_plugin".into()),
            ..Default::default()
        };
        let service = MusicService::from_config(&config, dir.path()).unwrap();
        let mut recent = Vec::new();
        for expected in ["fixture:a", "fixture:b", "fixture:a"] {
            let (track, dispatch, _) = service
                .play_with_history("", None, None, Some(&recent))
                .await
                .unwrap();
            assert!(dispatch.started);
            assert_eq!(track.track_id, expected);
            recent.retain(|key| key != &format!("{} {}", track.title, track.artist).to_lowercase());
            recent.insert(
                0,
                format!("{} {}", track.title, track.artist).to_lowercase(),
            );
        }
        let (track, _, _) = service.play("Second Song", None, None).await.unwrap();
        assert_eq!(track.track_id, "fixture:b");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_plugin_provider_round_trip_and_failure_isolation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /v1/music/search") {
                    json!({
                        "tracks": [{
                            "track_id": "ma:1",
                            "title": "Plugin Track",
                            "artist": "Bridge Artist",
                            "play_uri": "library://track/1"
                        }]
                    })
                    .to_string()
                } else if req.starts_with("POST /v1/music/auth/start") {
                    json!({
                        "challenge_id": "ch-1",
                        "qr_url": "https://bridge.example/link/ch-1",
                        "user_code": "1234-5678",
                        "expires_in_secs": 300
                    })
                    .to_string()
                } else {
                    json!({ "ok": true }).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig {
            sources: vec![
                MusicSourceConfig {
                    id: "dead_plugin".into(),
                    kind: MusicProviderKind::HttpPlugin,
                    name: "Offline Bridge".into(),
                    enabled: true,
                    priority: 1,
                    plugin_url: Some("http://127.0.0.1:1".into()),
                    ..Default::default()
                },
                MusicSourceConfig {
                    id: "live_plugin".into(),
                    kind: MusicProviderKind::HttpPlugin,
                    name: "Music Assistant".into(),
                    enabled: true,
                    priority: 5,
                    plugin_url: Some(format!("http://{addr}")),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();
        // Isolated failure domain: dead_plugin fails, live_plugin still returns results.
        let tracks = svc.search("Plugin", None, 5).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Plugin Track");

        let challenge = svc
            .start_account_link("live_plugin", Some("Alice"), None)
            .await
            .unwrap();
        assert_eq!(challenge.user_code.as_deref(), Some("1234-5678"));
        svc.ingest_receiver_state(
            "live_plugin", MusicProviderKind::HttpPlugin, "Music Assistant", "Plugin Track",
            "Bridge Artist", None, None, true, 0, None, 0, ClockConfidence::Exact, None,
        );
        svc.control_now_playing("dead_plugin", MusicTransportAction::Stop).await.unwrap();
        assert!(svc.now_playing().playing);
        svc.control_now_playing("live_plugin", MusicTransportAction::Toggle).await.unwrap();
        assert!(svc.now_playing().paused);
        server.await.unwrap();

        svc.ingest_receiver_state(
            "dead_plugin", MusicProviderKind::HttpPlugin, "Offline Bridge", "Plugin Track",
            "Bridge Artist", None, None, true, 0, None, 0, ClockConfidence::Exact, None,
        );
        assert!(svc.control_now_playing("dead_plugin", MusicTransportAction::Stop).await.is_err());
        assert!(svc.now_playing().playing);
    }

    #[tokio::test]
    async fn unconfigured_music_service_never_returns_fixture_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig::default();
        assert!(!cfg.allow_fixture_fallback);
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();
        assert!(!svc.is_voice_configured());

        assert!(svc.search("jazz", None, 5).await.is_err());
        assert!(svc.play("bohemian rhapsody", Some("spotify"), None).await.is_err());
        assert!(svc.play("chill beats", Some("youtube_music"), None).await.is_err());
        assert!(svc.play("get lucky", Some("apple_music"), None).await.is_err());
        assert!(svc.play("jazz", None, None).await.is_err());

        // Linking a Spotify account with an access token enables voice configuration.
        svc.accounts()
            .upsert_and_activate(MusicAccount {
                account_id: "sp-1".into(),
                provider_id: "spotify".into(),
                provider_kind: MusicProviderKind::Spotify,
                display_name: "Family".into(),
                handle: None,
                auth_method: AuthMethod::PkceBounceQr,
                active: true,
                linked_at_epoch: 1_700_000_000,
                access_token: Some("live-oauth-token".into()),
                refresh_token: None,
                expires_at_epoch: None,
            })
            .unwrap();
        assert!(svc.is_voice_configured());
    }

    #[tokio::test]
    async fn active_airplay_and_spotify_connect_sessions_support_transport_without_catalog_token() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig::default();
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();
        assert!(!svc.is_voice_configured());

        // Idle pause returns explicit error rather than silently succeeding.
        assert!(svc.control(MusicTransportAction::Pause, None).await.is_err());

        // Active AirPlay session enables voice control & queues external DACP controls.
        svc.set_external_session(Some(ExternalPlaybackSummary {
            provider_id: "apple_music".into(),
            provider_kind: MusicProviderKind::AppleMusic,
            source_label: "AirPlay · iPhone".into(),
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: Some("Hurry Up, We're Dreaming".into()),
            playing: true,
            paused: false,
            position_ms: 12_000,
            duration_ms: Some(243_000),
        }));
        assert!(svc.is_voice_configured());
        let paused = svc.control(MusicTransportAction::Pause, None).await.unwrap();
        assert!(paused.paused);
        assert!(!paused.playing);
        let lyr = svc.set_lyrics_visible(true);
        assert!(lyr.lyrics_visible);
        assert_eq!(lyr.title, "Midnight City");
        assert_eq!(svc.take_pending_lyrics_open(), Some(true));
        let stopped = svc.control(MusicTransportAction::Stop, None).await.unwrap();
        assert!(!stopped.playing && !stopped.paused);
        assert_eq!(
            svc.take_pending_external_controls(),
            vec![MusicTransportAction::Pause, MusicTransportAction::Stop]
        );
        assert!(!svc.is_voice_configured());

        // Active Spotify Connect (librespot) session without Web API token can be controlled cleanly.
        svc.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Starlight",
            "Muse",
            None,
            None,
            true,
            5_000,
            Some(240_000),
            100,
            ClockConfidence::Exact,
            Some("family"),
        );
        assert!(svc.is_voice_configured());
        let sp_paused = svc.control(MusicTransportAction::Pause, None).await.unwrap();
        assert!(sp_paused.paused);
        let sp_resumed = svc.control(MusicTransportAction::Play, None).await.unwrap();
        assert!(sp_resumed.playing);
        assert!(svc.stop_local());
        assert!(!svc.now_playing().playing);
    }

    #[tokio::test]
    async fn youtube_music_innertube_search_play_and_alias_routing_without_fixtures() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("POST /youtubei/v1/search") {
                        (
                            "200 OK",
                            json!({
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
                                                                    "title": { "runs": [{ "text": "Bad ID" }] },
                                                                    "lengthText": { "simpleText": "2:00" }
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "liveYtm1234",
                                                                    "title": { "runs": [{ "text": "Live Radio" }] },
                                                                    "badges": [{ "metadataBadgeRenderer": { "label": "LIVE" } }]
                                                                }
                                                            },
                                                            {
                                                                "videoRenderer": {
                                                                    "videoId": "ytmSong1234",
                                                                    "title": { "runs": [{ "text": "Midnight Jazz" }] },
                                                                    "ownerText": { "runs": [{ "text": "Blue Note Trio" }] },
                                                                    "lengthText": { "simpleText": "4:05" }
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

        let dir = tempfile::tempdir().unwrap();
        let mut sources = MusicConfig::default_sources();
        sources
            .iter_mut()
            .find(|s| s.kind == MusicProviderKind::YouTubeMusic)
            .unwrap()
            .innertube_base_url = Some(format!("http://{addr}"));
        let cfg = MusicConfig {
            sources,
            allow_fixture_fallback: false,
            ..Default::default()
        };
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();
        assert!(svc.is_voice_configured());

        // Alias routing resolves deterministically across YouTube Music, YouTube, Apple Music, Spotify.
        for (alias, expected_kind) in [
            ("youtube music", MusicProviderKind::YouTubeMusic),
            ("yt music", MusicProviderKind::YouTubeMusic),
            ("ytm", MusicProviderKind::YouTubeMusic),
            ("youtube", MusicProviderKind::YouTube),
            ("apple music", MusicProviderKind::AppleMusic),
            ("spotify", MusicProviderKind::Spotify),
        ] {
            let (prov, _) = svc.resolve_target(Some(alias), None).unwrap();
            assert_eq!(prov.kind(), expected_kind, "alias={alias}");
        }

        let (track, dispatch, np) = svc
            .play("midnight jazz", Some("ytm"), None)
            .await
            .unwrap();
        assert_eq!(track.track_id, "ytmSong1234");
        assert_eq!(track.provider_id, "youtube_music");
        assert_eq!(track.title, "Midnight Jazz");
        assert_eq!(track.artist, "Blue Note Trio");
        assert_eq!(track.duration_ms, Some(245_000));
        assert_eq!(track.play_uri, "https://music.youtube.com/watch?v=ytmSong1234");
        assert!(dispatch.started);
        assert_eq!(dispatch.mode, "youtube_wpe");
        assert_eq!(
            dispatch.handoff_url.as_deref(),
            Some("https://www.youtube.com/tv?v=ytmSong1234")
        );
        assert!(np.playing);
        assert_eq!(np.provider_kind, Some(MusicProviderKind::YouTubeMusic));
        assert_eq!(np.title, "Midnight Jazz");

        server.abort();
    }

    #[tokio::test]
    async fn spotify_and_apple_stay_honest_when_unlinked_and_dispatch_against_mock_apis() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.starts_with("GET /spotify/search") {
                        (
                            "200 OK",
                            json!({
                                "tracks": {
                                    "items": [{
                                        "id": "spTrack99",
                                        "name": "Clair de Lune",
                                        "artists": [{ "name": "Debussy" }],
                                        "album": { "name": "Suite bergamasque", "images": [{ "url": "https://img.example/debussy.jpg" }] },
                                        "duration_ms": 302000,
                                        "uri": "spotify:track:spTrack99"
                                    }]
                                }
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("PUT /spotify/me/player/play") {
                        ("204 No Content", String::new())
                    } else if first.starts_with("GET /itunes?") {
                        (
                            "200 OK",
                            json!({
                                "results": [{
                                    "trackId": 987654,
                                    "trackName": "Instant Crush",
                                    "artistName": "Daft Punk",
                                    "collectionName": "Random Access Memories",
                                    "trackTimeMillis": 337000,
                                    "artworkUrl100": "https://img.example/100x100bb.jpg",
                                    "trackViewUrl": "https://music.apple.com/us/album/instant-crush/617154241?i=987654"
                                }]
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("POST /plugin/v1/music/play") {
                        ("200 OK", r#"{"ok":true}"#.to_string())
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

        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig {
            sources: vec![
                MusicSourceConfig {
                    id: "spotify".into(),
                    kind: MusicProviderKind::Spotify,
                    api_base_url: Some(format!("http://{addr}/spotify")),
                    ..Default::default()
                },
                MusicSourceConfig {
                    id: "apple_music".into(),
                    kind: MusicProviderKind::AppleMusic,
                    itunes_search_url: Some(format!("http://{addr}/itunes")),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let svc = MusicService::from_config(&cfg, dir.path()).unwrap();

        // Unlinked Spotify returns AuthRequired honestly.
        let sp_err = svc.play("clair de lune", Some("spotify"), None).await.unwrap_err();
        assert!(matches!(sp_err, MusicError::AuthRequired(_)), "got {sp_err:?}");

        // Apple Music without plugin searches mock iTunes and returns honest airplay_handoff (not started).
        let (am_track, am_disp, am_np) = svc.play("instant crush", Some("apple music"), None).await.unwrap();
        assert_eq!(am_track.title, "Instant Crush");
        assert!(!am_disp.started);
        assert_eq!(am_disp.mode, "airplay_handoff");
        assert!(!am_np.playing && !am_np.paused);
        assert!(!svc.now_playing().playing && !svc.now_playing().paused);

        // Linked Spotify executes GET /search + PUT /me/player/play against mock API.
        svc.accounts()
            .upsert_and_activate(MusicAccount {
                account_id: "sp-acc".into(),
                provider_id: "spotify".into(),
                provider_kind: MusicProviderKind::Spotify,
                display_name: "Alice".into(),
                handle: None,
                auth_method: AuthMethod::PkceBounceQr,
                active: true,
                linked_at_epoch: 1_700_000_000,
                access_token: Some("test-token".into()),
                refresh_token: None,
                expires_at_epoch: None,
            })
            .unwrap();
        let (sp_track, sp_disp, sp_np) = svc.play("clair de lune", Some("spotify"), None).await.unwrap();
        assert_eq!(sp_track.track_id, "spTrack99");
        assert!(sp_disp.started);
        assert_eq!(sp_disp.mode, "spotify_connect_api");
        assert!(sp_np.playing);

        // Apple Music WITH plugin_url dispatches POST /v1/music/play cleanly.
        let apple_plugin = AppleMusicProvider::new(MusicSourceConfig {
            id: "apple_music".into(),
            kind: MusicProviderKind::AppleMusic,
            itunes_search_url: Some(format!("http://{addr}/itunes")),
            plugin_url: Some(format!("http://{addr}/plugin")),
            ..Default::default()
        });
        let hits = apple_plugin.search("instant crush", 5, None).await.unwrap();
        assert_eq!(hits.len(), 1);
        let disp = apple_plugin.play(&hits[0], None).await.unwrap();
        assert!(disp.started);
        assert_eq!(disp.mode, "apple_music_plugin");

        server.abort();
    }
}
