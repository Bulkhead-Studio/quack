// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust Google Cast v2 Satellite Display controller (`:8009` TLS + CastMessage protobuf).
//!
//! Turns a stock locked Google Nest Hub (or other Cast touch display) on the local LAN into a
//! synchronized Quack Bento satellite display without bootloader unlocks, cloud accounts, or
//! Python runtimes on device:
//! - Zero-dependency CastV2 protobuf wire codec with hard `256 KiB` frame bounds.
//! - LAN-only SSRF perimeter guard (rejects public routable IPs) + SHA-256 leaf cert pinning.
//! - Fail-closed `0 dB` audio safety (`RequireAlreadyMuted` default during quiet hours `20:00–09:00`,
//!   and verified `MuteBeforeCast` confirmation before launching during daytime).
//! - Patient watchdog state machine that yields to active user media/Assistant sessions and
//!   restores Quack `/display` only when the Hub returns to idle `Backdrop`.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Timelike;
use reqwest::Url;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::{info, warn};

use crate::security::{HttpSchemePolicy, SsrfPolicy, constant_time_eq, is_blocked_ip, sha256_hex};
use crate::voice::ensure_rustls_crypto_provider;

/// Default Google Cast v2 TLS port.
pub const DEFAULT_CAST_PORT: u16 = 8009;
/// Public DashCast receiver App ID (supports top-level `force: true` redirect to local LAN HTTP).
pub const APP_ID_DASHCAST: &str = "84912283";
/// Google Nest Hub idle ambient/photo Backdrop App ID.
pub const APP_ID_BACKDROP: &str = "E8C28D3C";
/// Default Cast sender/receiver endpoints.
pub const CAST_SENDER_ID: &str = "sender-0";
pub const CAST_RECEIVER_ID: &str = "receiver-0";

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_DASHCAST: &str = "urn:x-cast:com.madmod.dashcast";

/// Hard per-frame cap (`256 KiB`) preventing OOM from malformed length prefixes.
pub const MAX_CAST_FRAME_BYTES: usize = 256 * 1024;
/// Default I/O timeout for Cast v2 RPC exchanges.
pub const DEFAULT_CAST_IO_TIMEOUT: Duration = Duration::from_secs(6);
/// Default quiet-hours start (20:00 local).
pub const QUIET_HOURS_START: u32 = 20;
/// Default quiet-hours end (09:00 local).
pub const QUIET_HOURS_END: u32 = 9;
/// Minimum grace window after launching DashCast before considering it stale.
pub const DEFAULT_LAUNCH_GRACE_SECS: u64 = 45;

#[derive(Debug, thiserror::Error)]
pub enum CastError {
    #[error("invalid host '{0}': {1}")]
    InvalidHost(String, String),
    #[error("cast host {0} is outside allowed private LAN / loopback scope")]
    NonLanHostBlocked(IpAddr),
    #[error("invalid certificate SHA-256 pin '{0}' (expected 64 hex chars)")]
    InvalidCertPin(String),
    #[error("unpinned Cast TLS connection blocked (provide --pin-sha256 or explicit TOFU opt-in)")]
    UnpinnedTlsBlocked,
    #[error("cast I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cast TLS handshake failed: {0}")]
    Tls(String),
    #[error("cast protobuf codec error: {0}")]
    Codec(String),
    #[error("cast JSON payload error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cast operation timed out after {0}ms")]
    Timeout(u128),
    #[error("cast audio safety blocked launch: {0}")]
    AudioSafetyBlocked(String),
    #[error("cast mute-before-cast was not confirmed by device within timeout")]
    MuteUnconfirmed,
    #[error("invalid display URL '{0}': {1}")]
    InvalidUrl(String, String),
    #[error("cast receiver did not report session/transport for app '{0}'")]
    LaunchNotConfirmed(String),
}

/// Audio-safety gate governing whether a Cast launch is permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SilentLaunchMode {
    /// Strictest 0 dB gate: never modifies volume and refuses to launch unless device already
    /// reports `volume_muted == true` and `volume_level <= 0.001`.
    RequireAlreadyMuted,
    /// Daytime mute-before-cast guard: mutes via `SET_VOLUME`, waits for confirmed
    /// `volume_muted == true`, launches, then restores previous mute state.
    MuteBeforeCast,
    /// Explicit daytime-only opt-in allowing launch without muting (still blocked during quiet
    /// hours `20:00–09:00`).
    AllowAudibleDaytime,
}

impl SilentLaunchMode {
    pub fn parse_cli(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "require-muted" | "require-already-muted" | "0db" => Some(Self::RequireAlreadyMuted),
            "mute-before-cast" | "mute" => Some(Self::MuteBeforeCast),
            "allow-audible" | "allow-audible-daytime" => Some(Self::AllowAudibleDaytime),
            _ => None,
        }
    }
}

/// Configuration for connecting to a LAN Cast satellite display.
#[derive(Debug, Clone)]
pub struct CastSatelliteConfig {
    pub host: IpAddr,
    pub port: u16,
    /// Optional 64-hex-char SHA-256 pin of the Cast device's leaf DER certificate.
    pub expected_cert_sha256: Option<String>,
    /// Explicit opt-in for unpinned TOFU discovery (default `false`: fail-closed without pin).
    pub allow_unpinned_tls: bool,
    pub io_timeout: Duration,
    /// Allow RFC 5737 documentation IPs (`192.0.2.0/24`, etc.) in tests only.
    pub allow_rfc5737_test_net: bool,
}

