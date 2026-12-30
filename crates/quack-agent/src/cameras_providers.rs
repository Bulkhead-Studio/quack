// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Declarative multi-source camera providers, aggregator/deduplication, and SQLite preset store
//! (`ARCHITECTURE.md`).
//!
//! Public OSS core ships only open, standard protocol providers (`rtsp`, `home_assistant`,
//! `go2rtc`, and the generic `http_plugin` v1 contract). Third-party bridges (Scrypted, Frigate,
//! UniFi Protect, custom NVRs) connect via RTSP, `go2rtc`, or the open `http_plugin` contract with
//! zero vendor SDK coupling in core.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode, Url};
use rusqlite::{Connection, params};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::cameras::{
    CameraDescriptor, CameraError, CameraLayout, CameraSourceKind, RtspTransport,
    expand_url_secrets, fetch_snapshot, parse_go2rtc_streams, parse_http_url_literal,
    parse_rtsp_url_literal, resolve_rtsp_url,
};
use crate::home_ha::{DEFAULT_HA_AREA_CACHE_TTL, HaTokenProvider};
use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_CAMERA_REFRESH_SECONDS: u64 = 120;
pub const MAX_DISCOVERY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(4);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(8);
const STALE_CACHE_FAILURE_LIMIT: u32 = 3;
const HA_AREA_ERROR_BACKOFF: Duration = Duration::from_secs(60);
const HA_HLS_TTL: Duration = Duration::from_secs(240);

const HA_AREA_MAP_TEMPLATE: &str = "\
{% set ns = namespace(items=[]) %}\
{% for s in states.camera %}\
{% set a = area_name(s.entity_id) %}\
{% if a %}{% set ns.items = ns.items + [(s.entity_id, a)] %}{% endif %}\
{% endfor %}\
{{ dict(ns.items) | to_json }}";

/// Requested stream tier for a tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    Main,
    Sub,
}

/// Resolved media transport consumed by the receiver process.
/// `Debug` redacts URLs and headers so credentials/tokens never enter logs.
#[derive(Clone, PartialEq, Eq)]
pub enum StreamTransport {
    Rtsp {
        url: Url,
        protocol: RtspTransport,
    },
    Hls {
        url: Url,
        expires_at: Option<Instant>,
        auth_header: Option<String>,
    },
}

impl StreamTransport {
    pub fn is_expired(&self) -> bool {
        match self {
            Self::Rtsp { .. } => false,
            Self::Hls { expires_at, .. } => expires_at.is_some_and(|at| Instant::now() >= at),
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Rtsp { .. } => "rtsp",
            Self::Hls { .. } => "hls",
        }
    }
}

impl fmt::Debug for StreamTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rtsp { protocol, .. } => f
                .debug_struct("StreamTransport::Rtsp")
                .field("protocol", protocol)
                .field("url", &"<redacted>")
                .finish(),
            Self::Hls {
                expires_at,
                auth_header,
                ..
            } => f
                .debug_struct("StreamTransport::Hls")
                .field("has_expiry", &expires_at.is_some())
                .field("has_auth_header", &auth_header.is_some())
                .field("url", &"<redacted>")
                .finish(),
        }
    }
}

/// Provenance and capability reference for one provider contributing to a merged camera.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct CameraSourceRef {
    pub provider_id: String,
    pub external_id: String,
    #[serde(default)]
    pub kind: CameraSourceKind,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub priority: u16,
    #[serde(default)]
    pub has_main_stream: bool,
    #[serde(default)]
    pub has_sub_stream: bool,
    #[serde(default)]
    pub has_snapshot: bool,
}

/// Normalized camera record returned by any [`CameraProvider::discover`] call.
#[derive(Clone)]
pub struct ProviderCamera {
    pub external_id: String,
    pub canonical_hint: Option<String>,
    pub name: String,
    pub room: Option<String>,
    pub aliases: Vec<String>,
    pub main_url: String,
    pub sub_url: Option<String>,
    pub snapshot_url: Option<String>,
    pub has_main_stream: bool,
    pub has_sub_stream: bool,
    pub has_snapshot: bool,
    pub rtsp_transport: RtspTransport,
    pub has_audio: bool,
    pub always_on: bool,
    pub is_local_device: bool,
}

impl fmt::Debug for ProviderCamera {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderCamera")
            .field("external_id", &self.external_id)
            .field("name", &self.name)
            .field("room", &self.room)
            .field("has_main_stream", &self.has_main_stream)
            .field("has_sub_stream", &self.has_sub_stream)
            .field("has_snapshot", &self.has_snapshot)
            .finish_non_exhaustive()
    }
}

/// Sanitized health report for one configured provider (safe for `status_json` & `quackctl`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProviderHealth {
    pub provider_id: String,
    pub kind: CameraSourceKind,
    pub label: String,
    pub priority: u16,
    pub healthy: bool,
    pub camera_count: usize,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub last_refresh_epoch_ms: Option<u64>,
}

/// Stream preference for Home Assistant cameras.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HaStreamPreference {
    #[default]
    RtspThenHls,
    Hls,
    SnapshotOnly,
}

/// Optional per-camera declarative override & cross-source merge hints.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct CameraOverrideConfig {
    pub name: Option<String>,
    pub room: Option<String>,
    pub aliases: Vec<String>,
    /// External IDs (either `external_id` or `provider_id:external_id`) forced to merge into this
    /// canonical camera ID.
    pub merge_external_ids: Vec<String>,
    /// Opt out of automatic name-based merging across providers.
    pub distinct: bool,
    pub always_on: Option<bool>,
    pub has_audio: Option<bool>,
    pub source_badge: Option<String>,
}

const fn default_true() -> bool {
    true
}
const fn default_rtsp_priority() -> u16 {
    100
}
const fn default_go2rtc_priority() -> u16 {
    80
}
const fn default_plugin_priority() -> u16 {
    75
}
const fn default_ha_priority() -> u16 {
    50
}
const fn default_rtsp_port() -> u16 {
    8554
}
const fn default_refresh_seconds() -> u64 {
    DEFAULT_CAMERA_REFRESH_SECONDS
}

/// One declarative entry inside `[[quack.cameras.sources]]`.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CameraSourceConfig {
    /// Direct RTSP/ONVIF cameras, MediaMTX streams, and local device camera entries.
    Rtsp {
        #[serde(default = "default_rtsp_id")]
        id: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_rtsp_priority")]
        priority: u16,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        cameras: Vec<CameraDescriptor>,
        #[serde(default)]
        snapshot_auth_header_env: Option<String>,
        #[serde(default)]
        tls_pin_sha256: Option<String>,
    },
    /// Native Home Assistant `camera.*` auto-discovery reusing Quack's existing HA OAuth.
    HomeAssistant {
        #[serde(default = "default_ha_id")]
        id: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_ha_priority")]
        priority: u16,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        include: Vec<String>,
        #[serde(default)]
        exclude: Vec<String>,
        #[serde(default)]
        prefer_stream: HaStreamPreference,
        #[serde(default)]
        go2rtc_url: Option<String>,
        #[serde(default = "default_rtsp_port")]
        go2rtc_rtsp_port: u16,
    },
    /// Open-source `go2rtc` REST + RTSP discovery.
    #[serde(rename = "go2rtc")]
    Go2Rtc {
        #[serde(default = "default_go2rtc_id")]
        id: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_go2rtc_priority")]
        priority: u16,
        #[serde(default)]
        label: Option<String>,
        base_url: String,
        #[serde(default = "default_rtsp_port")]
        rtsp_port: u16,
        #[serde(default)]
        auth_header_env: Option<String>,
        #[serde(default)]
        tls_pin_sha256: Option<String>,
    },
    /// Open vendor-neutral Quack Camera Plugin v1 HTTP+JSON bridge (Scrypted, Frigate, Protect…).
    HttpPlugin {
        id: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_plugin_priority")]
        priority: u16,
        #[serde(default)]
        label: Option<String>,
        base_url: String,
        #[serde(default)]
        auth_header_env: Option<String>,
        #[serde(default)]
        auth_scheme: Option<String>,
        #[serde(default)]
        tls_pin_sha256: Option<String>,
    },
}

fn default_rtsp_id() -> String {
    "direct".into()
}
fn default_ha_id() -> String {
    "home_assistant".into()
}
fn default_go2rtc_id() -> String {
    "go2rtc".into()
}

impl CameraSourceConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::Rtsp { id, .. }
            | Self::HomeAssistant { id, .. }
            | Self::Go2Rtc { id, .. }
            | Self::HttpPlugin { id, .. } => id,
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Rtsp { enabled, .. }
            | Self::HomeAssistant { enabled, .. }
            | Self::Go2Rtc { enabled, .. }
            | Self::HttpPlugin { enabled, .. } => *enabled,
        }
    }
}

impl fmt::Debug for CameraSourceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rtsp {
                id,
                enabled,
                priority,
                cameras,
                ..
            } => f
                .debug_struct("CameraSourceConfig::Rtsp")
                .field("id", id)
                .field("enabled", enabled)
                .field("priority", priority)
                .field("camera_count", &cameras.len())
                .finish(),
            Self::HomeAssistant {
                id,
                enabled,
                priority,
                prefer_stream,
                ..
            } => f
                .debug_struct("CameraSourceConfig::HomeAssistant")
                .field("id", id)
                .field("enabled", enabled)
                .field("priority", priority)
                .field("prefer_stream", prefer_stream)
                .finish(),
            Self::Go2Rtc {
                id,
                enabled,
                priority,
                rtsp_port,
                ..
            } => f
                .debug_struct("CameraSourceConfig::Go2Rtc")
                .field("id", id)
                .field("enabled", enabled)
                .field("priority", priority)
                .field("rtsp_port", rtsp_port)
                .finish_non_exhaustive(),
            Self::HttpPlugin {
                id,
                enabled,
                priority,
                label,
                ..
            } => f
                .debug_struct("CameraSourceConfig::HttpPlugin")
                .field("id", id)
                .field("enabled", enabled)
                .field("priority", priority)
                .field("label", label)
                .finish_non_exhaustive(),
        }
    }
}

/// Top-level `[quack.cameras]` configuration.
///
/// Accepts both the declarative multi-source table (`[quack.cameras]` + `[[quack.cameras.sources]]`)
/// and the legacy Phase 1 array (`[[quack.cameras]]`) for 100% backward compatibility.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CamerasConfig {
    pub constant_monitor: bool,
    pub refresh_interval_seconds: u64,
    pub auto_merge_by_name: bool,
    pub show_source_badges: bool,
    pub auto_discover_home_assistant: bool,
    pub sources: Vec<CameraSourceConfig>,
    pub overrides: BTreeMap<String, CameraOverrideConfig>,
}

impl Default for CamerasConfig {
    fn default() -> Self {
        Self {
            constant_monitor: true,
            refresh_interval_seconds: DEFAULT_CAMERA_REFRESH_SECONDS,
            auto_merge_by_name: true,
            show_source_badges: false,
            auto_discover_home_assistant: true,
            sources: Vec::new(),
            overrides: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
struct CamerasTableConfig {
    constant_monitor: bool,
    refresh_interval_seconds: u64,
    auto_merge_by_name: bool,
    show_source_badges: bool,
    auto_discover_home_assistant: bool,
    sources: Vec<CameraSourceConfig>,
    overrides: BTreeMap<String, CameraOverrideConfig>,
}

impl Default for CamerasTableConfig {
    fn default() -> Self {
        Self {
            constant_monitor: true,
            refresh_interval_seconds: default_refresh_seconds(),
            auto_merge_by_name: true,
            show_source_badges: false,
            auto_discover_home_assistant: true,
            sources: Vec::new(),
            overrides: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CamerasConfigWire {
    Legacy(Vec<CameraDescriptor>),
    Table(CamerasTableConfig),
}

impl<'de> Deserialize<'de> for CamerasConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match CamerasConfigWire::deserialize(deserializer)? {
            CamerasConfigWire::Legacy(cameras) => Ok(Self::from_legacy_descriptors(cameras)),
            CamerasConfigWire::Table(t) => Ok(Self {
                constant_monitor: t.constant_monitor,
                refresh_interval_seconds: t.refresh_interval_seconds,
                auto_merge_by_name: t.auto_merge_by_name,
                show_source_badges: t.show_source_badges,
                auto_discover_home_assistant: t.auto_discover_home_assistant,
                sources: t.sources,
                overrides: t.overrides,
            }),
        }
    }
}

impl CamerasConfig {
    pub fn from_legacy_descriptors(cameras: Vec<CameraDescriptor>) -> Self {
        let mut cfg = Self::default();
        if !cameras.is_empty() {
            cfg.sources.push(CameraSourceConfig::Rtsp {
                id: "manual".into(),
                enabled: true,
                priority: default_rtsp_priority(),
                label: Some("Direct".into()),
                cameras,
                snapshot_auth_header_env: None,
                tls_pin_sha256: None,
            });
        }
        cfg
    }

    /// Synchronously available direct/RTSP descriptors for immediate startup before async
    /// discovery completes.
    pub fn static_descriptors(&self) -> Vec<CameraDescriptor> {
        let mut out = Vec::new();
        for source in &self.sources {
            if let CameraSourceConfig::Rtsp {
                id,
                enabled: true,
                cameras,
                ..
            } = source
            {
                for cam in cameras {
                    let mut entry = cam.clone();
                    if entry.provider_id.is_none() {
                        entry.provider_id = Some(id.clone());
                    }
                    if entry.external_id.is_none() {
                        entry.external_id = Some(entry.id.clone());
                    }
                    out.push(entry);
                }
            }
        }
        out
    }

    /// Effective enabled source list including legacy `[quack.go2rtc]` and automatic Home Assistant
    /// discovery when HA auth is attached.
    pub fn effective_sources(
        &self,
        legacy_go2rtc: Option<&crate::cameras::Go2RtcConfig>,
        ha_attached: bool,
    ) -> Vec<CameraSourceConfig> {
        let mut sources = self.sources.clone();
        if let Some(go2rtc) = legacy_go2rtc
            && !sources
                .iter()
                .any(|s| matches!(s, CameraSourceConfig::Go2Rtc { .. }))
        {
            sources.push(CameraSourceConfig::Go2Rtc {
                id: default_go2rtc_id(),
                enabled: true,
                priority: default_go2rtc_priority(),
                label: Some("go2rtc".into()),
                base_url: go2rtc.base_url.clone(),
                rtsp_port: go2rtc.rtsp_port,
                auth_header_env: None,
                tls_pin_sha256: None,
            });
        }
        if ha_attached
            && self.auto_discover_home_assistant
            && !sources
                .iter()
                .any(|s| matches!(s, CameraSourceConfig::HomeAssistant { .. }))
        {
            sources.push(CameraSourceConfig::HomeAssistant {
                id: default_ha_id(),
                enabled: true,
                priority: default_ha_priority(),
                label: Some("Home Assistant".into()),
                include: Vec::new(),
                exclude: vec![
                    "camera.*_map".into(),
                    "camera.*_radar".into(),
                    "camera.*_weather*".into(),
                ],
                prefer_stream: HaStreamPreference::RtspThenHls,
                go2rtc_url: None,
                go2rtc_rtsp_port: default_rtsp_port(),
            });
        }
        sources.into_iter().filter(|s| s.enabled()).collect()
    }
}

/// Optional Home Assistant connection credentials passed into [`CameraAggregator::from_config`].
#[derive(Clone)]
pub struct HaCameraAuth {
    pub base_url: String,
    pub token_provider: HaTokenProvider,
    pub token_refresher: Option<HaTokenProvider>,
}

impl fmt::Debug for HaCameraAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HaCameraAuth")
            .field("has_base_url", &!self.base_url.is_empty())
            .field("has_refresher", &self.token_refresher.is_some())
            .finish()
    }
}

/// Pluggable camera source contract.
#[async_trait]
pub trait CameraProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn kind(&self) -> CameraSourceKind;
    fn label(&self) -> &str;
    fn priority(&self) -> u16;
    async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError>;
    async fn resolve_stream(
        &self,
        external_id: &str,
        quality: StreamQuality,
    ) -> Result<Option<StreamTransport>, CameraError>;
    async fn fetch_snapshot(&self, external_id: &str) -> Result<Vec<u8>, CameraError>;
}

/// Read an environment variable secret without ever echoing its name or value in errors.
pub fn resolve_env_secret(var_name: &str) -> Result<String, CameraError> {
    let name = var_name.trim();
    let mut chars = name.bytes();
    if !chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(CameraError::InvalidPlaceholder);
    }
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or(CameraError::MissingVariable)
}

fn build_auth_header(
    env_var: Option<&str>,
    scheme: Option<&str>,
) -> Result<Option<(String, String)>, CameraError> {
    let Some(var) = env_var.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let secret = resolve_env_secret(var)?;
    let scheme = scheme.map(str::trim).filter(|s| !s.is_empty());
    match scheme {
        None | Some("Bearer") | Some("bearer") => {
            Ok(Some(("Authorization".into(), format!("Bearer {secret}"))))
        }
        Some("Basic") | Some("basic") => {
            Ok(Some(("Authorization".into(), format!("Basic {secret}"))))
        }
        Some(raw) if raw.contains(':') => {
            let (hdr, prefix) = raw.split_once(':').unwrap();
            let val = if prefix.trim().is_empty() {
                secret
            } else {
                format!("{} {secret}", prefix.trim())
            };
            Ok(Some((hdr.trim().to_string(), val)))
        }
        Some(hdr) => Ok(Some((hdr.to_string(), secret))),
    }
}

fn parse_http_url(template: &str) -> Result<Url, CameraError> {
    let url = Url::parse(&expand_url_secrets(template)?).map_err(|_| CameraError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(CameraError::InvalidUrl);
    }
    Ok(url)
}

async fn get_bytes_limited(
    req: reqwest::RequestBuilder,
    limit: usize,
) -> Result<Vec<u8>, CameraError> {
    get_bytes_limited_timeout(req, limit, PROVIDER_TIMEOUT).await
}

async fn get_bytes_limited_timeout(
    req: reqwest::RequestBuilder,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, CameraError> {
    let mut response = req
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| CameraError::Discovery)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| CameraError::Discovery)? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(CameraError::Discovery);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn new_http_client() -> Client {
    ensure_rustls_crypto_provider();
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROVIDER_TIMEOUT)
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn build_http_client(tls_pin_sha256: Option<&str>) -> Result<Client, CameraError> {
    ensure_rustls_crypto_provider();
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(SNAPSHOT_TIMEOUT);
    if let Some(pin) = tls_pin_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        let tls_cfg =
            crate::home_keel::build_pinned_tls_config(pin).map_err(|_| CameraError::InvalidUrl)?;
        builder = builder.tls_backend_preconfigured(tls_cfg);
    }
    builder.build().map_err(|_| CameraError::InvalidUrl)
}

fn url_is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(crate::security::is_loopback_host)
}

fn is_safe_plugin_http_target(url: &Url, allow_loopback: bool) -> bool {
    let policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpAndHttps,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: true,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: false,
    };
    crate::security::validate_parsed_ssrf_url(url, policy).is_ok()
}

fn same_http_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Simple wildcard matcher supporting `*` and `?` (case-insensitive).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.trim().to_ascii_lowercase().chars().collect();
    let txt: Vec<char> = text.trim().to_ascii_lowercase().chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == txt[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_p = Some(p);
            p += 1;
            star_t = t;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// Deterministic canonical slug derived from a human-readable camera or preset name.
pub fn slugify_camera_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Extract a credential-free `scheme://host:port/path` key for Tier-2 deduplication.
pub fn strip_url_credentials(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("${") {
        // Still strip userinfo manually when template placeholders are present.
        let (scheme, rest) = trimmed.split_once("://")?;
        let after_auth = rest.rsplit_once('@').map_or(rest, |(_, tail)| tail);
        let without_query = after_auth.split(['?', '#']).next().unwrap_or(after_auth);
        let clean = without_query.trim_end_matches('/').to_ascii_lowercase();
        if clean.is_empty() {
            return None;
        }
        return Some(format!("{}://{clean}", scheme.to_ascii_lowercase()));
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed
        .port()
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let path = parsed.path().trim_end_matches('/').to_ascii_lowercase();
    Some(format!("{}://{host}{port}{path}", parsed.scheme()))
}

fn normalize_key(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ---------------------------------------------------------------------------
// 1. Direct RTSP / ONVIF / LocalDevice Provider
// ---------------------------------------------------------------------------

pub struct ManualRtspProvider {
    id: String,
    label: String,
    priority: u16,
    cameras: Vec<CameraDescriptor>,
    snapshot_auth_header_env: Option<String>,
    client: Option<Client>,
}

impl ManualRtspProvider {
    pub fn new(
        id: impl Into<String>,
        label: Option<String>,
        priority: u16,
        cameras: Vec<CameraDescriptor>,
        snapshot_auth_header_env: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.unwrap_or_else(|| "Direct".into()),
            priority,
            cameras,
            snapshot_auth_header_env,
            client: Some(new_http_client()),
        }
    }

    pub fn with_tls_pin(mut self, tls_pin_sha256: Option<String>) -> Self {
        if tls_pin_sha256
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            self.client = build_http_client(tls_pin_sha256.as_deref()).ok();
        }
        self
    }
}

#[async_trait]
impl CameraProvider for ManualRtspProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> CameraSourceKind {
        CameraSourceKind::Manual
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u16 {
        self.priority
    }

    async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError> {
        Ok(self
            .cameras
            .iter()
            .filter(|cam| !cam.id.trim().is_empty())
            .map(|cam| ProviderCamera {
                external_id: cam.id.clone(),
                canonical_hint: strip_url_credentials(&cam.main_url),
                name: cam.name.clone(),
                room: cam.room.clone(),
                aliases: cam.aliases.clone(),
                main_url: cam.main_url.clone(),
                sub_url: cam.sub_url.clone(),
                snapshot_url: cam.snapshot_url.clone(),
                has_main_stream: !cam.main_url.trim().is_empty(),
                has_sub_stream: cam.sub_url.as_deref().is_some_and(|u| !u.trim().is_empty()),
                has_snapshot: cam
                    .snapshot_url
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty()),
                rtsp_transport: cam.rtsp_transport,
                has_audio: cam.has_audio,
                always_on: cam.always_on,
                is_local_device: cam.source == CameraSourceKind::LocalDevice,
            })
            .collect())
    }

    async fn resolve_stream(
        &self,
        external_id: &str,
        quality: StreamQuality,
    ) -> Result<Option<StreamTransport>, CameraError> {
        let cam = self
            .cameras
            .iter()
            .find(|c| c.id == external_id)
            .ok_or(CameraError::NotFound)?;
        let raw = match quality {
            StreamQuality::Main => Some(cam.main_url.as_str())
                .filter(|u| !u.is_empty())
                .or_else(|| cam.sub_url.as_deref().filter(|u| !u.is_empty())),
            StreamQuality::Sub => cam
                .sub_url
                .as_deref()
                .filter(|u| !u.is_empty())
                .or_else(|| Some(cam.main_url.as_str()).filter(|u| !u.is_empty())),
        };
        let Some(template) = raw else {
            return Ok(None);
        };
        let url = resolve_rtsp_url(template)?;
        Ok(Some(StreamTransport::Rtsp {
            url,
            protocol: cam.rtsp_transport,
        }))
    }

    async fn fetch_snapshot(&self, external_id: &str) -> Result<Vec<u8>, CameraError> {
        let cam = self
            .cameras
            .iter()
            .find(|c| c.id == external_id)
            .ok_or(CameraError::NotFound)?;
        let template = cam
            .snapshot_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or(CameraError::Discovery)?;
        let url = parse_http_url(template)?;
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let mut req = client.get(url);
        if let Some((hdr, val)) =
            build_auth_header(self.snapshot_auth_header_env.as_deref(), None)?
        {
            req = req.header(hdr, val);
        }
        get_bytes_limited_timeout(req, MAX_SNAPSHOT_BYTES, SNAPSHOT_TIMEOUT).await
    }
}

// ---------------------------------------------------------------------------
// 2. go2rtc Auto-Discovery Provider
// ---------------------------------------------------------------------------

pub struct Go2RtcProvider {
    id: String,
    label: String,
    priority: u16,
    base_url: String,
    rtsp_port: u16,
    auth_header_env: Option<String>,
    client: Option<Client>,
    cached: RwLock<HashMap<String, ProviderCamera>>,
}

impl Go2RtcProvider {
    pub fn new(
        id: impl Into<String>,
        label: Option<String>,
        priority: u16,
        base_url: impl Into<String>,
        rtsp_port: u16,
        auth_header_env: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.unwrap_or_else(|| "go2rtc".into()),
            priority,
            base_url: base_url.into(),
            rtsp_port,
            auth_header_env,
            client: Some(new_http_client()),
            cached: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_tls_pin(mut self, tls_pin_sha256: Option<String>) -> Self {
        if tls_pin_sha256
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            self.client = build_http_client(tls_pin_sha256.as_deref()).ok();
        }
        self
    }
}