impl CastSatelliteConfig {
    pub fn new(host: IpAddr) -> Self {
        Self {
            host,
            port: DEFAULT_CAST_PORT,
            expected_cert_sha256: None,
            allow_unpinned_tls: false,
            io_timeout: DEFAULT_CAST_IO_TIMEOUT,
            allow_rfc5737_test_net: false,
        }
    }

    pub fn validate(&self) -> Result<Option<[u8; 32]>, CastError> {
        validate_lan_cast_ip(self.host, self.allow_rfc5737_test_net)?;
        match &self.expected_cert_sha256 {
            Some(pin) => Ok(Some(parse_sha256_hex(pin)?)),
            None if self.allow_unpinned_tls => Ok(None),
            None => Err(CastError::UnpinnedTlsBlocked),
        }
    }
}

/// Running application entry parsed from `RECEIVER_STATUS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastApplication {
    pub app_id: String,
    pub display_name: String,
    pub session_id: String,
    pub transport_id: String,
    pub is_idle_screen: bool,
    pub status_text: String,
    pub namespaces: Vec<String>,
}

/// Snapshot of a Cast device's receiver status and leaf certificate fingerprint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CastStatusSnapshot {
    pub applications: Vec<CastApplication>,
    pub volume_level: f64,
    pub volume_muted: bool,
    pub peer_cert_sha256: String,
}

impl CastStatusSnapshot {
    pub fn primary_app(&self) -> Option<&CastApplication> {
        self.applications.first()
    }

    pub fn is_already_silent(&self) -> bool {
        self.volume_muted && self.volume_level <= 0.001
    }

    pub fn is_idle_or_backdrop(&self) -> bool {
        match self.primary_app() {
            None => true,
            Some(app) => app.is_idle_screen || app.app_id == APP_ID_BACKDROP,
        }
    }
}

/// Outcome of a single watchdog evaluation tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WatchdogAction {
    NoopShowing,
    NoopLoadingGrace,
    YieldToActiveApp { active_app: String },
    LaunchTarget,
}

/// Returns true when local hour falls inside quiet hours (`20:00..09:00`).
pub fn is_quiet_hour(local_hour: u32) -> bool {
    local_hour >= QUIET_HOURS_START || local_hour < QUIET_HOURS_END
}

/// Strips query string and fragment from a URL before logging or returning it in errors.
pub fn redact_url_for_log(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Err(_) => url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect(),
    }
}