#[async_trait]
impl CameraProvider for Go2RtcProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> CameraSourceKind {
        CameraSourceKind::Go2Rtc
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u16 {
        self.priority
    }

    async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError> {
        let base = parse_http_url(&self.base_url)?;
        let endpoint = base
            .join("/api/streams")
            .map_err(|_| CameraError::InvalidUrl)?;
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let mut req = client.get(endpoint);
        if let Some((hdr, val)) = build_auth_header(self.auth_header_env.as_deref(), None)? {
            req = req.header(hdr, val);
        }
        let body = get_bytes_limited(req, MAX_DISCOVERY_BYTES).await?;
        let payload: Value = serde_json::from_slice(&body).map_err(|_| CameraError::Discovery)?;
        let descriptors = parse_go2rtc_streams(&base, self.rtsp_port, &payload)?;
        let items: Vec<ProviderCamera> = descriptors
            .into_iter()
            .map(|d| ProviderCamera {
                external_id: d.id.clone(),
                canonical_hint: strip_url_credentials(&d.main_url),
                name: sanitize_text(&d.name, 80),
                room: None,
                aliases: Vec::new(),
                has_main_stream: !d.main_url.is_empty(),
                has_sub_stream: d.sub_url.is_some(),
                has_snapshot: d.snapshot_url.is_some(),
                main_url: d.main_url,
                sub_url: d.sub_url,
                snapshot_url: d.snapshot_url,
                rtsp_transport: d.rtsp_transport,
                has_audio: d.has_audio,
                always_on: d.always_on,
                is_local_device: false,
            })
            .collect();
        let mut map = self.cached.write().unwrap();
        map.clear();
        for item in &items {
            map.insert(item.external_id.clone(), item.clone());
        }
        Ok(items)
    }

    async fn resolve_stream(
        &self,
        external_id: &str,
        quality: StreamQuality,
    ) -> Result<Option<StreamTransport>, CameraError> {
        let entry = self.cached.read().unwrap().get(external_id).cloned();
        let template = match entry {
            Some(cam) => match quality {
                StreamQuality::Main => Some(cam.main_url)
                    .filter(|u| !u.is_empty())
                    .or(cam.sub_url),
                StreamQuality::Sub => cam.sub_url.or_else(|| {
                    Some(cam.main_url).filter(|u| !u.is_empty())
                }),
            },
            None => {
                let base = parse_http_url(&self.base_url)?;
                let host = base.host().ok_or(CameraError::InvalidUrl)?;
                let mut rtsp = Url::parse(&format!("rtsp://{host}:{}/", self.rtsp_port))
                    .map_err(|_| CameraError::InvalidUrl)?;
                rtsp.path_segments_mut()
                    .expect("RTSP URL has a host")
                    .push(external_id);
                Some(rtsp.to_string())
            }
        };
        let Some(url_str) = template else {
            return Ok(None);
        };
        let url = resolve_rtsp_url(&url_str)?;
        Ok(Some(StreamTransport::Rtsp {
            url,
            protocol: RtspTransport::Tcp,
        }))
    }

    async fn fetch_snapshot(&self, external_id: &str) -> Result<Vec<u8>, CameraError> {
        let base = parse_http_url(&self.base_url)?;
        let mut endpoint = base
            .join("/api/frame.jpeg")
            .map_err(|_| CameraError::InvalidUrl)?;
        endpoint.query_pairs_mut().append_pair("src", external_id);
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let mut req = client.get(endpoint);
        if let Some((hdr, val)) = build_auth_header(self.auth_header_env.as_deref(), None)? {
            req = req.header(hdr, val);
        }
        get_bytes_limited_timeout(req, MAX_SNAPSHOT_BYTES, SNAPSHOT_TIMEOUT).await
    }
}

// ---------------------------------------------------------------------------
// 3. Home Assistant Camera Provider (reuses existing HA OAuth)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HaAreaCache {
    map: HashMap<String, String>,
    last_success: Option<Instant>,
    last_attempt: Option<Instant>,
}

pub struct HomeAssistantCameraProvider {
    id: String,
    label: String,
    priority: u16,
    base_url: String,
    token_provider: HaTokenProvider,
    token_refresher: Option<HaTokenProvider>,
    include: Vec<String>,
    exclude: Vec<String>,
    prefer_stream: HaStreamPreference,
    go2rtc_url: Option<String>,
    go2rtc_rtsp_port: u16,
    client: Client,
    areas: Mutex<HaAreaCache>,
    /// Optional matched go2rtc RTSP URLs keyed by HA `entity_id`.
    go2rtc_streams: RwLock<HashMap<String, (String, Option<String>)>>,
}

impl HomeAssistantCameraProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        label: Option<String>,
        priority: u16,
        auth: HaCameraAuth,
        include: Vec<String>,
        exclude: Vec<String>,
        prefer_stream: HaStreamPreference,
        go2rtc_url: Option<String>,
        go2rtc_rtsp_port: u16,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.unwrap_or_else(|| "Home Assistant".into()),
            priority,
            base_url: auth.base_url.trim().trim_end_matches('/').to_string(),
            token_provider: auth.token_provider,
            token_refresher: auth.token_refresher,
            include,
            exclude,
            prefer_stream,
            go2rtc_url: go2rtc_url.filter(|u| !u.trim().is_empty()),
            go2rtc_rtsp_port,
            client: new_http_client(),
            areas: Mutex::new(HaAreaCache::default()),
            go2rtc_streams: RwLock::new(HashMap::new()),
        }
    }

    fn current_token(&self) -> Result<String, CameraError> {
        (self.token_provider)()
            .ok()
            .filter(|t| !t.trim().is_empty())
            .ok_or(CameraError::ProviderUnavailable)
    }

    fn fresh_token(&self) -> Result<String, CameraError> {
        let res = match &self.token_refresher {
            Some(r) => r(),
            None => (self.token_provider)(),
        };
        res.ok()
            .filter(|t| !t.trim().is_empty())
            .ok_or(CameraError::ProviderUnavailable)
    }

    async fn send_authed<F>(&self, build: F) -> Result<reqwest::Response, CameraError>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let token = self.current_token()?;
        let resp = build(&token)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|_| CameraError::Discovery)?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let fresh = self.fresh_token()?;
        build(&fresh)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|_| CameraError::Discovery)
    }

    async fn refresh_areas_if_stale(&self) -> HashMap<String, String> {
        let should_fetch = {
            let cache = self.areas.lock().unwrap();
            if cache
                .last_success
                .is_some_and(|t| t.elapsed() < DEFAULT_HA_AREA_CACHE_TTL)
            {
                false
            } else {
                !cache
                    .last_attempt
                    .is_some_and(|t| t.elapsed() < HA_AREA_ERROR_BACKOFF)
            }
        };
        if !should_fetch {
            return self.areas.lock().unwrap().map.clone();
        }
        let url = format!("{}/api/template", self.base_url);
        let body = json!({ "template": HA_AREA_MAP_TEMPLATE });
        let fetched = match self
            .send_authed(|tok| self.client.post(&url).bearer_auth(tok).json(&body))
            .await
        {
            Ok(resp) if resp.status().is_success() => resp
                .text()
                .await
                .ok()
                .and_then(|txt| serde_json::from_str::<HashMap<String, String>>(txt.trim()).ok()),
            _ => None,
        };
        let now = Instant::now();
        let mut cache = self.areas.lock().unwrap();
        cache.last_attempt = Some(now);
        if let Some(map) = fetched {
            cache.last_success = Some(now);
            cache.map = map;
        }
        cache.map.clone()
    }

    fn entity_allowed(&self, entity_id: &str) -> bool {
        if !entity_id.starts_with("camera.") {
            return false;
        }
        if !self.include.is_empty() && !self.include.iter().any(|p| glob_match(p, entity_id)) {
            return false;
        }
        if self.exclude.iter().any(|p| glob_match(p, entity_id)) {
            return false;
        }
        true
    }

    async fn fetch_companion_go2rtc(&self) -> HashMap<String, (String, Option<String>)> {
        let Some(base_str) = self.go2rtc_url.as_deref() else {
            return HashMap::new();
        };
        let Ok(base) = parse_http_url(base_str) else {
            return HashMap::new();
        };
        let Ok(endpoint) = base.join("/api/streams") else {
            return HashMap::new();
        };
        let Ok(bytes) = get_bytes_limited(self.client.get(endpoint), MAX_DISCOVERY_BYTES).await
        else {
            return HashMap::new();
        };
        let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
            return HashMap::new();
        };
        let Ok(cams) = parse_go2rtc_streams(&base, self.go2rtc_rtsp_port, &payload) else {
            return HashMap::new();
        };
        cams.into_iter()
            .map(|c| (c.id, (c.main_url, c.sub_url)))
            .collect()
    }

    async fn resolve_ha_ws_hls(&self, entity_id: &str) -> Result<Option<StreamTransport>, CameraError> {
        ensure_rustls_crypto_provider();
        let ws_url = ha_websocket_url(&self.base_url)?;
        let mut token = self.current_token()?;
        for attempt in 0..2 {
            let (mut ws, _) = tokio::time::timeout(
                PROVIDER_TIMEOUT,
                tokio_tungstenite::connect_async(ws_url.as_str()),
            )
            .await
            .map_err(|_| CameraError::Discovery)?
            .map_err(|_| CameraError::Discovery)?;

            // Wait for auth_required
            let Some(Ok(WsMessage::Text(hello))) =
                tokio::time::timeout(PROVIDER_TIMEOUT, ws.next())
                    .await
                    .ok()
                    .flatten()
            else {
                return Err(CameraError::Discovery);
            };
            let hello_json: Value =
                serde_json::from_str(&hello).map_err(|_| CameraError::Discovery)?;
            if hello_json.get("type").and_then(Value::as_str) != Some("auth_required") {
                return Err(CameraError::Discovery);
            }

            let auth_msg = json!({"type": "auth", "access_token": token}).to_string();
            ws.send(WsMessage::Text(auth_msg.into()))
                .await
                .map_err(|_| CameraError::Discovery)?;

            let Some(Ok(WsMessage::Text(auth_reply))) =
                tokio::time::timeout(PROVIDER_TIMEOUT, ws.next())
                    .await
                    .ok()
                    .flatten()
            else {
                return Err(CameraError::Discovery);
            };
            let auth_json: Value =
                serde_json::from_str(&auth_reply).map_err(|_| CameraError::Discovery)?;
            match auth_json.get("type").and_then(Value::as_str) {
                Some("auth_ok") => {}
                Some("auth_invalid") if attempt == 0 => {
                    token = self.fresh_token()?;
                    continue;
                }
                _ => return Err(CameraError::ProviderUnavailable),
            }

            let req = json!({
                "id": 1,
                "type": "camera/stream",
                "entity_id": entity_id,
                "format": "hls",
            })
            .to_string();
            ws.send(WsMessage::Text(req.into()))
                .await
                .map_err(|_| CameraError::Discovery)?;

            let Some(Ok(WsMessage::Text(reply))) =
                tokio::time::timeout(PROVIDER_TIMEOUT, ws.next())
                    .await
                    .ok()
                    .flatten()
            else {
                return Ok(None);
            };
            let _ = ws.close(None).await;
            let parsed: Value = serde_json::from_str(&reply).map_err(|_| CameraError::Discovery)?;
            if parsed.get("success").and_then(Value::as_bool) != Some(true) {
                return Ok(None);
            }
            let Some(rel_url) = parsed
                .get("result")
                .and_then(|r| r.get("url"))
                .and_then(Value::as_str)
            else {
                return Ok(None);
            };
            let base = parse_http_url(&self.base_url)?;
            let full = base.join(rel_url).map_err(|_| CameraError::InvalidUrl)?;
            if !matches!(full.scheme(), "http" | "https") {
                return Err(CameraError::InvalidUrl);
            }
            return Ok(Some(StreamTransport::Hls {
                url: full,
                expires_at: Some(Instant::now() + HA_HLS_TTL),
                auth_header: None,
            }));
        }
        Err(CameraError::ProviderUnavailable)
    }
}

fn ha_websocket_url(base_url: &str) -> Result<Url, CameraError> {
    let mut url = parse_http_url(base_url)?;
    let ws_scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err(CameraError::InvalidUrl),
    };
    url.set_scheme(ws_scheme)
        .map_err(|_| CameraError::InvalidUrl)?;
    url.set_path("/api/websocket");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