/// Validates that a DashCast display URL uses `http://` or `https://` with zero whitespace/control
/// chars, valid LAN/local authority, no userinfo, and no cloud-metadata targets.
pub fn validate_display_url(url: &str) -> Result<(), CastError> {
    if url.is_empty() || url.len() > 2048 {
        return Err(CastError::InvalidUrl(
            redact_url_for_log(url),
            "URL must be 1..=2048 bytes".into(),
        ));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'\\') {
        return Err(CastError::InvalidUrl(
            redact_url_for_log(url),
            "URL must not contain whitespace, control characters, or backslashes".into(),
        ));
    }
    let parsed = Url::parse(url).map_err(|e| {
        CastError::InvalidUrl(redact_url_for_log(url), format!("malformed URL: {e}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CastError::InvalidUrl(
            redact_url_for_log(url),
            "scheme must be http:// or https://".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CastError::InvalidUrl(
            redact_url_for_log(url),
            "URL must not contain userinfo".into(),
        ));
    }
    let Some(raw_host) = parsed.host_str() else {
        return Err(CastError::InvalidUrl(
            redact_url_for_log(url),
            "URL must include a host".into(),
        ));
    };
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        validate_lan_cast_ip(ip, true).map_err(|_| {
            CastError::InvalidUrl(
                redact_url_for_log(url),
                "IP display host must be private LAN, ULA, or loopback".into(),
            )
        })?;
    } else {
        let lower = raw_host.trim_end_matches('.').to_ascii_lowercase();
        if lower.is_empty()
            || lower == "metadata.google.internal"
            || lower.ends_with(".internal")
        {
            return Err(CastError::InvalidUrl(
                redact_url_for_log(url),
                "disallowed display host".into(),
            ));
        }
    }
    Ok(())
}

/// Validates that `ip` is strictly private LAN / ULA / loopback (delegates to
/// `crate::security::is_blocked_ip` so public, link-local IMDS, CGNAT, multicast, broadcast,
/// unspecified, and IPv4-mapped public IPv6 are all blocked consistently).
pub fn validate_lan_cast_ip(ip: IpAddr, allow_rfc5737: bool) -> Result<(), CastError> {
    if allow_rfc5737 && is_rfc5737_test_ip(ip) {
        return Ok(());
    }
    let strict_public = SsrfPolicy {
        scheme: HttpSchemePolicy::HttpAndHttps,
        allow_loopback: false,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: false,
    };
    let lan_and_loopback = SsrfPolicy {
        allow_loopback: true,
        allow_private_lan: true,
        ..strict_public
    };
    if is_blocked_ip(ip, strict_public) && !is_blocked_ip(ip, lan_and_loopback) {
        Ok(())
    } else {
        Err(CastError::NonLanHostBlocked(ip))
    }
}

fn is_rfc5737_test_ip(ip: IpAddr) -> bool {
    let IpAddr::V4(v4) = ip else {
        return false;
    };
    let o = v4.octets();
    (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
}

pub fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], CastError> {
    let cleaned: String = raw
        .trim()
        .trim_start_matches("sha256:")
        .chars()
        .filter(|c| *c != ':')
        .collect();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CastError::InvalidCertPin(raw.to_string()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16)
            .map_err(|_| CastError::InvalidCertPin(raw.to_string()))?;
    }
    Ok(out)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Checks whether launching is permitted given the audio mode, current volume status, and hour.
pub fn evaluate_audio_safety(
    mode: SilentLaunchMode,
    status: &CastStatusSnapshot,
    local_hour: u32,
) -> Result<bool, CastError> {
    let quiet = is_quiet_hour(local_hour);
    match mode {
        SilentLaunchMode::RequireAlreadyMuted => {
            if status.is_already_silent() {
                Ok(false)
            } else {
                Err(CastError::AudioSafetyBlocked(format!(
                    "0 dB guard requires muted=true and level=0.0 (observed muted={}, level={:.2})",
                    status.volume_muted, status.volume_level
                )))
            }
        }
        SilentLaunchMode::MuteBeforeCast => {
            if quiet {
                // During quiet hours never toggle volume and require strict 0 dB silence
                // (`volume_muted && volume_level <= 0.001`), matching `RequireAlreadyMuted`.
                if status.is_already_silent() {
                    Ok(false)
                } else {
                    Err(CastError::AudioSafetyBlocked(format!(
                        "quiet hours ({QUIET_HOURS_START:02}:00-{QUIET_HOURS_END:02}:00) require 0 dB muted=true and level=0.0 (observed muted={}, level={:.2})",
                        status.volume_muted, status.volume_level
                    )))
                }
            } else if status.volume_muted {
                Ok(false)
            } else {
                Ok(true)
            }
        }
        SilentLaunchMode::AllowAudibleDaytime => {
            if quiet && !status.is_already_silent() {
                Err(CastError::AudioSafetyBlocked(format!(
                    "audible cast launch blocked during quiet hours ({QUIET_HOURS_START:02}:00-{QUIET_HOURS_END:02}:00)"
                )))
            } else {
                Ok(false)
            }
        }
    }
}

/// Pure patient-watchdog state machine modeled on DashHub's `CastKeeper`.
pub fn evaluate_watchdog_tick(
    status: &CastStatusSnapshot,
    target_app_id: &str,
    patient: bool,
    force: bool,
    since_last_launch: Option<Duration>,
    grace: Duration,
) -> WatchdogAction {
    if let Some(app) = status.primary_app() {
        if app.app_id == target_app_id {
            if !force && since_last_launch.is_some_and(|d| d < grace) {
                return WatchdogAction::NoopLoadingGrace;
            }
            if !force {
                return WatchdogAction::NoopShowing;
            }
        } else if !status.is_idle_or_backdrop() && patient && !force {
            let label = if app.display_name.is_empty() {
                app.app_id.clone()
            } else {
                app.display_name.clone()
            };
            return WatchdogAction::YieldToActiveApp { active_app: label };
        }
    }
    WatchdogAction::LaunchTarget
}

/// Exponential retry backoff matching DashHub (`10s, 20s, 40s, 80s, capped at 120s`).
pub fn watchdog_retry_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(4);
    let secs = (10u64 << shift).min(120);
    Duration::from_secs(secs)
}

// ---------------------------------------------------------------------------
// Zero-dependency CastV2 protobuf wire codec (`CastMessage`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastMessage {
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload_utf8: String,
}

impl CastMessage {
    pub fn json(
        source_id: impl Into<String>,
        destination_id: impl Into<String>,
        namespace: impl Into<String>,
        payload: &Value,
    ) -> Result<Self, CastError> {
        Ok(Self {
            source_id: source_id.into(),
            destination_id: destination_id.into(),
            namespace: namespace.into(),
            payload_utf8: serde_json::to_string(payload)?,
        })
    }

    pub fn payload_json(&self) -> Result<Value, CastError> {
        Ok(serde_json::from_str(&self.payload_utf8)?)
    }

    pub fn encode_wire(&self) -> Result<Vec<u8>, CastError> {
        let est = self
            .source_id
            .len()
            .saturating_add(self.destination_id.len())
            .saturating_add(self.namespace.len())
            .saturating_add(self.payload_utf8.len());
        if est > MAX_CAST_FRAME_BYTES {
            return Err(CastError::Codec(format!(
                "CastMessage payload ({est} bytes) exceeds max {MAX_CAST_FRAME_BYTES}"
            )));
        }
        let mut body = Vec::with_capacity(est + 32);
        // field 1: protocol_version = 0 (CASTV2_1_0)
        encode_varint_field(&mut body, 1, 0);
        // field 2: source_id
        encode_bytes_field(&mut body, 2, self.source_id.as_bytes());
        // field 3: destination_id
        encode_bytes_field(&mut body, 3, self.destination_id.as_bytes());
        // field 4: namespace
        encode_bytes_field(&mut body, 4, self.namespace.as_bytes());
        // field 5: payload_type = 0 (STRING)
        encode_varint_field(&mut body, 5, 0);
        // field 6: payload_utf8
        encode_bytes_field(&mut body, 6, self.payload_utf8.as_bytes());

        if body.len() > MAX_CAST_FRAME_BYTES {
            return Err(CastError::Codec(format!(
                "encoded CastMessage exceeds {MAX_CAST_FRAME_BYTES} bytes"
            )));
        }
        let mut framed = Vec::with_capacity(4 + body.len());
        framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
        framed.extend_from_slice(&body);
        Ok(framed)
    }