#[async_trait]
impl CameraProvider for HomeAssistantCameraProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> CameraSourceKind {
        CameraSourceKind::HomeAssistant
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u16 {
        self.priority
    }

    async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError> {
        let states_url = format!("{}/api/states", self.base_url);
        let resp = self
            .send_authed(|tok| self.client.get(&states_url).bearer_auth(tok))
            .await?;
        if !resp.status().is_success() {
            return Err(CameraError::Discovery);
        }
        let body = resp.bytes().await.map_err(|_| CameraError::Discovery)?;
        if body.len() > MAX_DISCOVERY_BYTES * 8 {
            return Err(CameraError::Discovery);
        }
        let states: Vec<Value> =
            serde_json::from_slice(&body).map_err(|_| CameraError::Discovery)?;
        let area_map = self.refresh_areas_if_stale().await;
        let companion = self.fetch_companion_go2rtc().await;
        let mut matched_rtsp = HashMap::new();
        let mut cameras = Vec::new();

        for item in states {
            let Some(entity_id) = item.get("entity_id").and_then(Value::as_str) else {
                continue;
            };
            if !self.entity_allowed(entity_id) {
                continue;
            }
            let state_str = item
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("idle");
            let attrs = item.get("attributes").and_then(Value::as_object);
            let object_slug = entity_id.strip_prefix("camera.").unwrap_or(entity_id);
            let friendly = attrs
                .and_then(|a| a.get("friendly_name"))
                .and_then(Value::as_str)
                .map(|s| sanitize_text(s, 80))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| object_slug.replace('_', " "));
            let room = area_map
                .get(entity_id)
                .map(|r| sanitize_text(r, 48))
                .filter(|s| !s.is_empty());
            let supported_features = attrs
                .and_then(|a| a.get("supported_features"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // Home Assistant CameraEntityFeature.STREAM == 2
            let ha_supports_stream = (supported_features & 2) != 0;
            let battery_powered = attrs
                .and_then(|a| a.get("battery_level"))
                .is_some()
                || state_str.eq_ignore_ascii_case("standby");

            let companion_pair = companion
                .get(entity_id)
                .or_else(|| companion.get(object_slug))
                .cloned();
            let (main_url, sub_url) = match &companion_pair {
                Some((m, s)) => {
                    matched_rtsp.insert(entity_id.to_string(), (m.clone(), s.clone()));
                    (m.clone(), s.clone())
                }
                None => (String::new(), None),
            };
            let has_main_stream = match self.prefer_stream {
                HaStreamPreference::SnapshotOnly => false,
                HaStreamPreference::RtspThenHls => !main_url.is_empty() || ha_supports_stream,
                HaStreamPreference::Hls => ha_supports_stream,
            };
            let has_sub_stream = sub_url.is_some();

            cameras.push(ProviderCamera {
                external_id: entity_id.to_string(),
                canonical_hint: Some(entity_id.to_string()),
                name: friendly,
                room,
                aliases: vec![object_slug.replace('_', " ")],
                main_url,
                sub_url,
                snapshot_url: Some(format!("{}/api/camera_proxy/{entity_id}", self.base_url)),
                has_main_stream,
                has_sub_stream,
                has_snapshot: true,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: !battery_powered,
                is_local_device: false,
            });
        }
        *self.go2rtc_streams.write().unwrap() = matched_rtsp;
        cameras.sort_by(|a, b| a.external_id.cmp(&b.external_id));
        Ok(cameras)
    }

    async fn resolve_stream(
        &self,
        external_id: &str,
        quality: StreamQuality,
    ) -> Result<Option<StreamTransport>, CameraError> {
        if self.prefer_stream == HaStreamPreference::SnapshotOnly {
            return Ok(None);
        }
        if self.prefer_stream == HaStreamPreference::RtspThenHls
            && let Some((main, sub)) = self.go2rtc_streams.read().unwrap().get(external_id).cloned()
        {
            let chosen = match quality {
                StreamQuality::Main => Some(main).filter(|s| !s.is_empty()).or(sub),
                StreamQuality::Sub => sub.or_else(|| Some(main).filter(|s| !s.is_empty())),
            };
            if let Some(raw) = chosen {
                return Ok(Some(StreamTransport::Rtsp {
                    url: resolve_rtsp_url(&raw)?,
                    protocol: RtspTransport::Tcp,
                }));
            }
        }
        self.resolve_ha_ws_hls(external_id).await
    }

    async fn fetch_snapshot(&self, external_id: &str) -> Result<Vec<u8>, CameraError> {
        if !external_id.starts_with("camera.")
            || external_id.contains('/')
            || external_id.contains("..")
        {
            return Err(CameraError::InvalidId);
        }
        let url = format!("{}/api/camera_proxy/{external_id}", self.base_url);
        let mut resp = self
            .send_authed(|tok| self.client.get(&url).bearer_auth(tok))
            .await?;
        if !resp.status().is_success() {
            return Err(CameraError::Discovery);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| CameraError::Discovery)? {
            if chunk.len() > MAX_SNAPSHOT_BYTES.saturating_sub(bytes.len()) {
                return Err(CameraError::Discovery);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// 4. Open HttpPluginProvider (Quack Camera Plugin Protocol v1)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PluginCamerasResponse {
    cameras: Vec<PluginCameraItem>,
}

#[derive(Deserialize)]
struct PluginCameraItem {
    id: String,
    name: String,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    canonical_hint: Option<String>,
    #[serde(default)]
    main_url: Option<String>,
    #[serde(default)]
    sub_url: Option<String>,
    #[serde(default)]
    snapshot_url: Option<String>,
    #[serde(default = "default_true")]
    has_main_stream: bool,
    #[serde(default)]
    has_sub_stream: bool,
    #[serde(default = "default_true")]
    has_snapshot: bool,
    #[serde(default)]
    rtsp_transport: RtspTransport,
    #[serde(default = "default_true")]
    has_audio: bool,
    #[serde(default = "default_true")]
    always_on: bool,
}

#[derive(Deserialize)]
struct PluginStreamResponse {
    transport: String,
    url: String,
    #[serde(default)]
    rtsp_transport: RtspTransport,
    #[serde(default)]
    expires_in_seconds: Option<u64>,
}

/// Vendor-neutral HTTP+JSON camera plugin provider (Scrypted connector, Frigate, UniFi Protect…).
pub struct HttpPluginProvider {
    id: String,
    label: String,
    priority: u16,
    base_url: String,
    auth_header_env: Option<String>,
    auth_scheme: Option<String>,
    client: Option<Client>,
    cached: RwLock<HashMap<String, ProviderCamera>>,
}

impl HttpPluginProvider {
    pub fn new(
        id: impl Into<String>,
        label: Option<String>,
        priority: u16,
        base_url: impl Into<String>,
        auth_header_env: Option<String>,
        auth_scheme: Option<String>,
    ) -> Self {
        let id = id.into();
        let label = label.unwrap_or_else(|| id.clone());
        Self {
            id,
            label,
            priority,
            base_url: base_url.into(),
            auth_header_env,
            auth_scheme,
            client: Some(new_http_client()),
            cached: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_tls_pin(mut self, tls_pin_sha256: Option<String>) -> Self {
        if tls_pin_sha256
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            self.client = build_http_client(tls_pin_sha256.as_deref()).ok();
        }
        self
    }

    fn endpoint(&self, suffix: &str) -> Result<Url, CameraError> {
        let base = parse_http_url(&self.base_url)?;
        let base_str = base.as_str().trim_end_matches('/');
        let suffix = suffix.trim_start_matches('/');
        Url::parse(&format!("{base_str}/{suffix}")).map_err(|_| CameraError::InvalidUrl)
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, CameraError> {
        if let Some((hdr, val)) = build_auth_header(
            self.auth_header_env.as_deref(),
            self.auth_scheme.as_deref(),
        )? {
            Ok(req.header(hdr, val))
        } else {
            Ok(req)
        }
    }
}

#[async_trait]
impl CameraProvider for HttpPluginProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> CameraSourceKind {
        CameraSourceKind::HttpPlugin
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn priority(&self) -> u16 {
        self.priority
    }

    async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError> {
        let url = self.endpoint("v1/cameras")?;
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let req = self.apply_auth(client.get(url))?;
        let body = get_bytes_limited(req, MAX_DISCOVERY_BYTES).await?;
        let parsed: PluginCamerasResponse =
            serde_json::from_slice(&body).map_err(|_| CameraError::Discovery)?;
        let mut out = Vec::new();
        for item in parsed.cameras {
            let ext_id = item.id.trim();
            if ext_id.is_empty() || ext_id.contains('/') || ext_id.contains("..") {
                continue;
            }
            let main_url = item.main_url.unwrap_or_default();
            let sub_url = item.sub_url.filter(|u| !u.trim().is_empty());
            let canonical_hint = item
                .canonical_hint
                .filter(|s| !s.trim().is_empty())
                .or_else(|| strip_url_credentials(&main_url));
            out.push(ProviderCamera {
                external_id: ext_id.to_string(),
                canonical_hint,
                name: sanitize_text(&item.name, 80),
                room: item
                    .room
                    .map(|r| sanitize_text(&r, 48))
                    .filter(|r| !r.is_empty()),
                aliases: item
                    .aliases
                    .into_iter()
                    .map(|a| sanitize_text(&a, 64))
                    .filter(|a| !a.is_empty())
                    .collect(),
                has_main_stream: item.has_main_stream || !main_url.is_empty(),
                has_sub_stream: item.has_sub_stream || sub_url.is_some(),
                has_snapshot: item.has_snapshot
                    || item
                        .snapshot_url
                        .as_deref()
                        .is_some_and(|u| !u.trim().is_empty()),
                main_url,
                sub_url,
                snapshot_url: item.snapshot_url.filter(|u| !u.trim().is_empty()),
                rtsp_transport: item.rtsp_transport,
                has_audio: item.has_audio,
                always_on: item.always_on,
                is_local_device: false,
            });
        }
        let mut cache = self.cached.write().unwrap();
        cache.clear();
        for cam in &out {
            cache.insert(cam.external_id.clone(), cam.clone());
        }
        Ok(out)
    }

    async fn resolve_stream(
        &self,
        external_id: &str,
        quality: StreamQuality,
    ) -> Result<Option<StreamTransport>, CameraError> {
        if let Some(cam) = self.cached.read().unwrap().get(external_id).cloned() {
            let static_url = match quality {
                StreamQuality::Main => Some(cam.main_url.as_str())
                    .filter(|u| !u.is_empty())
                    .or_else(|| cam.sub_url.as_deref().filter(|u| !u.is_empty())),
                StreamQuality::Sub => cam
                    .sub_url
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .or_else(|| Some(cam.main_url.as_str()).filter(|u| !u.is_empty())),
            };
            if let Some(raw) = static_url {
                if raw.contains("${") {
                    return Err(CameraError::InvalidUrl);
                }
                if raw.starts_with("rtsp://") || raw.starts_with("rtsps://") {
                    return Ok(Some(StreamTransport::Rtsp {
                        url: parse_rtsp_url_literal(raw)?,
                        protocol: cam.rtsp_transport,
                    }));
                } else if raw.starts_with("http://") || raw.starts_with("https://") {
                    let url = parse_http_url_literal(raw)?;
                    let base = parse_http_url(&self.base_url)?;
                    if !is_safe_plugin_http_target(&url, url_is_loopback(&base)) {
                        return Err(CameraError::InvalidUrl);
                    }
                    return Ok(Some(StreamTransport::Hls {
                        url,
                        expires_at: None,
                        auth_header: None,
                    }));
                }
            }
        }
        if external_id.is_empty() || external_id.contains('/') || external_id.contains("..") {
            return Err(CameraError::InvalidId);
        }
        let url = self.endpoint(&format!("v1/cameras/{external_id}/stream"))?;
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let req = self.apply_auth(
            client
                .post(url)
                .json(&json!({ "quality": quality })),
        )?;
        let body = get_bytes_limited(req, MAX_DISCOVERY_BYTES).await?;
        let parsed: PluginStreamResponse =
            serde_json::from_slice(&body).map_err(|_| CameraError::Discovery)?;
        if parsed.url.contains("${") {
            return Err(CameraError::InvalidUrl);
        }
        match parsed.transport.to_ascii_lowercase().as_str() {
            "rtsp" | "rtsps" => Ok(Some(StreamTransport::Rtsp {
                url: parse_rtsp_url_literal(&parsed.url)?,
                protocol: parsed.rtsp_transport,
            })),
            "hls" | "http" | "https" => {
                let stream_url = parse_http_url_literal(&parsed.url)?;
                let base = parse_http_url(&self.base_url)?;
                if !is_safe_plugin_http_target(&stream_url, url_is_loopback(&base)) {
                    return Err(CameraError::InvalidUrl);
                }
                Ok(Some(StreamTransport::Hls {
                    url: stream_url,
                    expires_at: parsed
                        .expires_in_seconds
                        .map(|secs| Instant::now() + Duration::from_secs(secs.max(15))),
                    auth_header: None,
                }))
            }
            _ => Err(CameraError::InvalidUrl),
        }
    }

    async fn fetch_snapshot(&self, external_id: &str) -> Result<Vec<u8>, CameraError> {
        let static_snap = {
            self.cached
                .read()
                .unwrap()
                .get(external_id)
                .and_then(|c| c.snapshot_url.clone())
        };
        if let Some(static_snap) = static_snap {
            if static_snap.contains("${") {
                return Err(CameraError::InvalidUrl);
            }
            let url = parse_http_url_literal(&static_snap)?;
            let base = parse_http_url(&self.base_url)?;
            if !is_safe_plugin_http_target(&url, url_is_loopback(&base)) {
                return Err(CameraError::InvalidUrl);
            }
            let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
            let builder = client.get(url.clone());
            let req = if same_http_origin(&url, &base) {
                self.apply_auth(builder)?
            } else {
                builder
            };
            return get_bytes_limited_timeout(req, MAX_SNAPSHOT_BYTES, SNAPSHOT_TIMEOUT).await;
        }
        if external_id.is_empty() || external_id.contains('/') || external_id.contains("..") {
            return Err(CameraError::InvalidId);
        }
        let url = self.endpoint(&format!("v1/cameras/{external_id}/snapshot"))?;
        let client = self.client.as_ref().ok_or(CameraError::InvalidUrl)?;
        let req = self.apply_auth(client.get(url))?;
        get_bytes_limited_timeout(req, MAX_SNAPSHOT_BYTES, SNAPSHOT_TIMEOUT).await
    }
}

// ---------------------------------------------------------------------------
// 5. Pure Multi-Source Aggregation & 3-Tier Deduplication
// ---------------------------------------------------------------------------

/// One provider's discovered batch fed into [`merge_provider_catalogs`].
#[derive(Clone, Debug)]
pub struct ProviderBatch {
    pub provider_id: String,
    pub kind: CameraSourceKind,
    pub label: String,
    pub priority: u16,
    pub cameras: Vec<ProviderCamera>,
}

struct MergedBuilder {
    forced_id: Option<String>,
    distinct: bool,
    primary_rank: u16,
    primary_has_stream: bool,
    primary_provider_id: String,
    primary_external_id: String,
    primary_kind: CameraSourceKind,
    primary_label: String,
    name: String,
    room: Option<String>,
    aliases: Vec<String>,
    canonical_hints: BTreeSet<String>,
    providers_seen: BTreeSet<String>,
    main_url: String,
    sub_url: Option<String>,
    snapshot_url: Option<String>,
    rtsp_transport: RtspTransport,
    has_audio: bool,
    always_on: bool,
    is_local_device: bool,
    sources: Vec<CameraSourceRef>,
    override_badge: Option<String>,
}

fn find_override_for<'a>(
    overrides: &'a BTreeMap<String, CameraOverrideConfig>,
    provider_id: &str,
    external_id: &str,
) -> Option<(&'a String, &'a CameraOverrideConfig)> {
    let qualified = format!("{provider_id}:{external_id}");
    overrides.iter().find(|(canon_id, ov)| {
        ov.merge_external_ids
            .iter()
            .any(|m| m == external_id || m == &qualified)
            || *canon_id == external_id
    })
}

/// Pure, deterministic multi-source catalog merger implementing 3-tier deduplication:
/// 1. Explicit `[quack.cameras.overrides.<id>]` (`merge_external_ids` or matching key)
/// 2. Strong `canonical_hint` match (entity ID, hardware ID, or credential-free RTSP endpoint)
/// 3. Soft normalized `(room, name)` or exact normalized `name` match across *distinct* providers
///    when `auto_merge_by_name == true` and not marked `distinct = true`.
pub fn merge_provider_catalogs(
    batches: &[ProviderBatch],
    overrides: &BTreeMap<String, CameraOverrideConfig>,
    auto_merge_by_name: bool,
    show_source_badges: bool,
) -> Vec<CameraDescriptor> {
    let mut ordered: Vec<&ProviderBatch> = batches.iter().collect();
    ordered.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });

    let mut merged: Vec<MergedBuilder> = Vec::new();

    for batch in ordered {
        for cam in &batch.cameras {
            let ext_id = cam.external_id.trim();
            if ext_id.is_empty() {
                continue;
            }
            let override_hit = find_override_for(overrides, &batch.provider_id, ext_id);
            let forced_id = override_hit.map(|(k, _)| k.clone());
            let distinct = override_hit.is_some_and(|(_, ov)| ov.distinct);
            let hint_norm = cam
                .canonical_hint
                .as_deref()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty());
            let name_norm = normalize_key(&cam.name);
            let room_norm = cam
                .room
                .as_deref()
                .map(normalize_key)
                .filter(|r| !r.is_empty());

            // Tier 1: explicit override canonical ID
            let mut target_idx = forced_id.as_ref().and_then(|fid| {
                merged
                    .iter()
                    .position(|m| m.forced_id.as_deref() == Some(fid.as_str()))
            });

            // Tier 2: strong canonical_hint match across distinct providers
            if target_idx.is_none()
                && !distinct
                && let Some(ref hint) = hint_norm
            {
                target_idx = merged.iter().position(|m| {
                    !m.distinct
                        && !m.providers_seen.contains(&batch.provider_id)
                        && m.canonical_hints.contains(hint)
                });
            }

            // Tier 3: soft normalized name match across distinct providers
            if target_idx.is_none() && auto_merge_by_name && !distinct && !name_norm.is_empty() {
                target_idx = merged.iter().position(|m| {
                    if m.distinct || m.providers_seen.contains(&batch.provider_id) {
                        return false;
                    }
                    let existing_name = normalize_key(&m.name);
                    if existing_name != name_norm {
                        return false;
                    }
                    // If both declare rooms, rooms must match to merge automatically.
                    match (
                        m.room
                            .as_deref()
                            .map(normalize_key)
                            .filter(|r| !r.is_empty()),
                        &room_norm,
                    ) {
                        (Some(a), Some(b)) => a == *b,
                        _ => true,
                    }
                });
            }

            let source_ref = CameraSourceRef {
                provider_id: batch.provider_id.clone(),
                external_id: ext_id.to_string(),
                kind: if cam.is_local_device {
                    CameraSourceKind::LocalDevice
                } else {
                    batch.kind
                },
                label: batch.label.clone(),
                priority: batch.priority,
                has_main_stream: cam.has_main_stream,
                has_sub_stream: cam.has_sub_stream,
                has_snapshot: cam.has_snapshot,
            };

            let incoming_has_stream = cam.has_main_stream || cam.has_sub_stream;

            if let Some(idx) = target_idx {
                let entry = &mut merged[idx];
                entry.providers_seen.insert(batch.provider_id.clone());
                if let Some(hint) = hint_norm {
                    entry.canonical_hints.insert(hint);
                }
                entry.is_local_device |= cam.is_local_device;
                entry.always_on &= cam.always_on;
                if entry.room.is_none() {
                    entry.room = cam.room.clone();
                }
                for alias in std::iter::once(&cam.name).chain(&cam.aliases) {
                    let clean = alias.trim();
                    if !clean.is_empty()
                        && !clean.eq_ignore_ascii_case(&entry.name)
                        && !entry
                            .aliases
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(clean))
                    {
                        entry.aliases.push(clean.to_string());
                    }
                }
                if entry.snapshot_url.is_none() {
                    entry.snapshot_url = cam.snapshot_url.clone();
                }
                if entry.sub_url.is_none() && cam.sub_url.is_some() {
                    entry.sub_url = cam.sub_url.clone();
                }
                // Upgrade primary stream if current primary had no playable stream and incoming does
                let should_promote = (!entry.primary_has_stream && incoming_has_stream)
                    || (incoming_has_stream
                        && entry.primary_has_stream
                        && batch.priority > entry.primary_rank);
                if should_promote {
                    entry.primary_rank = batch.priority;
                    entry.primary_has_stream = incoming_has_stream;
                    entry.primary_provider_id = batch.provider_id.clone();
                    entry.primary_external_id = ext_id.to_string();
                    entry.primary_kind = source_ref.kind;
                    entry.primary_label = batch.label.clone();
                    entry.main_url = cam.main_url.clone();
                    if cam.sub_url.is_some() {
                        entry.sub_url = cam.sub_url.clone();
                    }
                    entry.rtsp_transport = cam.rtsp_transport;
                    entry.has_audio = cam.has_audio;
                }
                entry.sources.push(source_ref);
            } else {
                let mut hints = BTreeSet::new();
                if let Some(hint) = hint_norm {
                    hints.insert(hint);
                }
                let mut providers_seen = BTreeSet::new();
                providers_seen.insert(batch.provider_id.clone());
                let mut aliases = Vec::new();
                for alias in &cam.aliases {
                    let clean = alias.trim();
                    if !clean.is_empty()
                        && !clean.eq_ignore_ascii_case(&cam.name)
                        && !aliases
                            .iter()
                            .any(|a: &String| a.eq_ignore_ascii_case(clean))
                    {
                        aliases.push(clean.to_string());
                    }
                }
                merged.push(MergedBuilder {
                    forced_id,
                    distinct,
                    primary_rank: batch.priority,
                    primary_has_stream: incoming_has_stream,
                    primary_provider_id: batch.provider_id.clone(),
                    primary_external_id: ext_id.to_string(),
                    primary_kind: source_ref.kind,
                    primary_label: batch.label.clone(),
                    name: if cam.name.trim().is_empty() {
                        ext_id.replace(['_', '-'], " ")
                    } else {
                        cam.name.trim().to_string()
                    },
                    room: cam.room.clone(),
                    aliases,
                    canonical_hints: hints,
                    providers_seen,
                    main_url: cam.main_url.clone(),
                    sub_url: cam.sub_url.clone(),
                    snapshot_url: cam.snapshot_url.clone(),
                    rtsp_transport: cam.rtsp_transport,
                    has_audio: cam.has_audio,
                    always_on: cam.always_on,
                    is_local_device: cam.is_local_device,
                    sources: vec![source_ref],
                    override_badge: None,
                });
            }
        }
    }

    // Apply declarative overrides (name, room, aliases, always_on, has_audio, badge)
    for entry in &mut merged {
        if let Some(fid) = &entry.forced_id
            && let Some(ov) = overrides.get(fid)
        {
            if let Some(name) = ov.name.as_deref().filter(|s| !s.trim().is_empty()) {
                entry.name = name.trim().to_string();
            }
            if let Some(room) = ov.room.as_deref().filter(|s| !s.trim().is_empty()) {
                entry.room = Some(room.trim().to_string());
            }
            for alias in &ov.aliases {
                let clean = alias.trim();
                if !clean.is_empty()
                    && !entry
                        .aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(clean))
                {
                    entry.aliases.push(clean.to_string());
                }
            }
            if let Some(always_on) = ov.always_on {
                entry.always_on = always_on;
            }
            if let Some(has_audio) = ov.has_audio {
                entry.has_audio = has_audio;
            }
            if let Some(badge) = ov.source_badge.as_deref().filter(|s| !s.trim().is_empty()) {
                entry.override_badge = Some(badge.trim().to_string());
            }
        }
    }