    pub fn decode_body(buf: &[u8]) -> Result<Self, CastError> {
        if buf.len() > MAX_CAST_FRAME_BYTES {
            return Err(CastError::Codec(format!(
                "frame size {} exceeds max {MAX_CAST_FRAME_BYTES}",
                buf.len()
            )));
        }
        let mut i = 0usize;
        let mut source_id = String::new();
        let mut destination_id = String::new();
        let mut namespace = String::new();
        let mut payload_utf8 = String::new();

        while i < buf.len() {
            let tag = decode_varint(buf, &mut i)?;
            let field_num = tag >> 3;
            if field_num == 0 {
                return Err(CastError::Codec("invalid protobuf field number 0".into()));
            }
            let wire_type = tag & 0x07;
            match wire_type {
                0 => {
                    let _val = decode_varint(buf, &mut i)?;
                }
                2 => {
                    let len_u64 = decode_varint(buf, &mut i)?;
                    let len = usize::try_from(len_u64)
                        .map_err(|_| CastError::Codec("length exceeds platform usize".into()))?;
                    let end = i
                        .checked_add(len)
                        .ok_or_else(|| CastError::Codec("length overflow".into()))?;
                    if end > buf.len() {
                        return Err(CastError::Codec("truncated length-delimited field".into()));
                    }
                    let slice = &buf[i..end];
                    i = end;
                    match field_num {
                        2 => source_id = String::from_utf8_lossy(slice).into_owned(),
                        3 => destination_id = String::from_utf8_lossy(slice).into_owned(),
                        4 => namespace = String::from_utf8_lossy(slice).into_owned(),
                        6 => payload_utf8 = String::from_utf8_lossy(slice).into_owned(),
                        _ => {}
                    }
                }
                1 => {
                    let end = i
                        .checked_add(8)
                        .ok_or_else(|| CastError::Codec("64-bit skip overflow".into()))?;
                    if end > buf.len() {
                        return Err(CastError::Codec("truncated 64-bit field".into()));
                    }
                    i = end;
                }
                5 => {
                    let end = i
                        .checked_add(4)
                        .ok_or_else(|| CastError::Codec("32-bit skip overflow".into()))?;
                    if end > buf.len() {
                        return Err(CastError::Codec("truncated 32-bit field".into()));
                    }
                    i = end;
                }
                other => {
                    return Err(CastError::Codec(format!("unsupported wire type {other}")));
                }
            }
        }
        Ok(Self {
            source_id,
            destination_id,
            namespace,
            payload_utf8,
        })
    }
}

fn encode_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        } else {
            out.push(byte | 0x80);
        }
    }
}

fn encode_varint_field(out: &mut Vec<u8>, field_num: u64, val: u64) {
    encode_varint(out, field_num << 3);
    encode_varint(out, val);
}

fn encode_bytes_field(out: &mut Vec<u8>, field_num: u64, data: &[u8]) {
    encode_varint(out, (field_num << 3) | 2);
    encode_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn decode_varint(buf: &[u8], pos: &mut usize) -> Result<u64, CastError> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        if shift >= 64 || (shift == 63 && b > 1) {
            return Err(CastError::Codec("varint exceeds 64 bits".into()));
        }
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
    Err(CastError::Codec("truncated varint".into()))
}