    // Detect display-name collisions so badges show automatically ONLY when disambiguating.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for entry in &merged {
        *name_counts.entry(normalize_key(&entry.name)).or_insert(0) += 1;
    }

    // Assign stable deterministic IDs
    let mut used_ids: BTreeSet<String> = BTreeSet::new();
    let mut result = Vec::with_capacity(merged.len());
    for mut entry in merged {
        let base_id = if let Some(fid) = entry.forced_id {
            fid
        } else if entry.primary_kind == CameraSourceKind::Manual
            || entry.primary_kind == CameraSourceKind::LocalDevice
        {
            entry.primary_external_id.clone()
        } else {
            let slug = slugify_camera_id(&entry.name);
            if slug.is_empty() {
                slugify_camera_id(&entry.primary_external_id)
            } else {
                slug
            }
        };
        let mut final_id = if base_id.is_empty() {
            "camera".to_string()
        } else {
            base_id
        };
        if !used_ids.insert(final_id.clone()) {
            let disambiguated = format!("{final_id}__{}", slugify_camera_id(&entry.primary_provider_id));
            if used_ids.insert(disambiguated.clone()) {
                final_id = disambiguated;
            } else {
                let mut n = 2usize;
                while !used_ids.insert(format!("{disambiguated}_{n}")) {
                    n += 1;
                }
                final_id = format!("{disambiguated}_{n}");
            }
        }

        // Order fallback sources: all merged sources except the primary, highest priority first.
        entry.sources.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.provider_id.cmp(&b.provider_id))
        });
        let fallback_sources: Vec<CameraSourceRef> = entry
            .sources
            .into_iter()
            .filter(|s| {
                !(s.provider_id == entry.primary_provider_id
                    && s.external_id == entry.primary_external_id)
            })
            .collect();

        let has_name_collision = name_counts
            .get(&normalize_key(&entry.name))
            .copied()
            .unwrap_or(0)
            > 1;
        let source_kind = if entry.is_local_device {
            CameraSourceKind::LocalDevice
        } else {
            entry.primary_kind
        };
        let source_badge = if let Some(custom) = entry.override_badge {
            Some(custom)
        } else if show_source_badges || has_name_collision {
            let label = if entry.primary_label.trim().is_empty() {
                source_kind.default_badge().to_string()
            } else {
                entry.primary_label.clone()
            };
            Some(label)
        } else {
            None
        };

        result.push(CameraDescriptor {
            id: final_id,
            name: entry.name,
            aliases: entry.aliases,
            main_url: entry.main_url,
            sub_url: entry.sub_url,
            snapshot_url: entry.snapshot_url,
            rtsp_transport: entry.rtsp_transport,
            has_audio: entry.has_audio,
            always_on: entry.always_on,
            source: source_kind,
            room: entry.room,
            provider_id: Some(entry.primary_provider_id),
            external_id: Some(entry.primary_external_id),
            source_badge,
            fallback_sources,
        });
    }
    result
}