// ---------------------------------------------------------------------------
// LAN-scoped Cast device TLS certificate verifier with SHA-256 pinning
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CastDeviceCertVerifier {
    expected_sha256: Option<[u8; 32]>,
    observed_sha256: Arc<Mutex<Option<String>>>,
    supported_algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for CastDeviceCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        let observed_hex = sha256_hex(end_entity.as_ref());
        if let Ok(mut slot) = self.observed_sha256.lock() {
            *slot = Some(observed_hex.clone());
        }
        if let Some(expected) = self.expected_sha256 {
            if !constant_time_eq(&digest, &expected) {
                warn!(
                    event = "cast_satellite_tls_pin_mismatch",
                    "cast device certificate SHA-256 pin mismatch"
                );
                return Err(rustls::Error::General(format!(
                    "cast device certificate SHA-256 mismatch (got {observed_hex}, expected {})",
                    hex_lower(&expected)
                )));
            }
        } else {
            warn!(
                event = "cast_satellite_tls_unpinned",
                "connected to cast device in explicit unpinned TOFU mode"
            );
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

// ---------------------------------------------------------------------------
// Async Cast v2 Client
// ---------------------------------------------------------------------------

pub struct CastSatelliteClient {
    stream: TlsStream<TcpStream>,
    io_timeout: Duration,
    peer_cert_sha256: String,
    next_request_id: u64,
}

impl CastSatelliteClient {
    pub async fn connect(cfg: &CastSatelliteConfig) -> Result<Self, CastError> {
        ensure_rustls_crypto_provider();
        let expected_pin = cfg.validate()?;
        let observed = Arc::new(Mutex::new(None));
        let provider = rustls::crypto::ring::default_provider();
        let verifier = Arc::new(CastDeviceCertVerifier {
            expected_sha256: expected_pin,
            observed_sha256: Arc::clone(&observed),
            supported_algs: provider.signature_verification_algorithms,
        });
        let tls_cfg = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| CastError::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();

        let addr = SocketAddr::new(cfg.host, cfg.port);
        let tcp = tokio::time::timeout(cfg.io_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| CastError::Timeout(cfg.io_timeout.as_millis()))??;
        let _ = tcp.set_nodelay(true);

        let server_name = ServerName::from(cfg.host);
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let stream = tokio::time::timeout(cfg.io_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| CastError::Timeout(cfg.io_timeout.as_millis()))?
            .map_err(|e| CastError::Tls(e.to_string()))?;

        let peer_cert_sha256 = observed
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .unwrap_or_default();

        let mut client = Self {
            stream,
            io_timeout: cfg.io_timeout,
            peer_cert_sha256,
            next_request_id: 1,
        };
        client
            .send_json(
                CAST_SENDER_ID,
                CAST_RECEIVER_ID,
                NS_CONNECTION,
                &json!({ "type": "CONNECT" }),
            )
            .await?;
        Ok(client)
    }

    pub fn peer_cert_sha256(&self) -> &str {
        &self.peer_cert_sha256
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    pub async fn send_json(
        &mut self,
        source_id: &str,
        dest_id: &str,
        namespace: &str,
        payload: &Value,
    ) -> Result<(), CastError> {
        let wire = CastMessage::json(source_id, dest_id, namespace, payload)?.encode_wire()?;
        tokio::time::timeout(self.io_timeout, async {
            self.stream.write_all(&wire).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| CastError::Timeout(self.io_timeout.as_millis()))??;
        Ok(())
    }

    pub async fn recv_message(&mut self) -> Result<CastMessage, CastError> {
        let deadline = Instant::now() + self.io_timeout;
        self.recv_message_until(deadline).await
    }

    async fn recv_message_until(&mut self, deadline: Instant) -> Result<CastMessage, CastError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CastError::Timeout(self.io_timeout.as_millis()));
        }
        let msg = tokio::time::timeout(remaining, async {
            let mut len_buf = [0u8; 4];
            self.stream.read_exact(&mut len_buf).await?;
            let frame_len = u32::from_be_bytes(len_buf) as usize;
            if frame_len == 0 || frame_len > MAX_CAST_FRAME_BYTES {
                return Err(CastError::Codec(format!(
                    "invalid Cast frame length {frame_len}"
                )));
            }
            let mut body = vec![0u8; frame_len];
            self.stream.read_exact(&mut body).await?;
            CastMessage::decode_body(&body)
        })
        .await
        .map_err(|_| CastError::Timeout(self.io_timeout.as_millis()))??;
        Ok(msg)
    }

    async fn recv_handling_heartbeat_until(
        &mut self,
        deadline: Instant,
    ) -> Result<CastMessage, CastError> {
        while Instant::now() < deadline {
            let msg = self.recv_message_until(deadline).await?;
            if msg.namespace == NS_HEARTBEAT
                && let Ok(v) = msg.payload_json()
                && v.get("type").and_then(Value::as_str) == Some("PING")
            {
                self.send_json(
                    CAST_SENDER_ID,
                    CAST_RECEIVER_ID,
                    NS_HEARTBEAT,
                    &json!({ "type": "PONG" }),
                )
                .await?;
                continue;
            }
            return Ok(msg);
        }
        Err(CastError::Timeout(self.io_timeout.as_millis()))
    }

    /// Strictly read-only `GET_STATUS` exchange (`0 dB`, zero screen wake).
    /// Matches `requestId == req_id` so unsolicited `RECEIVER_STATUS` (`requestId: 0`) broadcasts
    /// cannot authorize a launch on stale volume state.
    pub async fn get_status(&mut self) -> Result<CastStatusSnapshot, CastError> {
        let req_id = self.alloc_req_id();
        self.send_json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({ "type": "GET_STATUS", "requestId": req_id }),
        )
        .await?;
        let deadline = Instant::now() + self.io_timeout;
        while Instant::now() < deadline {
            let msg = self.recv_handling_heartbeat_until(deadline).await?;
            if msg.namespace != NS_RECEIVER {
                continue;
            }
            let Ok(v) = msg.payload_json() else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) == Some("RECEIVER_STATUS")
                && v.get("requestId").and_then(Value::as_u64) == Some(req_id)
            {
                let snap = parse_receiver_status(&v, &self.peer_cert_sha256)?;
                info!(
                    event = "cast_satellite_status",
                    muted = snap.volume_muted,
                    volume_pct = (snap.volume_level * 100.0).round() as u32,
                    app_count = snap.applications.len(),
                    idle = snap.is_idle_or_backdrop(),
                    "cast receiver status received"
                );
                return Ok(snap);
            }
        }
        Err(CastError::Timeout(self.io_timeout.as_millis()))
    }

    /// Strictly read-only `GET_APP_AVAILABILITY` exchange (`0 dB`, zero screen wake).
    pub async fn get_app_availability(
        &mut self,
        app_ids: &[&str],
    ) -> Result<BTreeMap<String, String>, CastError> {
        let req_id = self.alloc_req_id();
        self.send_json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "GET_APP_AVAILABILITY",
                "requestId": req_id,
                "appId": app_ids,
            }),
        )
        .await?;
        let deadline = Instant::now() + self.io_timeout;
        while Instant::now() < deadline {
            let msg = self.recv_handling_heartbeat_until(deadline).await?;
            if msg.namespace != NS_RECEIVER {
                continue;
            }
            let Ok(v) = msg.payload_json() else {
                continue;
            };
            if v.get("responseType").and_then(Value::as_str) == Some("GET_APP_AVAILABILITY")
                && v.get("requestId").and_then(Value::as_u64) == Some(req_id)
            {
                let mut map = BTreeMap::new();
                if let Some(obj) = v.get("availability").and_then(Value::as_object) {
                    for (k, val) in obj {
                        if let Some(s) = val.as_str() {
                            map.insert(k.clone(), s.to_string());
                        }
                    }
                }
                return Ok(map);
            }
        }
        Err(CastError::Timeout(self.io_timeout.as_millis()))
    }

    /// Sets device mute state and waits for device confirmation.
    pub async fn set_muted_confirmed(&mut self, muted: bool) -> Result<CastStatusSnapshot, CastError> {
        let req_id = self.alloc_req_id();
        self.send_json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "SET_VOLUME",
                "requestId": req_id,
                "volume": { "muted": muted },
            }),
        )
        .await?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let snap = self.get_status().await?;
            if snap.volume_muted == muted {
                return Ok(snap);
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        warn!(
            event = "cast_satellite_mute_unconfirmed",
            target_muted = muted,
            "cast receiver did not confirm requested mute state before deadline"
        );
        Err(CastError::MuteUnconfirmed)
    }

    /// Stops a running Cast session (returning a Nest Hub cleanly to `Backdrop`).
    pub async fn stop_session(&mut self, session_id: &str) -> Result<CastStatusSnapshot, CastError> {
        let req_id = self.alloc_req_id();
        self.send_json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "STOP",
                "requestId": req_id,
                "sessionId": session_id,
            }),
        )
        .await?;
        info!(event = "cast_satellite_stop", "cast session stop requested");
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let snap = self.get_status().await?;
            let still_running = snap
                .applications
                .iter()
                .any(|a| a.session_id == session_id);
            if !still_running {
                return Ok(snap);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.get_status().await
    }

    /// Launches a DashCast URL under fail-closed audio safety gates.
    pub async fn launch_dashcast_url(
        &mut self,
        url: &str,
        force: bool,
        mode: SilentLaunchMode,
    ) -> Result<CastApplication, CastError> {
        let local_hour = chrono::Local::now().hour();
        self.launch_dashcast_url_at_hour(url, force, mode, local_hour)
            .await
    }

    pub async fn launch_dashcast_url_at_hour(
        &mut self,
        url: &str,
        force: bool,
        mode: SilentLaunchMode,
        local_hour: u32,
    ) -> Result<CastApplication, CastError> {
        validate_display_url(url)?;
        let pre = self.get_status().await?;
        let should_temp_mute = match evaluate_audio_safety(mode, &pre, local_hour) {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    event = "cast_satellite_audio_blocked",
                    muted = pre.volume_muted,
                    local_hour,
                    "refusing cast launch under audio safety policy"
                );
                return Err(e);
            }
        };

        if should_temp_mute {
            self.set_muted_confirmed(true).await?;
        }

        let launch_res = self.launch_dashcast_unchecked(url, force).await;

        if should_temp_mute && launch_res.is_ok() {
            tokio::time::sleep(Duration::from_millis(900)).await;
            let post_hour = chrono::Local::now().hour();
            if !is_quiet_hour(post_hour) {
                let _ = self.set_muted_confirmed(false).await;
            } else {
                warn!(
                    event = "cast_satellite_quiet_unmute_skipped",
                    post_hour,
                    "keeping cast receiver muted because quiet hours began during launch"
                );
            }
        }

        launch_res
    }

    async fn launch_dashcast_unchecked(
        &mut self,
        url: &str,
        force: bool,
    ) -> Result<CastApplication, CastError> {
        let req_id = self.alloc_req_id();
        self.send_json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "LAUNCH",
                "requestId": req_id,
                "appId": APP_ID_DASHCAST,
            }),
        )
        .await?;

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut launched: Option<CastApplication> = None;
        while Instant::now() < deadline {
            let msg = self.recv_handling_heartbeat_until(deadline).await?;
            if msg.namespace != NS_RECEIVER {
                continue;
            }
            let Ok(v) = msg.payload_json() else {
                continue;
            };
            let msg_type = v.get("type").and_then(Value::as_str);
            let msg_req = v.get("requestId").and_then(Value::as_u64);
            if msg_type == Some("LAUNCH_ERROR") && msg_req == Some(req_id) {
                let reason = v
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Err(CastError::LaunchNotConfirmed(format!(
                    "{APP_ID_DASHCAST} (LAUNCH_ERROR: {reason})"
                )));
            }
            if msg_type == Some("RECEIVER_STATUS")
                && (msg_req == Some(req_id) || msg_req == Some(0))
            {
                let snap = parse_receiver_status(&v, &self.peer_cert_sha256)?;
                if let Some(app) = snap
                    .applications
                    .into_iter()
                    .find(|a| a.app_id == APP_ID_DASHCAST && !a.transport_id.is_empty())
                {
                    launched = Some(app);
                    break;
                }
            }
        }
        let app = launched.ok_or_else(|| CastError::LaunchNotConfirmed(APP_ID_DASHCAST.into()))?;

        self.send_json(
            CAST_SENDER_ID,
            &app.transport_id,
            NS_CONNECTION,
            &json!({ "type": "CONNECT" }),
        )
        .await?;
        self.send_json(
            CAST_SENDER_ID,
            &app.transport_id,
            NS_DASHCAST,
            &json!({
                "url": url,
                "force": force,
                "reload": false,
                "reload_time": 0,
            }),
        )
        .await?;

        info!(
            event = "cast_satellite_launch",
            app_id = APP_ID_DASHCAST,
            force,
            "dashcast satellite display launched"
        );
        Ok(app)
    }
}