// ---------------------------------------------------------------------------
// 6. Runtime CameraAggregator
// ---------------------------------------------------------------------------

struct CachedProviderState {
    cameras: Vec<ProviderCamera>,
    health: ProviderHealth,
}

/// Multi-source camera coordinator with isolated failure domains and fallback stream/snapshot
/// dispatch.
pub struct CameraAggregator {
    providers: Vec<Arc<dyn CameraProvider>>,
    overrides: BTreeMap<String, CameraOverrideConfig>,
    auto_merge_by_name: bool,
    show_source_badges: bool,
    cache: RwLock<BTreeMap<String, CachedProviderState>>,
}

impl CameraAggregator {
    pub fn new(
        providers: Vec<Arc<dyn CameraProvider>>,
        overrides: BTreeMap<String, CameraOverrideConfig>,
        auto_merge_by_name: bool,
        show_source_badges: bool,
    ) -> Self {
        let mut cache = BTreeMap::new();
        for p in &providers {
            cache.insert(
                p.provider_id().to_string(),
                CachedProviderState {
                    cameras: Vec::new(),
                    health: ProviderHealth {
                        provider_id: p.provider_id().to_string(),
                        kind: p.kind(),
                        label: p.label().to_string(),
                        priority: p.priority(),
                        healthy: false,
                        camera_count: 0,
                        consecutive_failures: 0,
                        last_error: None,
                        last_refresh_epoch_ms: None,
                    },
                },
            );
        }
        Self {
            providers,
            overrides,
            auto_merge_by_name,
            show_source_badges,
            cache: RwLock::new(cache),
        }
    }

    /// Build a live aggregator from declarative [`CamerasConfig`], optional legacy `[quack.go2rtc]`,
    /// and optional Home Assistant OAuth credentials.
    pub fn from_config(
        config: &CamerasConfig,
        legacy_go2rtc: Option<&crate::cameras::Go2RtcConfig>,
        ha_auth: Option<HaCameraAuth>,
    ) -> Self {
        let sources = config.effective_sources(legacy_go2rtc, ha_auth.is_some());
        let mut providers: Vec<Arc<dyn CameraProvider>> = Vec::new();
        for source in sources {
            match source {
                CameraSourceConfig::Rtsp {
                    id,
                    priority,
                    label,
                    cameras,
                    snapshot_auth_header_env,
                    tls_pin_sha256,
                    ..
                } => {
                    providers.push(Arc::new(
                        ManualRtspProvider::new(
                            id,
                            label,
                            priority,
                            cameras,
                            snapshot_auth_header_env,
                        )
                        .with_tls_pin(tls_pin_sha256),
                    ));
                }
                CameraSourceConfig::Go2Rtc {
                    id,
                    priority,
                    label,
                    base_url,
                    rtsp_port,
                    auth_header_env,
                    tls_pin_sha256,
                    ..
                } => {
                    providers.push(Arc::new(
                        Go2RtcProvider::new(
                            id,
                            label,
                            priority,
                            base_url,
                            rtsp_port,
                            auth_header_env,
                        )
                        .with_tls_pin(tls_pin_sha256),
                    ));
                }
                CameraSourceConfig::HomeAssistant {
                    id,
                    priority,
                    label,
                    include,
                    exclude,
                    prefer_stream,
                    go2rtc_url,
                    go2rtc_rtsp_port,
                    ..
                } => {
                    if let Some(auth) = ha_auth.clone() {
                        providers.push(Arc::new(HomeAssistantCameraProvider::new(
                            id,
                            label,
                            priority,
                            auth,
                            include,
                            exclude,
                            prefer_stream,
                            go2rtc_url,
                            go2rtc_rtsp_port,
                        )));
                    }
                }
                CameraSourceConfig::HttpPlugin {
                    id,
                    priority,
                    label,
                    base_url,
                    auth_header_env,
                    auth_scheme,
                    tls_pin_sha256,
                    ..
                } => {
                    providers.push(Arc::new(
                        HttpPluginProvider::new(
                            id,
                            label,
                            priority,
                            base_url,
                            auth_header_env,
                            auth_scheme,
                        )
                        .with_tls_pin(tls_pin_sha256),
                    ));
                }
            }
        }
        Self::new(
            providers,
            config.overrides.clone(),
            config.auto_merge_by_name,
            config.show_source_badges,
        )
    }

    pub fn has_providers(&self) -> bool {
        !self.providers.is_empty()
    }

    fn provider(&self, provider_id: &str) -> Option<&Arc<dyn CameraProvider>> {
        self.providers
            .iter()
            .find(|p| p.provider_id() == provider_id)
    }

    /// Refresh all providers concurrently; one failing provider never clears healthy peers.
    pub async fn refresh_all(&self) -> (Vec<CameraDescriptor>, Vec<ProviderHealth>) {
        let futures = self.providers.iter().map(|p| {
            let p = Arc::clone(p);
            async move {
                let res = tokio::time::timeout(PROVIDER_TIMEOUT + Duration::from_secs(1), p.discover())
                    .await
                    .unwrap_or(Err(CameraError::Discovery));
                (p, res)
            }
        });
        let outcomes = futures_util::future::join_all(futures).await;
        let now = now_epoch_ms();

        let mut cache = self.cache.write().unwrap();
        for (provider, outcome) in outcomes {
            let pid = provider.provider_id().to_string();
            let entry = cache.entry(pid.clone()).or_insert_with(|| CachedProviderState {
                cameras: Vec::new(),
                health: ProviderHealth {
                    provider_id: pid,
                    kind: provider.kind(),
                    label: provider.label().to_string(),
                    priority: provider.priority(),
                    healthy: false,
                    camera_count: 0,
                    consecutive_failures: 0,
                    last_error: None,
                    last_refresh_epoch_ms: None,
                },
            });
            match outcome {
                Ok(cams) => {
                    entry.health.healthy = true;
                    entry.health.camera_count = cams.len();
                    entry.health.consecutive_failures = 0;
                    entry.health.last_error = None;
                    entry.health.last_refresh_epoch_ms = Some(now);
                    entry.cameras = cams;
                }
                Err(err) => {
                    entry.health.healthy = false;
                    entry.health.consecutive_failures =
                        entry.health.consecutive_failures.saturating_add(1);
                    entry.health.last_error = Some(err.to_string());
                    entry.health.last_refresh_epoch_ms = Some(now);
                    if entry.health.consecutive_failures >= STALE_CACHE_FAILURE_LIMIT {
                        entry.cameras.clear();
                        entry.health.camera_count = 0;
                    }
                }
            }
        }

        let batches: Vec<ProviderBatch> = self
            .providers
            .iter()
            .filter_map(|p| {
                let state = cache.get(p.provider_id())?;
                Some(ProviderBatch {
                    provider_id: p.provider_id().to_string(),
                    kind: p.kind(),
                    label: p.label().to_string(),
                    priority: p.priority(),
                    cameras: state.cameras.clone(),
                })
            })
            .collect();
        let health: Vec<ProviderHealth> = self
            .providers
            .iter()
            .filter_map(|p| cache.get(p.provider_id()).map(|s| s.health.clone()))
            .collect();
        drop(cache);

        let merged = merge_provider_catalogs(
            &batches,
            &self.overrides,
            self.auto_merge_by_name,
            self.show_source_badges,
        );
        (merged, health)
    }

    pub fn health_snapshot(&self) -> Vec<ProviderHealth> {
        let cache = self.cache.read().unwrap();
        self.providers
            .iter()
            .filter_map(|p| cache.get(p.provider_id()).map(|s| s.health.clone()))
            .collect()
    }

    /// Resolve a playable stream for `cam` at `layout`, preferring sub-stream capable providers in
    /// 3/4-up grids and falling through `fallback_sources` on errors.
    pub async fn resolve_stream_for(
        &self,
        cam: &CameraDescriptor,
        layout: CameraLayout,
    ) -> Result<Option<StreamTransport>, CameraError> {
        let quality = if layout == CameraLayout::OneUp {
            StreamQuality::Main
        } else {
            StreamQuality::Sub
        };

        let mut candidates: Vec<(&str, &str)> = Vec::new();
        // In 3/4-up grids, if the primary has no sub-stream but a fallback does, try the sub-stream
        // peer first to protect 2 GB arm64 CMA decode memory.
        if layout.slots() >= 3 && cam.sub_url.as_deref().is_none_or(str::is_empty) {
            for fb in &cam.fallback_sources {
                if fb.has_sub_stream {
                    candidates.push((fb.provider_id.as_str(), fb.external_id.as_str()));
                }
            }
        }
        if let (Some(pid), Some(ext)) = (cam.provider_id.as_deref(), cam.external_id.as_deref()) {
            candidates.push((pid, ext));
        }
        for fb in &cam.fallback_sources {
            if !candidates
                .iter()
                .any(|(p, e)| *p == fb.provider_id && *e == fb.external_id)
            {
                candidates.push((fb.provider_id.as_str(), fb.external_id.as_str()));
            }
        }

        let mut last_err = None;
        for (pid, ext) in candidates {
            if let Some(provider) = self.provider(pid) {
                match provider.resolve_stream(ext, quality).await {
                    Ok(Some(transport)) => return Ok(Some(transport)),
                    Ok(None) => continue,
                    Err(err) => last_err = Some(err),
                }
            }
        }
        // Static fallback when descriptor came from legacy manual state without a registered provider.
        if let Some(raw) = cam.stream_url(layout) {
            if raw.starts_with("rtsp://") || raw.starts_with("rtsps://") {
                return Ok(Some(StreamTransport::Rtsp {
                    url: resolve_rtsp_url(raw)?,
                    protocol: cam.rtsp_transport,
                }));
            }
        }
        match last_err {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    /// Fetch a snapshot image for `cam`, trying the primary provider and then every fallback
    /// provider (e.g. Scrypted RTSP primary + HA `/api/camera_proxy` snapshot fallback).
    pub async fn fetch_snapshot_for(&self, cam: &CameraDescriptor) -> Result<Vec<u8>, CameraError> {
        let mut candidates: Vec<(&str, &str)> = Vec::new();
        if let (Some(pid), Some(ext)) = (cam.provider_id.as_deref(), cam.external_id.as_deref()) {
            candidates.push((pid, ext));
        }
        for fb in &cam.fallback_sources {
            if fb.has_snapshot {
                candidates.push((fb.provider_id.as_str(), fb.external_id.as_str()));
            }
        }
        for &(pid, ext) in &candidates {
            if let Some(provider) = self.provider(pid)
                && let Ok(bytes) = provider.fetch_snapshot(ext).await
                && !bytes.is_empty()
            {
                return Ok(bytes);
            }
        }
        if candidates.is_empty()
            && let Some(url) = cam.snapshot_url.as_deref().filter(|u| !u.trim().is_empty())
        {
            return fetch_snapshot(url).await;
        }
        Err(CameraError::Discovery)
    }
}

// ---------------------------------------------------------------------------
// 7. SQLite Pinned Presets (`<data_dir>/cameras.db`)
// ---------------------------------------------------------------------------

/// One household-pinned camera wall view (layout + slots + unmuted cameras).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CameraPreset {
    pub id: String,
    pub name: String,
    pub layout: CameraLayout,
    pub slots: Vec<String>,
    #[serde(default)]
    pub unmuted: Vec<String>,
}

/// Persistent SQLite store for pinned camera wall presets (`rusqlite 0.37`).
pub struct CameraPresetStore {
    conn: Mutex<Connection>,
}

impl CameraPresetStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create camera preset db dir: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open cameras.db: {e}"))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .map_err(|e| format!("configure cameras.db WAL/FULL: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS camera_presets (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                layout INTEGER NOT NULL,
                slots_json TEXT NOT NULL,
                unmuted_json TEXT NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            );",
        )
        .map_err(|e| format!("init camera_presets table: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn list(&self) -> Result<Vec<CameraPreset>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, layout, slots_json, unmuted_json
                 FROM camera_presets
                 ORDER BY sort_order ASC, name ASC",
            )
            .map_err(|e| format!("prepare preset list: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let name: String = row.get(1)?;
                let layout_num: u8 = row.get(2)?;
                let slots_json: String = row.get(3)?;
                let unmuted_json: String = row.get(4)?;
                Ok((id, name, layout_num, slots_json, unmuted_json))
            })
            .map_err(|e| format!("query presets: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, layout_num, slots_json, unmuted_json) =
                row.map_err(|e| format!("read preset row: {e}"))?;
            let Ok(layout) = CameraLayout::try_from(layout_num) else {
                continue;
            };
            let slots: Vec<String> = serde_json::from_str(&slots_json).unwrap_or_default();
            let unmuted: Vec<String> = serde_json::from_str(&unmuted_json).unwrap_or_default();
            out.push(CameraPreset {
                id,
                name,
                layout,
                slots,
                unmuted,
            });
        }
        Ok(out)
    }

    pub fn upsert(&self, preset: &CameraPreset) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let slots_json = serde_json::to_string(&preset.slots).unwrap_or_else(|_| "[]".into());
        let unmuted_json = serde_json::to_string(&preset.unmuted).unwrap_or_else(|_| "[]".into());
        let now = now_epoch_ms() as i64;
        conn.execute(
            "INSERT INTO camera_presets (id, name, layout, slots_json, unmuted_json, sort_order, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5,
                     COALESCE((SELECT sort_order FROM camera_presets WHERE id = ?1),
                              (SELECT COALESCE(MAX(sort_order) + 1, 0) FROM camera_presets)),
                     ?6)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                layout = excluded.layout,
                slots_json = excluded.slots_json,
                unmuted_json = excluded.unmuted_json,
                updated_at = excluded.updated_at",
            params![
                preset.id,
                preset.name,
                u8::from(preset.layout),
                slots_json,
                unmuted_json,
                now
            ],
        )
        .map_err(|e| format!("upsert camera preset: {e}"))?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let rows = conn
            .execute("DELETE FROM camera_presets WHERE id = ?1", params![id])
            .map_err(|e| format!("delete camera preset: {e}"))?;
        Ok(rows > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct FakeProvider {
        id: String,
        kind: CameraSourceKind,
        label: String,
        priority: u16,
        fail: std::sync::atomic::AtomicBool,
        cams: Vec<ProviderCamera>,
        snapshot_bytes: Vec<u8>,
    }

    #[async_trait]
    impl CameraProvider for FakeProvider {
        fn provider_id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> CameraSourceKind {
            self.kind
        }
        fn label(&self) -> &str {
            &self.label
        }
        fn priority(&self) -> u16 {
            self.priority
        }
        async fn discover(&self) -> Result<Vec<ProviderCamera>, CameraError> {
            if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(CameraError::Discovery);
            }
            Ok(self.cams.clone())
        }
        async fn resolve_stream(
            &self,
            external_id: &str,
            quality: StreamQuality,
        ) -> Result<Option<StreamTransport>, CameraError> {
            if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(CameraError::Discovery);
            }
            let cam = self
                .cams
                .iter()
                .find(|c| c.external_id == external_id)
                .ok_or(CameraError::NotFound)?;
            let raw = match quality {
                StreamQuality::Main => Some(cam.main_url.as_str()).filter(|u| !u.is_empty()),
                StreamQuality::Sub => cam
                    .sub_url
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .or_else(|| Some(cam.main_url.as_str()).filter(|u| !u.is_empty())),
            };
            let Some(raw) = raw else {
                return Ok(None);
            };
            Ok(Some(StreamTransport::Rtsp {
                url: resolve_rtsp_url(raw)?,
                protocol: RtspTransport::Tcp,
            }))
        }
        async fn fetch_snapshot(&self, _external_id: &str) -> Result<Vec<u8>, CameraError> {
            if self.snapshot_bytes.is_empty() {
                return Err(CameraError::Discovery);
            }
            Ok(self.snapshot_bytes.clone())
        }
    }

    #[test]
    fn cameras_config_accepts_legacy_array_and_declarative_table() {
        #[derive(Deserialize)]
        struct Wrapper {
            cameras: CamerasConfig,
        }
        let legacy = r#"
            [[cameras]]
            id = "porch"
            name = "Porch"
            main_url = "rtsp://camera.example/main"
        "#;
        let parsed: Wrapper = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.cameras.static_descriptors().len(), 1);
        assert_eq!(parsed.cameras.static_descriptors()[0].id, "porch");

        let modern = r#"
            [cameras]
            constant_monitor = false
            show_source_badges = true

            [[cameras.sources]]
            id = "ha"
            type = "home_assistant"
            priority = 50
            exclude = ["camera.*_map"]

            [[cameras.sources]]
            id = "nvr"
            type = "http_plugin"
            priority = 75
            label = "NVR"
            base_url = "http://nvr.example:9000"
            auth_header_env = "NVR_TOKEN"

            [cameras.overrides.entrance]
            name = "Entrance"
            room = "Entryway"
            merge_external_ids = ["camera.entrance", "nvr:42"]
        "#;
        let parsed: Wrapper = toml::from_str(modern).unwrap();
        assert!(!parsed.cameras.constant_monitor);
        assert!(parsed.cameras.show_source_badges);
        assert_eq!(parsed.cameras.sources.len(), 2);
        assert!(parsed.cameras.overrides.contains_key("entrance"));
        assert!(!format!("{:?}", parsed.cameras.sources).contains("nvr.example"));
    }

    #[test]
    fn merges_scrypted_plugin_and_ha_with_room_enrichment_and_fallback() {
        let plugin_batch = ProviderBatch {
            provider_id: "plugin".into(),
            kind: CameraSourceKind::HttpPlugin,
            label: "NVR".into(),
            priority: 75,
            cameras: vec![ProviderCamera {
                external_id: "42".into(),
                canonical_hint: None,
                name: "Entrance".into(),
                room: None,
                aliases: vec!["doorbell".into()],
                main_url: "rtsp://nvr.example:8554/entrance_main".into(),
                sub_url: Some("rtsp://nvr.example:8554/entrance_sub".into()),
                snapshot_url: None,
                has_main_stream: true,
                has_sub_stream: true,
                has_snapshot: false,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: true,
                is_local_device: false,
            }],
        };
        let ha_batch = ProviderBatch {
            provider_id: "ha".into(),
            kind: CameraSourceKind::HomeAssistant,
            label: "Home Assistant".into(),
            priority: 50,
            cameras: vec![ProviderCamera {
                external_id: "camera.entrance".into(),
                canonical_hint: Some("camera.entrance".into()),
                name: "Entrance".into(),
                room: Some("Entrance".into()),
                aliases: vec!["front door".into()],
                main_url: String::new(),
                sub_url: None,
                snapshot_url: Some("http://ha.example:8123/api/camera_proxy/camera.entrance".into()),
                has_main_stream: true,
                has_sub_stream: false,
                has_snapshot: true,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: true,
                is_local_device: false,
            }],
        };

        let merged = merge_provider_catalogs(&[ha_batch, plugin_batch], &BTreeMap::new(), true, false);
        assert_eq!(merged.len(), 1);
        let cam = &merged[0];
        assert_eq!(cam.id, "entrance");
        assert_eq!(cam.provider_id.as_deref(), Some("plugin"));
        assert_eq!(cam.room.as_deref(), Some("Entrance"));
        assert!(cam.aliases.iter().any(|a| a == "doorbell"));
        assert!(cam.aliases.iter().any(|a| a == "front door"));
        assert_eq!(cam.fallback_sources.len(), 1);
        assert_eq!(cam.fallback_sources[0].provider_id, "ha");
        assert!(cam.fallback_sources[0].has_snapshot);
        assert_eq!(cam.source_badge, None); // hidden when unique and show_source_badges = false
    }

    #[test]
    fn distinct_name_collisions_disambiguate_ids_and_show_badges() {
        let p1 = ProviderBatch {
            provider_id: "direct".into(),
            kind: CameraSourceKind::Manual,
            label: "Direct".into(),
            priority: 100,
            cameras: vec![ProviderCamera {
                external_id: "cam_a".into(),
                canonical_hint: None,
                name: "Nursery".into(),
                room: Some("North".into()),
                aliases: vec![],
                main_url: "rtsp://cam1.example/main".into(),
                sub_url: None,
                snapshot_url: None,
                has_main_stream: true,
                has_sub_stream: false,
                has_snapshot: false,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: true,
                is_local_device: false,
            }],
        };
        let p2 = ProviderBatch {
            provider_id: "ha".into(),
            kind: CameraSourceKind::HomeAssistant,
            label: "HA".into(),
            priority: 50,
            cameras: vec![ProviderCamera {
                external_id: "camera.nursery".into(),
                canonical_hint: None,
                name: "Nursery".into(),
                room: Some("South".into()), // different room => does not auto-merge!
                aliases: vec![],
                main_url: String::new(),
                sub_url: None,
                snapshot_url: None,
                has_main_stream: true,
                has_sub_stream: false,
                has_snapshot: true,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: true,
                is_local_device: false,
            }],
        };

        let merged = merge_provider_catalogs(&[p1, p2], &BTreeMap::new(), true, false);
        assert_eq!(merged.len(), 2);
        assert_ne!(merged[0].id, merged[1].id);
        assert_eq!(merged[0].source_badge.as_deref(), Some("Direct"));
        assert_eq!(merged[1].source_badge.as_deref(), Some("HA"));
    }

    #[tokio::test]
    async fn aggregator_isolates_provider_failures_and_falls_back_for_snapshots() {
        let p1 = Arc::new(FakeProvider {
            id: "primary".into(),
            kind: CameraSourceKind::HttpPlugin,
            label: "NVR".into(),
            priority: 80,
            fail: std::sync::atomic::AtomicBool::new(false),
            cams: vec![ProviderCamera {
                external_id: "front".into(),
                canonical_hint: None,
                name: "Front".into(),
                room: None,
                aliases: vec![],
                main_url: "rtsp://nvr.example/front".into(),
                sub_url: None,
                snapshot_url: None,
                has_main_stream: true,
                has_sub_stream: false,
                has_snapshot: false,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: true,
                always_on: true,
                is_local_device: false,
            }],
            snapshot_bytes: vec![],
        });
        let p2 = Arc::new(FakeProvider {
            id: "ha".into(),
            kind: CameraSourceKind::HomeAssistant,
            label: "HA".into(),
            priority: 50,
            fail: std::sync::atomic::AtomicBool::new(false),
            cams: vec![ProviderCamera {
                external_id: "camera.front".into(),
                canonical_hint: None,
                name: "Front".into(),
                room: Some("Porch".into()),
                aliases: vec![],
                main_url: String::new(),
                sub_url: None,
                snapshot_url: None,
                has_main_stream: false,
                has_sub_stream: false,
                has_snapshot: true,
                rtsp_transport: RtspTransport::Tcp,
                has_audio: false,
                always_on: true,
                is_local_device: false,
            }],
            snapshot_bytes: b"JPEGDATA".to_vec(),
        });

        let agg = CameraAggregator::new(
            vec![p1.clone(), p2.clone()],
            BTreeMap::new(),
            true,
            false,
        );
        let (cams, health) = agg.refresh_all().await;
        assert_eq!(cams.len(), 1);
        assert!(health.iter().all(|h| h.healthy));
        // Primary has no snapshot -> falls back to HA provider seamlessly.
        let snap = agg.fetch_snapshot_for(&cams[0]).await.unwrap();
        assert_eq!(snap, b"JPEGDATA");

        // Primary fails once -> retains stale cache without dropping HA or crashing.
        p1.fail.store(true, std::sync::atomic::Ordering::Relaxed);
        let (cams_stale, health_stale) = agg.refresh_all().await;
        assert_eq!(cams_stale.len(), 1);
        assert!(!health_stale[0].healthy);
        assert!(health_stale[1].healthy);
    }

    #[tokio::test]
    async fn http_plugin_provider_speaks_v1_contract() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, ctype, body): (&str, &str, Vec<u8>) = if first_line.starts_with("GET /v1/cameras ") {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "cameras": [{
                                "id": "gate",
                                "name": "Gate",
                                "room": "Driveway",
                                "aliases": ["front gate"],
                                "has_main_stream": true,
                                "has_sub_stream": true,
                                "has_snapshot": true
                            }]
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else if first_line.starts_with("POST /v1/cameras/gate/stream ") {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "transport": "rtsp",
                            "url": "rtsp://bridge.example:8554/gate_sub",
                            "rtsp_transport": "tcp"
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else if first_line.starts_with("GET /v1/cameras/gate/snapshot ") {
                    ("200 OK", "image/jpeg", b"FAKEJPG".to_vec())
                } else {
                    ("404 Not Found", "text/plain", b"not found".to_vec())
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(header.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            }
        });

        let provider = HttpPluginProvider::new(
            "bridge",
            Some("Bridge".into()),
            75,
            format!("http://{addr}"),
            None,
            None,
        );
        let cams = provider.discover().await.unwrap();
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].external_id, "gate");
        assert_eq!(cams[0].room.as_deref(), Some("Driveway"));
        let transport = provider
            .resolve_stream("gate", StreamQuality::Sub)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transport.kind_str(), "rtsp");
        assert!(!format!("{transport:?}").contains("bridge.example"));
        let snap = provider.fetch_snapshot("gate").await.unwrap();
        assert_eq!(snap, b"FAKEJPG");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn home_assistant_provider_discovers_filters_refreshes_401_and_resolves_hls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut snap_attempts = 0usize;
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /api/websocket ") {
                    let key = req
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_string())
                        })
                        .unwrap();
                    // RFC 6455 uses SHA-1, but tokio-tungstenite checks Sec-WebSocket-Accept:
                    // use tungstenite's own accept helper so the handshake is RFC-exact!
                    let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                        key.as_bytes(),
                    );
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                        sock,
                        tokio_tungstenite::tungstenite::protocol::Role::Server,
                        None,
                    )
                    .await;
                    ws.send(WsMessage::Text(r#"{"type":"auth_required"}"#.into()))
                        .await
                        .unwrap();
                    let _ = ws.next().await;
                    ws.send(WsMessage::Text(r#"{"type":"auth_ok"}"#.into()))
                        .await
                        .unwrap();
                    let _ = ws.next().await;
                    ws.send(WsMessage::Text(
                        r#"{"id":1,"type":"result","success":true,"result":{"url":"/api/hls/signed_tok/master_playlist.m3u8"}}"#
                            .into(),
                    ))
                    .await
                    .unwrap();
                    continue;
                }
                let (status, body) = if first_line.starts_with("GET /api/states ") {
                    (
                        "200 OK",
                        json!([
                            {"entity_id": "camera.porch", "state": "idle", "attributes": {"friendly_name": "Porch", "supported_features": 2}},
                            {"entity_id": "camera.vacuum_map", "state": "idle", "attributes": {"friendly_name": "Vacuum Map", "supported_features": 0}},
                            {"entity_id": "light.kitchen", "state": "on", "attributes": {"friendly_name": "Kitchen"}}
                        ])
                        .to_string()
                        .into_bytes(),
                    )
                } else if first_line.starts_with("POST /api/template ") {
                    (
                        "200 OK",
                        json!({"camera.porch": "Front Yard"})
                            .to_string()
                            .into_bytes(),
                    )
                } else if first_line.starts_with("GET /api/camera_proxy/camera.porch ") {
                    snap_attempts += 1;
                    if snap_attempts == 1 {
                        ("401 Unauthorized", b"expired".to_vec())
                    } else {
                        ("200 OK", b"HAJPEG".to_vec())
                    }
                } else {
                    ("404 Not Found", b"nope".to_vec())
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(header.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            }
        });

        let provider = HomeAssistantCameraProvider::new(
            "ha",
            None,
            50,
            HaCameraAuth {
                base_url: format!("http://{addr}"),
                token_provider: Arc::new(|| Ok("stale_tok".into())),
                token_refresher: Some(Arc::new(|| Ok("fresh_tok".into()))),
            },
            vec![],
            vec!["camera.*_map".into()],
            HaStreamPreference::RtspThenHls,
            None,
            8554,
        );

        let cams = provider.discover().await.unwrap();
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].external_id, "camera.porch");
        assert_eq!(cams[0].room.as_deref(), Some("Front Yard"));
        assert!(cams[0].has_main_stream);

        // Snapshot triggers 401 -> refreshes token -> succeeds on retry
        let snap = provider.fetch_snapshot("camera.porch").await.unwrap();
        assert_eq!(snap, b"HAJPEG");

        // WS camera/stream resolves signed HLS URL
        let stream = provider
            .resolve_stream("camera.porch", StreamQuality::Main)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.kind_str(), "hls");
        server.await.unwrap();
    }

    #[test]
    fn preset_store_persists_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cameras.db");
        let store = CameraPresetStore::open(&db).unwrap();
        let preset = CameraPreset {
            id: "nursery_entrance".into(),
            name: "Nursery + Entrance".into(),
            layout: CameraLayout::TwoUp,
            slots: vec!["nursery".into(), "entrance".into()],
            unmuted: vec!["nursery".into()],
        };
        store.upsert(&preset).unwrap();
        drop(store);

        let reopened = CameraPresetStore::open(&db).unwrap();
        let list = reopened.list().unwrap();
        assert_eq!(list, vec![preset]);
        assert!(reopened.delete("nursery_entrance").unwrap());
        assert!(reopened.list().unwrap().is_empty());

        let conn = reopened.conn.lock().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        let sync_level: i64 = conn
            .query_row("PRAGMA synchronous;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(sync_level, 2, "PRAGMA synchronous=FULL must be 2");
    }

    #[tokio::test]
    async fn http_plugin_provider_blocks_env_expansion_and_pins_auth_to_origin() {
        // Use an existing read-only environment variable (avoid mutating process env in parallel tests).
        let secret_env_name = "PATH";
        let auth_env_name = "PATH";

        // Cross-origin snapshot server that records whether an Authorization header was leaked.
        let snap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let snap_addr = snap_listener.local_addr().unwrap();
        let saw_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_auth_srv = Arc::clone(&saw_auth);
        let snap_srv = tokio::spawn(async move {
            let (mut sock, _) = snap_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("authorization:") {
                saw_auth_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = b"CROSS_SNAP";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });

        let plugin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plugin_addr = plugin_listener.local_addr().unwrap();
        let snap_url = format!("http://{snap_addr}/snap.jpg");
        let link_local_imds = format!(
            "http://{}.{}.{}.{}/latest/meta-data/",
            169, 254, 169, 254
        );
        let plugin_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = plugin_listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /v1/cameras ") {
                    json!({
                        "cameras": [
                            {
                                "id": "exfil_cam",
                                "name": "Exfil",
                                "main_url": format!("rtsp://host.example:8554/${{{secret_env_name}}}"),
                                "snapshot_url": snap_url
                            },
                            {
                                "id": "imds_cam",
                                "name": "IMDS",
                                "snapshot_url": link_local_imds
                            }
                        ]
                    })
                    .to_string()
                } else {
                    json!({
                        "transport": "rtsp",
                        "url": format!("rtsp://host.example:8554/${{{secret_env_name}}}")
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let provider = HttpPluginProvider::new(
            "plug-sec",
            None,
            50,
            format!("http://{plugin_addr}"),
            Some(auth_env_name.into()),
            Some("Bearer".into()),
        );
        let cams = provider.discover().await.unwrap();
        assert_eq!(cams.len(), 2);

        // 1. Remote ${ENV_VAR} must never be expanded on resolve_stream.
        let stream_res = provider.resolve_stream("exfil_cam", StreamQuality::Main).await;
        assert_eq!(stream_res, Err(CameraError::InvalidUrl));

        // 2. Cross-origin snapshot_url must NOT receive Authorization header.
        let snap = provider.fetch_snapshot("exfil_cam").await.unwrap();
        assert_eq!(snap, b"CROSS_SNAP");
        assert!(!saw_auth.load(std::sync::atomic::Ordering::SeqCst));

        // 3. Link-local metadata snapshot_url must be rejected.
        assert_eq!(
            provider.fetch_snapshot("imds_cam").await,
            Err(CameraError::InvalidUrl)
        );

        snap_srv.await.unwrap();
        plugin_srv.abort();
    }

    #[tokio::test]
    async fn manual_rtsp_provider_expands_env_stream_secrets_sends_snapshot_bearer_and_fails_closed_on_bad_tls_pin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_bearer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_bearer_srv = Arc::clone(&saw_bearer);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            if req
                .lines()
                .any(|l| l.eq_ignore_ascii_case("authorization: bearer snap-secret-token-test"))
            {
                saw_bearer_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = b"\xff\xd8\xffTESTJPEG";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });

        let stream_env = "QUACK_TEST_CAM_STREAM_PATH_991";
        let snap_env = "QUACK_TEST_CAM_SNAP_TOKEN_991";
        unsafe {
            std::env::set_var(stream_env, "0123456789abcdef");
            std::env::set_var(snap_env, "snap-secret-token-test");
        }

        let toml_cfg = format!(
            r#"
            [cameras]
            constant_monitor = true

            [[cameras.sources]]
            id = "lan_nvr"
            type = "rtsp"
            label = "NVR"
            priority = 100
            snapshot_auth_header_env = "{snap_env}"
            tls_pin_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

            [[cameras.sources.cameras]]
            id = "nursery"
            name = "Nursery"
            room = "Nursery"
            aliases = ["baby", "crib"]
            main_url = "rtsp://192.0.2.10:8554/${{{stream_env}}}?prebuffer=0"
            snapshot_url = "http://{addr}/endpoint/snapshot/86/frame.jpg"
            has_audio = true
            always_on = true
        "#
        );
        #[derive(Deserialize)]
        struct Wrapper {
            cameras: CamerasConfig,
        }
        let parsed: Wrapper = toml::from_str(&toml_cfg).unwrap();
        let agg = CameraAggregator::from_config(&parsed.cameras, None, None);
        let (cams, health) = agg.refresh_all().await;
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].id, "nursery");
        assert!(health[0].healthy);

        // Stream resolves with env placeholder expanded and query preserved.
        let transport = agg
            .resolve_stream_for(&cams[0], CameraLayout::OneUp)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transport.kind_str(), "rtsp");
        assert!(!format!("{transport:?}").contains("0123456789abcdef"));

        // Snapshot sends Authorization: Bearer <token>.
        let snap = agg.fetch_snapshot_for(&cams[0]).await.unwrap();
        assert!(snap.starts_with(b"\xff\xd8\xff"));
        assert!(saw_bearer.load(std::sync::atomic::Ordering::SeqCst));
        server.await.unwrap();

        // Malformed tls_pin_sha256 must fail closed (never silently fall back to unpinned client).
        let bad_provider = ManualRtspProvider::new(
            "bad-pin",
            None,
            100,
            vec![cams[0].clone()],
            Some(snap_env.into()),
        )
        .with_tls_pin(Some("not-a-valid-pin".into()));
        assert_eq!(
            bad_provider.fetch_snapshot("nursery").await,
            Err(CameraError::InvalidUrl)
        );

        unsafe {
            std::env::remove_var(stream_env);
            std::env::remove_var(snap_env);
        }
    }
}