pub fn parse_receiver_status(
    v: &Value,
    peer_cert_sha256: &str,
) -> Result<CastStatusSnapshot, CastError> {
    let status = v
        .get("status")
        .ok_or_else(|| CastError::Codec("missing 'status' object in RECEIVER_STATUS".into()))?;
    let mut applications = Vec::new();
    if let Some(apps) = status.get("applications").and_then(Value::as_array) {
        for app in apps {
            let namespaces = app
                .get("namespaces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|n| n.get("name").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            applications.push(CastApplication {
                app_id: app
                    .get("appId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                display_name: app
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                session_id: app
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                transport_id: app
                    .get("transportId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                is_idle_screen: app
                    .get("isIdleScreen")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                status_text: app
                    .get("statusText")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                namespaces,
            });
        }
    }
    let vol = status.get("volume");
    let volume_level = vol
        .and_then(|x| x.get("level"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let volume_muted = vol
        .and_then(|x| x.get("muted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(CastStatusSnapshot {
        applications,
        volume_level,
        volume_muted,
        peer_cert_sha256: peer_cert_sha256.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn cast_message_wire_roundtrip_and_bounds() {
        let msg = CastMessage::json(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            NS_RECEIVER,
            &json!({ "type": "GET_STATUS", "requestId": 42 }),
        )
        .unwrap();
        let framed = msg.encode_wire().unwrap();
        let declared = u32::from_be_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
        assert_eq!(declared, framed.len() - 4);
        let decoded = CastMessage::decode_body(&framed[4..]).unwrap();
        assert_eq!(decoded, msg);

        // Truncated varint must fail cleanly.
        assert!(CastMessage::decode_body(&[0x80]).is_err());
        // Illegal field number 0 must fail cleanly.
        assert!(CastMessage::decode_body(&[0x00, 0x00]).is_err());
        // 10th varint byte with bits > 1 overflows u64 and must fail cleanly.
        assert!(
            CastMessage::decode_body(&[0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02])
                .is_err()
        );
        // Truncated length-delimited payload must fail cleanly.
        assert!(CastMessage::decode_body(&[0x12, 0x0a, b'a', b'b']).is_err());
        // Oversized frame must fail cleanly.
        let huge = vec![0u8; MAX_CAST_FRAME_BYTES + 1];
        assert!(CastMessage::decode_body(&huge).is_err());
    }

    #[test]
    fn lan_perimeter_blocks_public_imds_cgnat_and_allows_local() {
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), false).is_ok());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), false).is_ok());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), true).is_ok());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V4(Ipv4Addr::BROADCAST), false).is_err());
        assert!(validate_lan_cast_ip(IpAddr::V6(Ipv6Addr::LOCALHOST), false).is_ok());
        assert!(validate_lan_cast_ip("fe80::1".parse().unwrap(), false).is_err());
        assert!(validate_lan_cast_ip("::ffff:8.8.8.8".parse().unwrap(), false).is_err());
        assert!(validate_lan_cast_ip("fd00::1".parse().unwrap(), false).is_ok());

        // Unpinned TLS fails closed unless explicitly opted in.
        let cfg = CastSatelliteConfig::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(matches!(cfg.validate(), Err(CastError::UnpinnedTlsBlocked)));
    }

    #[test]
    fn audio_safety_enforces_0db_and_quiet_hours() {
        let loud = CastStatusSnapshot {
            applications: vec![],
            volume_level: 0.4,
            volume_muted: false,
            peer_cert_sha256: String::new(),
        };
        let muted_high = CastStatusSnapshot {
            applications: vec![],
            volume_level: 1.0,
            volume_muted: true,
            peer_cert_sha256: String::new(),
        };
        let silent = CastStatusSnapshot {
            applications: vec![],
            volume_level: 0.0,
            volume_muted: true,
            peer_cert_sha256: String::new(),
        };

        // RequireAlreadyMuted blocks unmuted or non-zero volume even at noon.
        assert!(evaluate_audio_safety(SilentLaunchMode::RequireAlreadyMuted, &loud, 12).is_err());
        assert!(
            evaluate_audio_safety(SilentLaunchMode::RequireAlreadyMuted, &muted_high, 12).is_err()
        );
        assert_eq!(
            evaluate_audio_safety(SilentLaunchMode::RequireAlreadyMuted, &silent, 23).unwrap(),
            false
        );

        // MuteBeforeCast requests temp mute at noon, blocks quiet hours unless strictly 0 dB silent.
        assert_eq!(
            evaluate_audio_safety(SilentLaunchMode::MuteBeforeCast, &loud, 14).unwrap(),
            true
        );
        assert!(evaluate_audio_safety(SilentLaunchMode::MuteBeforeCast, &loud, 23).is_err());
        assert!(evaluate_audio_safety(SilentLaunchMode::MuteBeforeCast, &muted_high, 23).is_err());
        assert_eq!(
            evaluate_audio_safety(SilentLaunchMode::MuteBeforeCast, &silent, 23).unwrap(),
            false
        );

        // AllowAudibleDaytime still blocks unmuted during quiet hours.
        assert!(evaluate_audio_safety(SilentLaunchMode::AllowAudibleDaytime, &loud, 22).is_err());
        assert_eq!(
            evaluate_audio_safety(SilentLaunchMode::AllowAudibleDaytime, &loud, 15).unwrap(),
            false
        );
    }

    #[test]
    fn watchdog_patient_mode_yields_to_youtube_and_recasts_backdrop() {
        let backdrop = CastStatusSnapshot {
            applications: vec![CastApplication {
                app_id: APP_ID_BACKDROP.into(),
                display_name: "Backdrop".into(),
                session_id: "s1".into(),
                transport_id: "t1".into(),
                is_idle_screen: true,
                status_text: String::new(),
                namespaces: vec![],
            }],
            volume_level: 0.0,
            volume_muted: true,
            peer_cert_sha256: String::new(),
        };
        assert_eq!(
            evaluate_watchdog_tick(
                &backdrop,
                APP_ID_DASHCAST,
                true,
                false,
                None,
                Duration::from_secs(45),
            ),
            WatchdogAction::LaunchTarget
        );

        let youtube = CastStatusSnapshot {
            applications: vec![CastApplication {
                app_id: "233637DE".into(),
                display_name: "YouTube".into(),
                session_id: "s2".into(),
                transport_id: "t2".into(),
                is_idle_screen: false,
                status_text: String::new(),
                namespaces: vec![],
            }],
            ..backdrop.clone()
        };
        assert_eq!(
            evaluate_watchdog_tick(
                &youtube,
                APP_ID_DASHCAST,
                true,
                false,
                None,
                Duration::from_secs(45),
            ),
            WatchdogAction::YieldToActiveApp {
                active_app: "YouTube".into()
            }
        );

        let dashcast = CastStatusSnapshot {
            applications: vec![CastApplication {
                app_id: APP_ID_DASHCAST.into(),
                display_name: "DashCast".into(),
                session_id: "s3".into(),
                transport_id: "t3".into(),
                is_idle_screen: false,
                status_text: String::new(),
                namespaces: vec![],
            }],
            ..backdrop
        };
        assert_eq!(
            evaluate_watchdog_tick(
                &dashcast,
                APP_ID_DASHCAST,
                true,
                false,
                Some(Duration::from_secs(10)),
                Duration::from_secs(45),
            ),
            WatchdogAction::NoopLoadingGrace
        );
        assert_eq!(
            evaluate_watchdog_tick(
                &dashcast,
                APP_ID_DASHCAST,
                true,
                false,
                Some(Duration::from_secs(90)),
                Duration::from_secs(45),
            ),
            WatchdogAction::NoopShowing
        );
    }

    #[test]
    fn cert_pin_parser_accepts_colons_and_rejects_short() {
        let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let bytes = parse_sha256_hex(hex).unwrap();
        assert_eq!(bytes[0], 0x01);
        assert_eq!(bytes[31], 0xef);
        let with_prefix = format!("sha256:{hex}");
        assert_eq!(parse_sha256_hex(&with_prefix).unwrap(), bytes);
        assert!(parse_sha256_hex("abcd").is_err());
    }

    #[test]
    fn retry_backoff_scales_and_caps_at_120s() {
        assert_eq!(watchdog_retry_backoff(1), Duration::from_secs(10));
        assert_eq!(watchdog_retry_backoff(2), Duration::from_secs(20));
        assert_eq!(watchdog_retry_backoff(3), Duration::from_secs(40));
        assert_eq!(watchdog_retry_backoff(4), Duration::from_secs(80));
        assert_eq!(watchdog_retry_backoff(5), Duration::from_secs(120));
        assert_eq!(watchdog_retry_backoff(20), Duration::from_secs(120));
    }

    #[test]
    fn display_url_validator_allows_http_and_blocks_injection_schemes() {
        assert!(validate_display_url("http://192.0.2.10:8080/display?palette=night").is_ok());
        assert!(validate_display_url("https://quack.example/display").is_ok());
        assert!(validate_display_url("javascript:alert(1)").is_err());
        assert!(validate_display_url("file:///etc/passwd").is_err());
        assert!(validate_display_url("http://user:pass@192.0.2.10/display").is_err());
        assert!(validate_display_url("http://192.0.2.10/display bad").is_err());
        assert!(validate_display_url("\r\nhttp://192.0.2.10/display\r\n").is_err());
        assert!(validate_display_url("http://?x").is_err());
        assert!(validate_display_url("http://#x").is_err());
        assert!(validate_display_url("http://:8080/display").is_err());
        assert!(validate_display_url("http://8.8.8.8/display").is_err());
        let imds_url = format!("http://{}/latest", Ipv4Addr::new(169, 254, 169, 254));
        assert!(validate_display_url(&imds_url).is_err());
        assert!(validate_display_url("http://metadata.google.internal/").is_err());
        assert!(validate_display_url("").is_err());
        assert_eq!(
            redact_url_for_log("http://192.0.2.10:8080/display?token=secret&palette=night#frag"),
            "http://192.0.2.10:8080/display"
        );
    }
}
