// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Headless Keel smart-home provider (`HomeAdapter` + real-time `GET /v1/events` SSE stream).
//!
//! Implements the least-privilege `role = "display"` HTTP/SSE contract:
//! - ADR-056 pinned LAN TLS (`:7421`) via custom `rustls::client::danger::ServerCertVerifier`
//!   comparing leaf DER SHA-256 in constant time (never `danger_accept_invalid_certs`), with
//!   cleartext `http://` restricted strictly to loopback tests.
//! - `GET /v1/map?include=capabilities`, `GET /v1/entities/{id}`, `POST /v1/entities/{id}/set`,
//!   `POST /v1/entities/{id}/trigger`, `POST /v1/scenes/{hm_uuid}/activate`, `GET /v1/presence`,
//!   `POST /v1/presence/guest-mode` (`ttl_minutes`), and `GET /v1/events` SSE deltas.
//! - Outgoing write patches are keyed strictly on Keel's raw `kind` (never the `display_as`
//!   projected Quack domain), and `202 Accepted` pending/booting responses set
//!   [`PENDING_ASYNC_CONFIRM_ATTR`] so optimistic UI waits for SSE confirmation.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR;
use crate::home_multi::{HM_UUID_ATTR, normalize_tls_pin_sha256};
use crate::policy::{Gate, SafetyConfig, sanitize_text};
use crate::security::{
    HttpSchemePolicy, SsrfPolicy, constant_time_eq_str, is_blocked_ip, is_loopback_host,
    is_loopback_ip, parse_url_host_ip, sha256_hex,
};
use crate::state::{HomeAdapter, HomeEntity};
use crate::voice::ensure_rustls_crypto_provider;

/// Default timeout for Keel LAN REST requests.
pub const DEFAULT_KEEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for full `GET /v1/map?include=capabilities` bootstrap requests.
pub const DEFAULT_KEEL_MAP_TIMEOUT: Duration = Duration::from_secs(12);

/// Default entity ID synthesized for Keel's Household Guest Mode (`POST /v1/presence/guest-mode`).
pub const KEEL_GUEST_MODE_ENTITY_ID: &str = "input_boolean.guest_mode";

/// SSE liveness read timeout (Keel emits a 15 s keepalive comment; 45 s gives 3× headroom).
const SSE_READ_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum response-header wait when establishing `GET /v1/events`.
const SSE_CONNECT_HEADER_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum single SSE line length (64 KiB) to bound memory on malformed/unterminated streams.
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;

/// Maximum accumulated `data:` payload per SSE event (256 KiB).
const MAX_SSE_EVENT_BYTES: usize = 256 * 1024;

/// Dynamic bearer-token provider for Keel display clients (`role = "display"`).
/// Must never log the token.
pub type KeelTokenProvider = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Custom `rustls` certificate verifier enforcing ADR-056 exact leaf-certificate SHA-256 pinning.
#[derive(Debug)]
struct PinnedLeafCertVerifier {
    expected_pin_hex: String,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl PinnedLeafCertVerifier {
    fn new(pin_sha256: &str) -> Result<Self, String> {
        let expected_pin_hex = normalize_tls_pin_sha256(pin_sha256)?;
        ensure_rustls_crypto_provider();
        let algs = rustls::crypto::ring::default_provider().signature_verification_algorithms;
        Ok(Self {
            expected_pin_hex,
            algs,
        })
    }
}

impl ServerCertVerifier for PinnedLeafCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = sha256_hex(end_entity.as_ref());
        if constant_time_eq_str(&actual, &self.expected_pin_hex) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "LAN TLS certificate SHA-256 pin mismatch".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Build a `rustls::ClientConfig` enforcing exact leaf-certificate SHA-256 pinning (ADR-056).
pub(crate) fn build_pinned_tls_config(pin_sha256: &str) -> Result<ClientConfig, String> {
    let verifier = Arc::new(PinnedLeafCertVerifier::new(pin_sha256)?);
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("init pinned rustls protocol versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

fn keel_ssrf_policy(allow_loopback: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: HttpSchemePolicy::HttpsOrLoopbackHttp,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: true,
    }
}

/// Validate a resolved IP for a Keel destination.
/// Blocks unspecified/multicast/broadcast/link-local/metadata (and loopback unless allowed),
/// and enforces loopback-only for cleartext `http://` (ADR-056: never send tokens over plain LAN HTTP).
pub fn validate_keel_resolved_ip(
    ip: std::net::IpAddr,
    is_plain_http: bool,
    allow_loopback: bool,
) -> Result<(), String> {
    if is_blocked_ip(ip, keel_ssrf_policy(allow_loopback)) {
        return Err(format!("Keel destination IP {ip} is blocked"));
    }
    if is_plain_http && !is_loopback_ip(ip) {
        return Err(format!(
            "Keel cleartext http:// resolved to non-loopback IP {ip}; use pinned https:// (:7421)"
        ));
    }
    Ok(())
}

struct CheckedKeelDnsResolver {
    is_plain_http: bool,
    allow_loopback: bool,
}

impl reqwest::dns::Resolve for CheckedKeelDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let is_plain_http = self.is_plain_http;
        let allow_loopback = self.allow_loopback;
        Box::pin(async move {
            let resolved: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0))
                    .await
                    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                    .collect();
            if resolved.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no addresses resolved for Keel host",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &resolved {
                if let Err(msg) =
                    validate_keel_resolved_ip(addr.ip(), is_plain_http, allow_loopback)
                {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        msg,
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let addrs: reqwest::dns::Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

/// Build a hardened `reqwest::Client` for Keel:
/// - Disables HTTP redirects (`Policy::none()`).
/// - Validates literal IPs and connection-time DNS resolution via [`validate_keel_resolved_ip`].
/// - Enforces ADR-056 leaf SHA-256 pinning when `tls_pin_sha256` is non-empty.
pub fn build_keel_checked_client(
    base_url: &str,
    tls_pin_sha256: Option<&str>,
    allow_loopback: bool,
    timeout: Option<Duration>,
) -> Result<reqwest::Client, String> {
    let parsed =
        reqwest::Url::parse(base_url.trim()).map_err(|_| "invalid Keel URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Keel URL must not contain embedded userinfo credentials".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Keel URL must not contain a query string or fragment".into());
    }
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err("Keel URL must use https:// (or loopback http:// in offline tests)".into());
    }
    let is_plain_http = scheme == "http";
    let host_str = parsed
        .host_str()
        .ok_or_else(|| "Keel URL missing host".to_string())?;
    if is_plain_http && (!allow_loopback || !is_loopback_host(host_str)) {
        return Err(
            "Keel cleartext http:// is restricted to loopback tests; use https:// with tls_pin_sha256"
                .into(),
        );
    }
    if let Some(ip) = parse_url_host_ip(host_str) {
        validate_keel_resolved_ip(ip, is_plain_http, allow_loopback)?;
    } else if is_loopback_host(host_str) && !allow_loopback {
        return Err("loopback Keel URLs are not allowed in production mode".into());
    }

    ensure_rustls_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .dns_resolver(Arc::new(CheckedKeelDnsResolver {
            is_plain_http,
            allow_loopback,
        }));
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    if !is_plain_http {
        let pin = tls_pin_sha256
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "Keel https:// requires tls_pin_sha256 (ADR-056 leaf SHA-256 certificate pin)"
                    .to_string()
            })?;
        let tls_cfg = build_pinned_tls_config(pin)?;
        builder = builder.tls_backend_preconfigured(tls_cfg);
    } else if let Some(pin) = tls_pin_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        // Still validate pin syntax if supplied alongside loopback HTTP.
        let _ = normalize_tls_pin_sha256(pin)?;
    }
    builder
        .build()
        .map_err(|e| format!("init Keel HTTP client: {e}"))
}

// ---- Keel Wire Schemas ----------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[allow(dead_code)] // WHY: serde wire schema for Keel entity capabilities (forward-compatible JSON decoding & Debug).
struct KeelCapabilities {
    #[serde(default)]
    supports_brightness: Option<bool>,
    #[serde(default)]
    supports_color: Option<bool>,
    #[serde(default)]
    supports_color_temp: Option<bool>,
    #[serde(default)]
    min_mired: Option<u32>,
    #[serde(default)]
    max_mired: Option<u32>,
    #[serde(default)]
    adaptive_lighting: Option<bool>,
    #[serde(default)]
    has_in_use: Option<bool>,
    #[serde(default)]
    min_c: Option<f64>,
    #[serde(default)]
    max_c: Option<f64>,
    #[serde(default)]
    temp_step: Option<f64>,
    #[serde(default)]
    hvac_modes: Vec<String>,
    #[serde(default)]
    supports_swing: Option<bool>,
    #[serde(default)]
    supports_fan_speed: Option<bool>,
    #[serde(default)]
    fan_modes: Vec<String>,
    #[serde(default)]
    power_model: Option<String>,
    #[serde(default)]
    supports_speed: Option<bool>,
    #[serde(default)]
    speed_levels: Option<usize>,
    #[serde(default)]
    supports_direction: Option<bool>,
    #[serde(default)]
    preset_modes: Vec<String>,
    #[serde(default)]
    supports_position: Option<bool>,
    #[serde(default)]
    supports_stop: Option<bool>,
    #[serde(default)]
    device_class: Option<String>,
    #[serde(default)]
    valve_type: Option<String>,
    #[serde(default)]
    default_duration_seconds: Option<u32>,
    #[serde(default)]
    max_duration_seconds: Option<u32>,
    #[serde(default)]
    zones: Vec<String>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    supports_volume: Option<bool>,
    #[serde(default)]
    supports_remote_key: Option<bool>,
    #[serde(default)]
    modes: Vec<String>,
    #[serde(default)]
    buttons: Option<u8>,
    #[serde(default)]
    press_types: Vec<String>,
    #[serde(default)]
    unit: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelEntityView {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    hm_uuid: Option<String>,
    #[serde(default)]
    privileged: bool,
    #[serde(default = "default_true_bool")]
    reachable: bool,
    #[serde(default)]
    display_as: Option<String>,
    #[serde(default)]
    state: Value,
    #[serde(default)]
    controllable: Option<bool>,
    #[serde(default)]
    read_only: Option<bool>,
    #[serde(default)]
    power_gated_off: Option<bool>,
    #[serde(default)]
    booting: Option<bool>,
    #[serde(default)]
    confirmation: Option<String>,
    #[serde(default)]
    pending_fields: Option<Vec<String>>,
    #[serde(default)]
    capabilities: Option<KeelCapabilities>,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)] // WHY: serde wire schema for Keel scene metadata (forward-compatible JSON decoding & Debug).
struct KeelSceneView {
    #[serde(default)]
    hm_uuid: Option<String>,
    name: String,
    #[serde(default)]
    action_set_type: Option<String>,
    #[serde(default)]
    action_count: usize,
    #[serde(default)]
    executability: Option<String>,
    #[serde(default)]
    executable_target_count: Option<usize>,
    #[serde(default)]
    unmanaged_target_count: Option<usize>,
    #[serde(default)]
    has_privileged_targets: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelMapResponse {
    #[serde(default)]
    map_revision: Option<u64>,
    #[serde(default)]
    shadow_only: bool,
    #[serde(default)]
    scene_details: Vec<KeelSceneView>,
    #[serde(default)]
    entities: Vec<KeelEntityView>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)] // WHY: serde wire schema for Keel set-state responses (schema parity & Debug diagnostics).
struct KeelSetResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    entity_id: String,
    #[serde(default)]
    write_epoch: Option<u64>,
    #[serde(default)]
    confirmation: Option<String>,
    #[serde(default)]
    pending_fields: Vec<String>,
    #[serde(default)]
    entity: Option<KeelEntityView>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)] // WHY: serde wire schema for Keel scene-activate responses (schema parity & Debug diagnostics).
struct KeelSceneActivateResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    scene_uuid: String,
    #[serde(default)]
    scene_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    executed: Vec<Value>,
    #[serde(default)]
    skipped_unmanaged: Vec<Value>,
    #[serde(default)]
    denied_privileged: Vec<Value>,
    #[serde(default)]
    failed: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelPresencePerson {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    present: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct KeelGuestModeState {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct KeelGuestSummary {
    #[serde(default)]
    guest_mode: KeelGuestModeState,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct KeelPresenceSnapshot {
    #[serde(default)]
    people: Vec<KeelPresencePerson>,
    #[serde(default)]
    guests: KeelGuestSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelErrorEnvelope {
    #[serde(default)]
    code: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    retry_after_ms: Option<u64>,
    #[serde(default)]
    hm_uuid: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelSseHello {
    #[serde(default)]
    resync_required: bool,
    #[serde(default)]
    daemon_started_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelSseEntityChanged {
    entity_id: String,
    #[serde(default)]
    state: Value,
    #[serde(default = "default_true_bool")]
    reachable: bool,
    #[serde(default)]
    power_gated_off: bool,
    #[serde(default)]
    booting: bool,
    #[serde(default)]
    confirmation: Option<String>,
    #[serde(default)]
    pending_fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeelSsePresenceChanged {
    #[serde(default)]
    guest_mode_active: bool,
    #[serde(default)]
    guest_mode_expires_at: Option<String>,
    #[serde(default)]
    people: Vec<KeelPresencePerson>,
}

// ---- Internal Entity/Scene Metadata Cache ---------------------------------------------------

#[derive(Debug, Clone)]
struct KeelEntityMeta {
    raw_id: String,
    raw_kind: String,
    quack_entity_id: String,
    quack_domain: String,
    friendly_name: String,
    room: Option<String>,
    hm_uuid: Option<String>,
    display_as: Option<String>,
    privileged: bool,
    controllable: bool,
    read_only: bool,
    capabilities: KeelCapabilities,
}

#[derive(Debug, Clone)]
struct KeelSceneMeta {
    quack_scene_id: String,
    hm_uuid: String,
    name: String,
    executability: Option<String>,
    executable_target_count: Option<usize>,
    unmanaged_target_count: Option<usize>,
    has_privileged_targets: Option<bool>,
}

#[derive(Debug, Default)]
struct KeelCatalogCache {
    by_quack_id: HashMap<String, KeelEntityMeta>,
    by_raw_id: HashMap<String, String>,
    by_scene_id: HashMap<String, KeelSceneMeta>,
    last_states: HashMap<String, HomeEntity>,
    shadow_only: bool,
    map_revision: Option<u64>,
}

// ---- Projection Helpers ---------------------------------------------------------------------

fn sanitize_keel_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_lowercase() || low.is_ascii_digit() {
            out.push(low);
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "item".into()
    } else {
        trimmed
    }
}

fn scene_slug(name: &str, hm_uuid: Option<&str>) -> String {
    let base = sanitize_keel_slug(name);
    if base != "item" {
        return base;
    }
    if let Some(uuid) = hm_uuid.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("hk_{}", sanitize_keel_slug(uuid));
    }
    base
}

fn short_uuid_suffix(hm_uuid: &str) -> String {
    let norm = hm_uuid.trim().to_ascii_uppercase();
    sha256_hex(norm.as_bytes())[..8].to_string()
}

fn resolve_quack_domain<'a>(raw_kind: &str, display_as: Option<&'a str>) -> (&'static str, &'a str) {
    match raw_kind {
        "light" => ("light", ""),
        "switch" => match display_as {
            Some("light") => ("light", ""),
            Some("fan") => ("fan", ""),
            _ => ("switch", ""),
        },
        "outlet" => match display_as {
            Some("light") => ("light", "outlet"),
            Some("fan") => ("fan", "outlet"),
            _ => ("switch", "outlet"),
        },
        "heater_cooler" | "thermostat" => ("climate", ""),
        "fan" | "air_purifier" => ("fan", ""),
        "window_covering" => ("cover", "shade"),
        "garage_door" => ("cover", "garage"),
        "lock" => ("lock", ""),
        "security_system" => ("alarm_control_panel", ""),
        "valve" | "irrigation_system" => ("valve", "water"),
        "television" => ("media_player", "tv"),
        "mode_selector" => ("select", ""),
        "stateless_switch" | "doorbell" => ("button", ""),
        "contact_sensor" => ("binary_sensor", display_as.unwrap_or("opening")),
        "motion_sensor" => ("binary_sensor", "motion"),
        "occupancy_sensor" => ("binary_sensor", "occupancy"),
        "leak_sensor" => ("binary_sensor", "moisture"),
        "smoke_sensor" => ("binary_sensor", "smoke"),
        "co_sensor" | "carbon_monoxide_sensor" => ("binary_sensor", "carbon_monoxide"),
        "humidifier_dehumidifier" => ("humidifier", ""),
        _ => ("sensor", ""),
    }
}

fn mired_to_kelvin(mired: u32) -> u32 {
    if mired == 0 {
        return 4000;
    }
    ((1_000_000.0 / f64::from(mired)).round() as u32).clamp(1500, 10000)
}

fn kelvin_to_mired(kelvin: u64, min_mired: u32, max_mired: u32) -> u32 {
    if kelvin == 0 {
        return min_mired.max(140);
    }
    let raw = (1_000_000.0 / kelvin as f64).round() as u32;
    raw.clamp(min_mired.max(140), max_mired.min(500))
}

fn rgb_to_hs(r: u8, g: u8, b: u8) -> (f64, f64) {
    let rf = f64::from(r) / 255.0;
    let gf = f64::from(g) / 255.0;
    let bf = f64::from(b) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let hue = if delta <= 1e-6 {
        0.0
    } else if (max - rf).abs() <= 1e-6 {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= 1e-6 {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let sat = if max <= 1e-6 { 0.0 } else { (delta / max) * 100.0 };
    (
        (hue.clamp(0.0, 360.0) * 10.0).round() / 10.0,
        (sat.clamp(0.0, 100.0) * 10.0).round() / 10.0,
    )
}

fn hs_to_rgb(hue: f64, sat_pct: f64) -> [u8; 3] {
    let h = hue.rem_euclid(360.0);
    let s = (sat_pct / 100.0).clamp(0.0, 1.0);
    let c = s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = 1.0 - c;
    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

fn project_keel_entity(
    meta: &KeelEntityMeta,
    state_obj: &Value,
    reachable: bool,
    power_gated_off: bool,
    booting: bool,
    confirmation: Option<&str>,
    pending_fields: &[String],
) -> HomeEntity {
    let caps = &meta.capabilities;
    let mut attrs = Map::new();
    attrs.insert("source".into(), json!("keel"));
    if let Some(room) = meta.room.as_deref().filter(|r| !r.is_empty()) {
        attrs.insert("area_name".into(), json!(room));
        attrs.insert("room".into(), json!(room));
    }
    if let Some(uuid) = meta.hm_uuid.as_deref().filter(|u| !u.is_empty()) {
        attrs.insert(HM_UUID_ATTR.into(), json!(uuid));
    }
    if power_gated_off {
        attrs.insert("power_gated_off".into(), json!(true));
    }
    if booting {
        attrs.insert("booting".into(), json!(true));
    }
    if meta.privileged {
        attrs.insert("privileged".into(), json!(true));
    }
    if meta.read_only {
        attrs.insert("read_only".into(), json!(true));
    }
    if !meta.controllable {
        attrs.insert("controllable".into(), json!(false));
    }
    if !pending_fields.is_empty() {
        attrs.insert("pending_fields".into(), json!(pending_fields));
    }
    if let Some(conf) = confirmation {
        attrs.insert("confirmation".into(), json!(conf));
    }

    let (_, default_dc) = resolve_quack_domain(&meta.raw_kind, meta.display_as.as_deref());
    let device_class = caps
        .device_class
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_dc);
    let device_class = sanitize_text(device_class, 64);

    let unavailable = !reachable && !power_gated_off;
    let state_str: String = if unavailable {
        "unavailable".into()
    } else {
        match meta.raw_kind.as_str() {
            "light" => {
                let mut modes = Vec::new();
                if caps.supports_color_temp == Some(true) {
                    modes.push("color_temp");
                    let min_m = caps.min_mired.unwrap_or(140);
                    let max_m = caps.max_mired.unwrap_or(500);
                    attrs.insert("min_color_temp_kelvin".into(), json!(mired_to_kelvin(max_m)));
                    attrs.insert("max_color_temp_kelvin".into(), json!(mired_to_kelvin(min_m)));
                }
                if caps.supports_color == Some(true) {
                    modes.push("hs");
                }
                if modes.is_empty() {
                    if caps.supports_brightness == Some(true) {
                        modes.push("brightness");
                    } else {
                        modes.push("onoff");
                    }
                }
                attrs.insert("supported_color_modes".into(), json!(modes));

                if caps.supports_brightness == Some(true)
                    && let Some(b) = state_obj.get("brightness").and_then(Value::as_f64)
                {
                    let pct = b.round().clamp(0.0, 100.0) as u64;
                    attrs.insert("brightness_pct".into(), json!(pct));
                    attrs.insert("brightness".into(), json!((pct * 255 + 50) / 100));
                }
                if let Some(mired) = state_obj.get("color_temp_mired").and_then(Value::as_u64) {
                    attrs.insert(
                        "color_temp_kelvin".into(),
                        json!(mired_to_kelvin(mired as u32)),
                    );
                }
                if let (Some(h), Some(s)) = (
                    state_obj.get("hue").and_then(Value::as_f64),
                    state_obj.get("saturation").and_then(Value::as_f64),
                ) {
                    attrs.insert("hs_color".into(), json!([h, s]));
                    attrs.insert("rgb_color".into(), json!(hs_to_rgb(h, s)));
                }
                match state_obj.get("on").and_then(Value::as_bool) {
                    Some(true) => "on".into(),
                    Some(false) => "off".into(),
                    None if power_gated_off => "off".into(),
                    None => "unknown".into(),
                }
            }
            "switch" | "outlet" => {
                if meta.quack_domain == "light" {
                    attrs.insert("supported_color_modes".into(), json!(["onoff"]));
                } else if meta.quack_domain == "fan" {
                    attrs.insert("percentage_step".into(), json!(100));
                }
                if let Some(in_use) = state_obj.get("in_use").and_then(Value::as_bool) {
                    attrs.insert("in_use".into(), json!(in_use));
                }
                match state_obj.get("on").and_then(Value::as_bool) {
                    Some(true) => "on".into(),
                    Some(false) => "off".into(),
                    None if power_gated_off => "off".into(),
                    None => "unknown".into(),
                }
            }
            "heater_cooler" | "thermostat" => {
                let min_c = caps.min_c.unwrap_or(16.0);
                let max_c = caps.max_c.unwrap_or(30.0);
                let step = caps.temp_step.unwrap_or(0.5);
                attrs.insert("min_temp".into(), json!(min_c));
                attrs.insert("max_temp".into(), json!(max_c));
                attrs.insert("target_temp_step".into(), json!(step));
                if !caps.hvac_modes.is_empty() {
                    attrs.insert("hvac_modes".into(), json!(caps.hvac_modes));
                }
                if !caps.fan_modes.is_empty() {
                    attrs.insert("fan_modes".into(), json!(caps.fan_modes));
                }
                if caps.supports_swing == Some(true) {
                    attrs.insert("swing_modes".into(), json!(["off", "on"]));
                    let sw = state_obj
                        .get("swing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    attrs.insert("swing_mode".into(), json!(if sw { "on" } else { "off" }));
                }
                if let Some(cur) = state_obj.get("current_c").and_then(Value::as_f64) {
                    attrs.insert("current_temperature".into(), json!(cur));
                }
                if let Some(target) = state_obj
                    .get("target_c")
                    .or_else(|| state_obj.get("cool_c"))
                    .or_else(|| state_obj.get("heat_c"))
                    .and_then(Value::as_f64)
                {
                    attrs.insert("temperature".into(), json!(target));
                }
                if let Some(fm) = state_obj.get("fan_mode").and_then(Value::as_str) {
                    attrs.insert("fan_mode".into(), json!(sanitize_text(fm, 32)));
                }
                let separate_active = caps.power_model.as_deref() == Some("separate_active")
                    || meta.raw_kind == "heater_cooler";
                let mode_val = state_obj
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32).to_ascii_lowercase());
                let projected = if separate_active {
                    match state_obj.get("active").and_then(Value::as_bool) {
                        Some(false) => "off".into(),
                        Some(true) => mode_val.unwrap_or_else(|| "auto".into()),
                        None if power_gated_off => "off".into(),
                        None => "unknown".into(),
                    }
                } else {
                    mode_val.unwrap_or_else(|| {
                        if power_gated_off {
                            "off".into()
                        } else {
                            "unknown".into()
                        }
                    })
                };
                let hvac_action = state_obj
                    .get("current_state")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32).to_ascii_lowercase())
                    .unwrap_or_else(|| match projected.as_str() {
                        "off" => "off".into(),
                        "cool" => "cooling".into(),
                        "heat" => "heating".into(),
                        "dry" => "drying".into(),
                        "fan_only" => "fan".into(),
                        _ => "idle".into(),
                    });
                attrs.insert("hvac_action".into(), json!(hvac_action));
                projected
            }
            "fan" | "air_purifier" => {
                if caps.supports_speed == Some(true) {
                    if let Some(levels) = caps.speed_levels.filter(|&n| n > 0) {
                        attrs.insert("percentage_step".into(), json!((100usize / levels).max(1)));
                    }
                    if let Some(spd) = state_obj
                        .get("rotation_speed")
                        .or_else(|| state_obj.get("speed"))
                        .and_then(Value::as_f64)
                    {
                        attrs.insert("percentage".into(), json!(spd.round().clamp(0.0, 100.0) as u64));
                    }
                } else if caps.supports_speed == Some(false) {
                    attrs.insert("percentage_step".into(), json!(100));
                }
                if !caps.preset_modes.is_empty() {
                    attrs.insert("preset_modes".into(), json!(caps.preset_modes));
                }
                if let Some(pm) = state_obj
                    .get("mode")
                    .or_else(|| state_obj.get("target_state"))
                    .and_then(Value::as_str)
                {
                    attrs.insert("preset_mode".into(), json!(sanitize_text(pm, 32)));
                }
                if caps.supports_swing == Some(true) {
                    attrs.insert("swing_modes".into(), json!(["off", "on"]));
                    let sw = state_obj
                        .get("swing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    attrs.insert("swing_mode".into(), json!(if sw { "on" } else { "off" }));
                }
                match state_obj
                    .get("active")
                    .or_else(|| state_obj.get("on"))
                    .and_then(Value::as_bool)
                {
                    Some(true) => "on".into(),
                    Some(false) => "off".into(),
                    None if power_gated_off => "off".into(),
                    None => "unknown".into(),
                }
            }
            "window_covering" => {
                if caps.supports_position != Some(false) {
                    attrs.insert("supported_features".into(), json!(4));
                }
                let pos = state_obj
                    .get("current_position")
                    .or_else(|| state_obj.get("target_position"))
                    .or_else(|| state_obj.get("position"))
                    .and_then(Value::as_f64)
                    .map(|p| p.round().clamp(0.0, 100.0) as u64);
                if let Some(p) = pos {
                    attrs.insert("current_position".into(), json!(p));
                    if p > 0 { "open".into() } else { "closed".into() }
                } else {
                    "unknown".into()
                }
            }
            "garage_door" => state_obj
                .get("current_state")
                .or_else(|| state_obj.get("target_state"))
                .and_then(Value::as_str)
                .map(|s| sanitize_text(s.trim(), 32).to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".into()),
            "lock" => {
                if state_obj.get("jammed").and_then(Value::as_bool) == Some(true) {
                    "jammed".into()
                } else if let Some(locked) = state_obj.get("locked").and_then(Value::as_bool) {
                    if locked { "locked".into() } else { "unlocked".into() }
                } else if let Some(s) = state_obj.get("current_state").and_then(Value::as_str) {
                    sanitize_text(s.trim(), 32).to_ascii_lowercase()
                } else {
                    "unknown".into()
                }
            }
            "security_system" => state_obj
                .get("current_state")
                .or_else(|| state_obj.get("target_state"))
                .and_then(Value::as_str)
                .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "stay_arm" => "armed_home".into(),
                    "away_arm" => "armed_away".into(),
                    "night_arm" => "armed_night".into(),
                    other => sanitize_text(other, 32),
                })
                .unwrap_or_else(|| "unknown".into()),
            "valve" | "irrigation_system" => {
                if !caps.zones.is_empty() {
                    attrs.insert("zones".into(), json!(caps.zones));
                }
                match state_obj
                    .get("in_use")
                    .or_else(|| state_obj.get("active"))
                    .and_then(Value::as_bool)
                {
                    Some(true) => "open".into(),
                    Some(false) => "closed".into(),
                    None => "unknown".into(),
                }
            }
            "television" => {
                if !caps.inputs.is_empty() {
                    attrs.insert("source_list".into(), json!(caps.inputs));
                }
                if let Some(idx) = state_obj.get("active_identifier").and_then(Value::as_u64)
                    && idx >= 1
                    && let Some(input) = caps.inputs.get((idx - 1) as usize)
                {
                    attrs.insert("source".into(), json!(input));
                }
                match state_obj.get("active").and_then(Value::as_bool) {
                    Some(true) => "on".into(),
                    Some(false) => "off".into(),
                    None => "unknown".into(),
                }
            }
            "stateless_switch" | "doorbell" => {
                if let Some(btns) = caps.buttons {
                    attrs.insert("buttons".into(), json!(btns));
                }
                "ready".into()
            }
            "mode_selector" => {
                if !caps.modes.is_empty() {
                    attrs.insert("options".into(), json!(caps.modes));
                }
                state_obj
                    .as_object()
                    .and_then(|obj| {
                        obj.iter()
                            .find(|(_, v)| v.as_bool() == Some(true))
                            .map(|(k, _)| sanitize_text(k, 64))
                    })
                    .unwrap_or_else(|| "off".into())
            }
            "contact_sensor" => match state_obj.get("open").and_then(Value::as_bool) {
                Some(true) => "on".into(),
                Some(false) => "off".into(),
                None => "unknown".into(),
            },
            "motion_sensor" | "occupancy_sensor" | "leak_sensor" | "smoke_sensor" | "co_sensor"
            | "carbon_monoxide_sensor" => {
                let detected = state_obj
                    .get("detected")
                    .or_else(|| state_obj.get("motion"))
                    .or_else(|| state_obj.get("occupied"))
                    .or_else(|| state_obj.get("leak"))
                    .or_else(|| state_obj.get("smoke"))
                    .and_then(Value::as_bool);
                match detected {
                    Some(true) => "on".into(),
                    Some(false) => "off".into(),
                    None => "unknown".into(),
                }
            }
            _ => {
                if let Some(unit) = caps.unit.as_deref() {
                    attrs.insert("unit_of_measurement".into(), json!(unit));
                }
                extract_primary_sensor_state(state_obj)
            }
        }
    };

    HomeEntity {
        entity_id: meta.quack_entity_id.clone(),
        domain: meta.quack_domain.clone(),
        friendly_name: meta.friendly_name.clone(),
        device_class,
        state: state_str,
        attributes: Value::Object(attrs),
    }
}

fn extract_primary_sensor_state(state_obj: &Value) -> String {
    let Some(obj) = state_obj.as_object() else {
        return "unknown".into();
    };
    for key in [
        "value",
        "temp_c",
        "temperature_c",
        "humidity_pct",
        "humidity",
        "lux",
        "ppm",
        "pm2_5",
        "battery_pct",
        "power_w",
        "state",
    ] {
        if let Some(v) = obj.get(key) {
            if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
                return format!("{n}");
            }
            if let Some(b) = v.as_bool() {
                return if b { "on".into() } else { "off".into() };
            }
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return sanitize_text(s, 64);
            }
        }
    }
    "unknown".into()
}

fn project_scene_entity(meta: &KeelSceneMeta) -> HomeEntity {
    let mut attrs = Map::new();
    attrs.insert("source".into(), json!("keel"));
    if !meta.hm_uuid.is_empty() {
        attrs.insert(HM_UUID_ATTR.into(), json!(meta.hm_uuid));
    }
    if let Some(exec) = &meta.executability {
        attrs.insert("executability".into(), json!(exec));
    }
    if let Some(n) = meta.executable_target_count {
        attrs.insert("executable_target_count".into(), json!(n));
    }
    if let Some(n) = meta.unmanaged_target_count {
        attrs.insert("unmanaged_target_count".into(), json!(n));
    }
    if let Some(priv_targets) = meta.has_privileged_targets {
        attrs.insert("has_privileged_targets".into(), json!(priv_targets));
    }
    HomeEntity {
        entity_id: meta.quack_scene_id.clone(),
        domain: "scene".into(),
        friendly_name: meta.name.clone(),
        device_class: String::new(),
        state: "ready".into(),
        attributes: Value::Object(attrs),
    }
}

fn project_presence_entities(
    people: &[KeelPresencePerson],
    guest_active: bool,
    guest_expires_at: Option<&str>,
    guest_note: Option<&str>,
) -> Vec<HomeEntity> {
    let mut out = Vec::with_capacity(people.len() + 1);
    for p in people {
        let slug = sanitize_keel_slug(&p.id);
        let name = if p.name.trim().is_empty() {
            slug.clone()
        } else {
            sanitize_text(p.name.trim(), 128)
        };
        out.push(HomeEntity {
            entity_id: format!("person.{slug}"),
            domain: "person".into(),
            friendly_name: name,
            device_class: String::new(),
            state: if p.present { "home".into() } else { "away".into() },
            attributes: json!({
                "source": "keel",
                "role": sanitize_text(p.role.trim(), 32),
                "presence_status": sanitize_text(p.status.trim(), 32),
            }),
        });
    }
    let mut guest_attrs = Map::new();
    guest_attrs.insert("source".into(), json!("keel"));
    if let Some(exp) = guest_expires_at.filter(|s| !s.is_empty()) {
        guest_attrs.insert("expires_at".into(), json!(sanitize_text(exp, 64)));
    }
    if let Some(note) = guest_note.filter(|s| !s.is_empty()) {
        guest_attrs.insert("note".into(), json!(sanitize_text(note, 128)));
    }
    out.push(HomeEntity {
        entity_id: KEEL_GUEST_MODE_ENTITY_ID.into(),
        domain: "input_boolean".into(),
        friendly_name: "Guest Mode".into(),
        device_class: String::new(),
        state: if guest_active { "on".into() } else { "off".into() },
        attributes: Value::Object(guest_attrs),
    });
    out
}

fn clamped_u64(val: &Value, min: u64, max: u64) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        Some(u.clamp(min, max))
    } else if let Some(i) = val.as_i64() {
        Some(if i <= 0 { min } else { (i as u64).clamp(min, max) })
    } else if let Some(f) = val.as_f64().filter(|f| f.is_finite()) {
        Some(f.round().clamp(min as f64, max as f64) as u64)
    } else {
        None
    }
}

fn normalize_climate_mode_for_keel(mode: &str, caps: &KeelCapabilities) -> String {
    let lower = sanitize_text(mode.trim(), 32).to_ascii_lowercase();
    if lower == "heat_cool"
        && !caps.hvac_modes.iter().any(|m| m.eq_ignore_ascii_case("heat_cool"))
        && caps.hvac_modes.iter().any(|m| m.eq_ignore_ascii_case("auto"))
    {
        return "auto".into();
    }
    lower
}

fn preferred_climate_active_mode(caps: &KeelCapabilities) -> String {
    for pref in ["auto", "heat_cool", "cool", "heat"] {
        if let Some(m) = caps
            .hvac_modes
            .iter()
            .find(|m| m.eq_ignore_ascii_case(pref))
        {
            return m.to_ascii_lowercase();
        }
    }
    caps.hvac_modes
        .iter()
        .find(|m| !m.eq_ignore_ascii_case("off"))
        .map(|m| m.to_ascii_lowercase())
        .unwrap_or_else(|| "cool".into())
}

/// Build the Keel `POST /v1/entities/{id}/set` JSON patch keyed STRICTLY on `meta.raw_kind`
/// (never the projected Quack domain from `display_as`).
fn build_keel_write_patch(
    meta: &KeelEntityMeta,
    action: &str,
    params: &Value,
    current_state: Option<&HomeEntity>,
) -> Result<Value, String> {
    let norm = action.trim().to_ascii_lowercase();
    let currently_on = current_state.is_some_and(|e| {
        matches!(
            e.state.trim().to_ascii_lowercase().as_str(),
            "on" | "open" | "locked" | "cool" | "heat" | "auto" | "heat_cool" | "dry" | "fan_only"
        )
    });
    let mut patch = Map::new();

    match meta.raw_kind.as_str() {
        // INVARIANT: Keel `switch`/`outlet` ALWAYS use `"on": bool` on the wire even when
        // `display_as` projects them as Quack `light` or `fan`.
        "switch" | "outlet" => match norm.as_str() {
            "on" | "turn_on" => {
                patch.insert("on".into(), json!(true));
            }
            "off" | "turn_off" => {
                patch.insert("on".into(), json!(false));
            }
            "toggle" => {
                patch.insert("on".into(), json!(!currently_on));
            }
            "set_percentage" => {
                let pct = params
                    .get("percentage")
                    .and_then(|v| clamped_u64(v, 0, 100))
                    .unwrap_or(100);
                patch.insert("on".into(), json!(pct > 0));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel {} '{}'",
                    meta.raw_kind, meta.raw_id
                ));
            }
        },
        "light" => match norm.as_str() {
            "off" | "turn_off" => {
                patch.insert("on".into(), json!(false));
            }
            "toggle" => {
                patch.insert("on".into(), json!(!currently_on));
            }
            "on" | "turn_on" => {
                patch.insert("on".into(), json!(true));
                if let Some(pct) = params
                    .get("brightness_pct")
                    .and_then(|v| clamped_u64(v, 0, 100))
                {
                    if meta.capabilities.supports_brightness != Some(false) {
                        patch.insert("brightness".into(), json!(pct));
                    }
                }
                if let Some(kelvin) = params
                    .get("color_temp_kelvin")
                    .and_then(|v| clamped_u64(v, 1500, 10000))
                {
                    if meta.capabilities.supports_color_temp != Some(false) {
                        let min_m = meta.capabilities.min_mired.unwrap_or(140);
                        let max_m = meta.capabilities.max_mired.unwrap_or(500);
                        patch.insert(
                            "color_temp_mired".into(),
                            json!(kelvin_to_mired(kelvin, min_m, max_m)),
                        );
                    }
                } else if let Some(arr) = params.get("rgb_color").and_then(Value::as_array)
                    && arr.len() == 3
                    && meta.capabilities.supports_color != Some(false)
                {
                    if let (Some(r), Some(g), Some(b)) = (
                        clamped_u64(&arr[0], 0, 255),
                        clamped_u64(&arr[1], 0, 255),
                        clamped_u64(&arr[2], 0, 255),
                    ) {
                        let (h, s) = rgb_to_hs(r as u8, g as u8, b as u8);
                        patch.insert("hue".into(), json!(h));
                        patch.insert("saturation".into(), json!(s));
                    }
                }
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel light '{}'",
                    meta.raw_id
                ));
            }
        },
        "heater_cooler" => match norm.as_str() {
            "off" | "turn_off" => {
                patch.insert("active".into(), json!(false));
            }
            "on" | "turn_on" => {
                patch.insert("active".into(), json!(true));
                if let Some(m) = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && s != "off")
                {
                    patch.insert("mode".into(), json!(m));
                }
            }
            "toggle" => {
                patch.insert("active".into(), json!(!currently_on));
            }
            "set_hvac_mode" => {
                let m = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| normalize_climate_mode_for_keel(s, &meta.capabilities))
                    .filter(|s| !s.is_empty())
                    .ok_or("set_hvac_mode requires hvac_mode")?;
                if m == "off" {
                    patch.insert("active".into(), json!(false));
                } else {
                    patch.insert("active".into(), json!(true));
                    patch.insert("mode".into(), json!(m));
                }
            }
            "set_temperature" => {
                let t = params
                    .get("temperature")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .ok_or("set_temperature requires finite temperature")?;
                patch.insert("target_c".into(), json!(t));
                if let Some(m) = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32).to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                {
                    if m == "off" {
                        patch.insert("active".into(), json!(false));
                    } else {
                        patch.insert("active".into(), json!(true));
                        patch.insert("mode".into(), json!(m));
                    }
                }
            }
            "set_fan_mode" => {
                let m = params
                    .get("fan_mode")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32))
                    .filter(|s| !s.is_empty())
                    .ok_or("set_fan_mode requires fan_mode")?;
                patch.insert("fan_mode".into(), json!(m));
            }
            "set_swing_mode" => {
                let m = params
                    .get("swing_mode")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let swing = !matches!(m.as_str(), "" | "off" | "false" | "0");
                patch.insert("swing".into(), json!(swing));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel heater_cooler '{}'",
                    meta.raw_id
                ));
            }
        },
        "thermostat" => match norm.as_str() {
            "off" | "turn_off" => {
                patch.insert("mode".into(), json!("off"));
            }
            "on" | "turn_on" => {
                let mode = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && s != "off")
                    .unwrap_or_else(|| preferred_climate_active_mode(&meta.capabilities));
                patch.insert("mode".into(), json!(mode));
            }
            "toggle" => {
                if currently_on {
                    patch.insert("mode".into(), json!("off"));
                } else {
                    patch.insert(
                        "mode".into(),
                        json!(preferred_climate_active_mode(&meta.capabilities)),
                    );
                }
            }
            "set_hvac_mode" => {
                let m = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| normalize_climate_mode_for_keel(s, &meta.capabilities))
                    .filter(|s| !s.is_empty())
                    .ok_or("set_hvac_mode requires hvac_mode")?;
                patch.insert("mode".into(), json!(m));
            }
            "set_temperature" => {
                let t = params
                    .get("temperature")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .ok_or("set_temperature requires finite temperature")?;
                patch.insert("target_c".into(), json!(t));
                if let Some(m) = params
                    .get("hvac_mode")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32).to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                {
                    patch.insert("mode".into(), json!(m));
                }
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel thermostat '{}'",
                    meta.raw_id
                ));
            }
        },
        "fan" | "air_purifier" => match norm.as_str() {
            "off" | "turn_off" => {
                patch.insert("active".into(), json!(false));
            }
            "on" | "turn_on" => {
                patch.insert("active".into(), json!(true));
                if let Some(pct) = params
                    .get("percentage")
                    .and_then(|v| clamped_u64(v, 0, 100))
                    && meta.capabilities.supports_speed != Some(false)
                {
                    patch.insert("rotation_speed".into(), json!(pct));
                }
            }
            "toggle" => {
                patch.insert("active".into(), json!(!currently_on));
            }
            "set_percentage" => {
                let pct = params
                    .get("percentage")
                    .and_then(|v| clamped_u64(v, 0, 100))
                    .ok_or("set_percentage requires percentage (0..=100)")?;
                if pct == 0 {
                    patch.insert("active".into(), json!(false));
                } else {
                    patch.insert("active".into(), json!(true));
                    if meta.capabilities.supports_speed != Some(false) {
                        patch.insert("rotation_speed".into(), json!(pct));
                    }
                }
            }
            "set_fan_mode" => {
                let m = params
                    .get("fan_mode")
                    .or_else(|| params.get("preset_mode"))
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s.trim(), 32))
                    .filter(|s| !s.is_empty())
                    .ok_or("set_fan_mode requires fan_mode")?;
                let lower = m.to_ascii_lowercase();
                let is_standard_manual_auto = meta.capabilities.preset_modes.len() == 2
                    && meta
                        .capabilities
                        .preset_modes
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case("manual"))
                    && meta
                        .capabilities
                        .preset_modes
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case("auto"));
                if matches!(lower.as_str(), "manual" | "auto")
                    && (meta.raw_kind == "fan"
                        || is_standard_manual_auto
                        || !meta
                            .capabilities
                            .preset_modes
                            .iter()
                            .any(|p| p.eq_ignore_ascii_case(&m)))
                {
                    patch.insert("target_state".into(), json!(lower));
                } else {
                    patch.insert("mode".into(), json!(m));
                }
            }
            "set_direction" => {
                if meta.raw_kind != "fan" {
                    return Err(format!(
                        "Keel {} '{}' does not support set_direction",
                        meta.raw_kind, meta.raw_id
                    ));
                }
                let dir = params
                    .get("direction")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| matches!(s.as_str(), "cw" | "ccw"))
                    .ok_or("set_direction requires direction ('cw' or 'ccw')")?;
                patch.insert("direction".into(), json!(dir));
            }
            "set_swing_mode" => {
                let m = params
                    .get("swing_mode")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let swing = !matches!(m.as_str(), "" | "off" | "false" | "0");
                patch.insert("swing".into(), json!(swing));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel {} '{}'",
                    meta.raw_kind, meta.raw_id
                ));
            }
        },
        "window_covering" => match norm.as_str() {
            "open" | "open_cover" | "on" => {
                patch.insert("target_position".into(), json!(100));
            }
            "close" | "close_cover" | "off" => {
                patch.insert("target_position".into(), json!(0));
            }
            "toggle" => {
                patch.insert("target_position".into(), json!(if currently_on { 0 } else { 100 }));
            }
            "set_position" | "set_cover_position" => {
                let pos = params
                    .get("position")
                    .and_then(|v| clamped_u64(v, 0, 100))
                    .ok_or("set_position requires position (0..=100)")?;
                patch.insert("target_position".into(), json!(pos));
            }
            "stop" | "stop_cover" => {
                return Err(format!(
                    "Keel window_covering '{}' does not support stop",
                    meta.raw_id
                ));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel window_covering '{}'",
                    meta.raw_id
                ));
            }
        },
        "garage_door" => match norm.as_str() {
            "open" | "open_cover" | "on" => {
                patch.insert("target_state".into(), json!("open"));
            }
            "close" | "close_cover" | "off" => {
                patch.insert("target_state".into(), json!("closed"));
            }
            "toggle" => {
                patch.insert(
                    "target_state".into(),
                    json!(if currently_on { "closed" } else { "open" }),
                );
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel garage_door '{}'",
                    meta.raw_id
                ));
            }
        },
        "lock" => match norm.as_str() {
            "lock" | "on" => {
                patch.insert("locked".into(), json!(true));
            }
            "unlock" | "off" => {
                patch.insert("locked".into(), json!(false));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel lock '{}'",
                    meta.raw_id
                ));
            }
        },
        "valve" | "irrigation_system" => match norm.as_str() {
            "open" | "open_valve" | "on" => {
                patch.insert("active".into(), json!(true));
            }
            "close" | "close_valve" | "off" => {
                patch.insert("active".into(), json!(false));
            }
            "toggle" => {
                patch.insert("active".into(), json!(!currently_on));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel {} '{}'",
                    meta.raw_kind, meta.raw_id
                ));
            }
        },
        "television" => match norm.as_str() {
            "on" | "turn_on" => {
                patch.insert("active".into(), json!(true));
            }
            "off" | "turn_off" => {
                patch.insert("active".into(), json!(false));
            }
            "toggle" => {
                patch.insert("active".into(), json!(!currently_on));
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel television '{}'",
                    meta.raw_id
                ));
            }
        },
        other => {
            return Err(format!(
                "Keel entity '{}' (kind '{other}') does not support set_entity",
                meta.raw_id
            ));
        }
    }

    Ok(Value::Object(patch))
}

// ---- Worker Commands & KeelHomeAdapter ------------------------------------------------------

enum KeelCommand {
    ListEntities {
        reply: mpsc::SyncSender<Result<Vec<HomeEntity>, String>>,
    },
    GetEntity {
        entity_id: String,
        reply: mpsc::SyncSender<Result<Option<HomeEntity>, String>>,
    },
    SetEntity {
        entity_id: String,
        action: String,
        params: Value,
        reply: mpsc::SyncSender<Result<HomeEntity, String>>,
    },
    ActivateScene {
        scene_id: String,
        reply: mpsc::SyncSender<Result<HomeEntity, String>>,
    },
}

/// Real Keel HTTP/SSE adapter backed by `reqwest` + `rustls` (with ADR-056 leaf SHA-256 pinning).
pub struct KeelHomeAdapter {
    base_url: String,
    tls_pin_sha256: Option<String>,
    allow_loopback: bool,
    timeout: Duration,
    token_provider: KeelTokenProvider,
    catalog: Arc<RwLock<KeelCatalogCache>>,
    tx: tokio::sync::mpsc::UnboundedSender<KeelCommand>,
}

impl fmt::Debug for KeelHomeAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeelHomeAdapter")
            .field("base_url", &self.base_url)
            .field("pinned_tls", &self.tls_pin_sha256.is_some())
            .field("timeout", &self.timeout)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl KeelHomeAdapter {
    /// Construct a Keel adapter with a static bearer token (tests / static `token_env`).
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        tls_pin_sha256: Option<String>,
        timeout: Option<Duration>,
        allow_loopback: bool,
    ) -> Result<Self, String> {
        let token = bearer_token.into().trim().to_string();
        if token.is_empty() {
            return Err("Keel display bearer token must not be empty".into());
        }
        let provider: KeelTokenProvider = Arc::new(move || Ok(token.clone()));
        Self::with_token_provider(base_url, provider, tls_pin_sha256, timeout, allow_loopback)
    }

    /// Construct a Keel adapter with a dynamic [`KeelTokenProvider`].
    pub fn with_token_provider(
        base_url: impl Into<String>,
        token_provider: KeelTokenProvider,
        tls_pin_sha256: Option<String>,
        timeout: Option<Duration>,
        allow_loopback: bool,
    ) -> Result<Self, String> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        let normalized_pin = match tls_pin_sha256.as_deref().map(str::trim) {
            Some(s) if !s.is_empty() => Some(normalize_tls_pin_sha256(s)?),
            _ => None,
        };
        let timeout = timeout.unwrap_or(DEFAULT_KEEL_TIMEOUT);
        let map_timeout = if timeout >= DEFAULT_KEEL_TIMEOUT {
            timeout.max(DEFAULT_KEEL_MAP_TIMEOUT)
        } else {
            timeout
        };
        let client = build_keel_checked_client(
            &base_url,
            normalized_pin.as_deref(),
            allow_loopback,
            Some(timeout),
        )?;

        let catalog = Arc::new(RwLock::new(KeelCatalogCache::default()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<KeelCommand>();
        let worker = KeelRestWorker {
            client,
            base_url: base_url.clone(),
            token_provider: Arc::clone(&token_provider),
            catalog: Arc::clone(&catalog),
            map_timeout,
        };

        std::thread::Builder::new()
            .name("keel-home-rest".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            KeelCommand::ListEntities { reply } => {
                                let _ = reply.send(worker.list_entities().await);
                            }
                            KeelCommand::GetEntity { entity_id, reply } => {
                                let _ = reply.send(worker.get_entity(&entity_id).await);
                            }
                            KeelCommand::SetEntity {
                                entity_id,
                                action,
                                params,
                                reply,
                            } => {
                                let _ = reply.send(worker.set_entity(&entity_id, &action, &params).await);
                            }
                            KeelCommand::ActivateScene { scene_id, reply } => {
                                let _ = reply.send(worker.activate_scene(&scene_id).await);
                            }
                        }
                    }
                });
            })
            .map_err(|e| format!("spawn Keel REST worker: {e}"))?;

        Ok(Self {
            base_url,
            tls_pin_sha256: normalized_pin,
            allow_loopback,
            timeout,
            token_provider,
            catalog,
            tx,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Spawn a background SSE listener (`GET /v1/events`) sharing this adapter's entity/scene
    /// metadata cache so live `entity_changed`, `presence_changed`, `map_updated`, and
    /// `resync_required` events project into canonical Quack `HomeEntity` updates in real time.
    pub fn spawn_event_listener(
        &self,
        on_event: Arc<dyn Fn(KeelStreamEvent) + Send + Sync>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<JoinHandle<()>> {
        let cfg = KeelEventStreamConfig {
            base_url: self.base_url.clone(),
            tls_pin_sha256: self.tls_pin_sha256.clone(),
            allow_loopback: self.allow_loopback,
            token_provider: Arc::clone(&self.token_provider),
            catalog: Arc::clone(&self.catalog),
        };
        std::thread::Builder::new()
            .name("keel-home-sse".into())
            .spawn(move || run_keel_sse_listener(cfg, on_event, stop))
    }
}

impl HomeAdapter for KeelHomeAdapter {
    fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(KeelCommand::ListEntities { reply: reply_tx })
            .map_err(|_| "Keel worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Keel worker dropped reply".to_string())?
    }

    fn list_entities(&self) -> Vec<HomeEntity> {
        match self.try_list_entities() {
            Ok(ents) => ents,
            Err(err) => {
                tracing::warn!(error = %err, "Keel list_entities failed");
                Vec::new()
            }
        }
    }

    fn try_get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(KeelCommand::GetEntity {
                entity_id: entity_id.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "Keel worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Keel worker dropped reply".to_string())?
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        self.try_get_entity(entity_id).ok().flatten()
    }

    fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(KeelCommand::SetEntity {
                entity_id: entity_id.to_string(),
                action: action.to_string(),
                params: params.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "Keel worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Keel worker dropped reply".to_string())?
    }

    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(KeelCommand::ActivateScene {
                scene_id: scene_id.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "Keel worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Keel worker dropped reply".to_string())?
    }
}

struct KeelRestWorker {
    client: reqwest::Client,
    base_url: String,
    token_provider: KeelTokenProvider,
    catalog: Arc<RwLock<KeelCatalogCache>>,
    map_timeout: Duration,
}

impl KeelRestWorker {
    fn bearer(&self) -> Result<String, String> {
        let tok = (self.token_provider)()?;
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            Err("Keel display token provider returned an empty token".into())
        } else {
            Ok(trimmed.to_string())
        }
    }

    fn format_http_error(label: &str, status: reqwest::StatusCode, body: &[u8]) -> String {
        if let Ok(env) = serde_json::from_slice::<KeelErrorEnvelope>(body) {
            let code = env.code.trim();
            let err = sanitize_text(env.error.trim(), 200);
            match (status.as_u16(), code) {
                (401, _) => format!("Keel {label} HTTP 401 unauthorized (check display client token)"),
                (403, "policy_denied") => format!(
                    "Keel {label} denied by policy (privileged entity requires approval): {err}"
                ),
                (409, "power_gate_booting") => {
                    let retry = env.retry_after_ms.unwrap_or(1500);
                    format!("Keel {label} power gate is booting (retry in {retry} ms)")
                }
                (409, "shadow_only") => {
                    format!("Keel {label} refused: daemon is in shadow_only read-only mode")
                }
                (409, "read_only") => format!("Keel {label} refused: entity is read-only"),
                (422, "native_hk_only") => format!(
                    "Keel {label} targets a native Apple HomeKit-only accessory{} not managed by Keel",
                    env.hm_uuid
                        .as_deref()
                        .map(|u| format!(" ({u})"))
                        .unwrap_or_default()
                ),
                (503, "offline") => format!("Keel {label} device is offline/unreachable"),
                _ if !code.is_empty() && !err.is_empty() => {
                    format!("Keel {label} HTTP {} ({code}): {err}", status.as_u16())
                }
                _ if !err.is_empty() => format!("Keel {label} HTTP {}: {err}", status.as_u16()),
                _ => format!("Keel {label} HTTP {}", status.as_u16()),
            }
        } else {
            format!("Keel {label} HTTP {}", status.as_u16())
        }
    }

    async fn list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        let token = self.bearer()?;
        let map_url = format!("{}/v1/map?include=capabilities", self.base_url);
        let resp = self
            .client
            .get(&map_url)
            .bearer_auth(&token)
            .timeout(self.map_timeout)
            .send()
            .await
            .map_err(|e| format!("Keel GET /v1/map error: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Keel GET /v1/map body read: {e}"))?;
        if !status.is_success() {
            return Err(Self::format_http_error("GET /v1/map", status, &bytes));
        }
        let map: KeelMapResponse = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Keel GET /v1/map JSON decode: {e}"))?;

        let mut next_by_quack = HashMap::new();
        let mut next_by_raw = HashMap::new();
        let mut next_by_scene = HashMap::new();
        let mut next_states = HashMap::new();
        let mut entities_out = Vec::with_capacity(map.entities.len() + map.scene_details.len() + 4);
        let mut used_ids: HashSet<String> = HashSet::new();

        let safety_probe = SafetyConfig::default();
        let prepared: Vec<(KeelEntityView, String, Option<String>, &'static str, String, String)> =
            map.entities
                .into_iter()
                .map(|raw| {
                    let raw_kind = raw
                        .kind
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "sensor".to_string());
                    let friendly_name = if raw.name.trim().is_empty() {
                        sanitize_text(&raw.id, 128)
                    } else {
                        sanitize_text(raw.name.trim(), 128)
                    };
                    let slug = sanitize_keel_slug(&raw.id);
                    // INVARIANT: Never promote a security-sensitive switch/outlet relay (garage,
                    // door, gate, lock, alarm, or privileged=true) into `light`/`fan` via
                    // `display_as`; keep it in `switch` so `policy.rs` enforces Gate::Never.
                    let raw_display_as = raw
                        .display_as
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty());
                    let suppress_relay_promotion = matches!(raw_kind.as_str(), "switch" | "outlet")
                        && matches!(raw_display_as.as_deref(), Some("light" | "fan"))
                        && (raw.privileged
                            || safety_probe.entity_gate(
                                &format!("switch.{slug}"),
                                "",
                                &friendly_name,
                            ) == Gate::Never);
                    let display_as = if suppress_relay_promotion {
                        None
                    } else {
                        raw_display_as
                    };
                    let (quack_domain, _) = resolve_quack_domain(&raw_kind, display_as.as_deref());
                    (raw, raw_kind, display_as, quack_domain, slug, friendly_name)
                })
                .collect();

        let mut base_id_counts: HashMap<String, usize> = HashMap::new();
        for (_, _, _, quack_domain, slug, _) in &prepared {
            *base_id_counts
                .entry(format!("{quack_domain}.{slug}"))
                .or_insert(0) += 1;
        }

        for (raw, raw_kind, display_as, quack_domain, slug, friendly_name) in prepared {
            let base_id = format!("{quack_domain}.{slug}");
            let mut quack_id = if base_id_counts.get(&base_id).copied().unwrap_or(0) > 1 {
                let disambig = raw.hm_uuid.as_deref().unwrap_or(raw.id.as_str());
                format!("{base_id}_{}", short_uuid_suffix(disambig))
            } else {
                base_id.clone()
            };
            if !used_ids.insert(quack_id.clone()) {
                let suffix = short_uuid_suffix(&raw.id);
                quack_id = format!("{base_id}_{suffix}");
                let mut n = 2usize;
                while !used_ids.insert(quack_id.clone()) {
                    quack_id = format!("{base_id}_{suffix}_{n}");
                    n += 1;
                }
            }
            let room = raw
                .room
                .as_deref()
                .map(|r| sanitize_text(r.trim(), 64))
                .filter(|r| !r.is_empty());
            let meta = KeelEntityMeta {
                raw_id: raw.id.clone(),
                raw_kind,
                quack_entity_id: quack_id.clone(),
                quack_domain: quack_domain.into(),
                friendly_name,
                room,
                hm_uuid: raw.hm_uuid.clone(),
                display_as,
                privileged: raw.privileged,
                controllable: raw.controllable.unwrap_or(!raw.read_only.unwrap_or(false)),
                read_only: raw.read_only.unwrap_or(false),
                capabilities: raw.capabilities.unwrap_or_default(),
            };
            let projected = project_keel_entity(
                &meta,
                &raw.state,
                raw.reachable,
                raw.power_gated_off.unwrap_or(false),
                raw.booting.unwrap_or(false),
                raw.confirmation.as_deref(),
                raw.pending_fields.as_deref().unwrap_or(&[]),
            );
            next_by_raw.insert(raw.id, quack_id.clone());
            next_by_quack.insert(quack_id.clone(), meta);
            next_states.insert(quack_id, projected.clone());
            entities_out.push(projected);
        }

        // Scenes (excluding hidden HomeKit trigger_owned automation scenes)
        let mut slug_counts: HashMap<String, usize> = HashMap::new();
        let visible_scenes: Vec<KeelSceneView> = map
            .scene_details
            .into_iter()
            .filter(|s| {
                s.action_set_type
                    .as_deref()
                    .is_none_or(|t| !t.eq_ignore_ascii_case("trigger_owned"))
            })
            .collect();
        for sc in &visible_scenes {
            let slug = scene_slug(&sc.name, sc.hm_uuid.as_deref());
            *slug_counts.entry(slug).or_insert(0) += 1;
        }
        for sc in visible_scenes {
            let Some(hm_uuid) = sc.hm_uuid.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let base = scene_slug(&sc.name, Some(hm_uuid));
            let mut scene_entity_id = if slug_counts.get(&base).copied().unwrap_or(0) > 1 {
                format!("scene.{base}_{}", short_uuid_suffix(hm_uuid))
            } else {
                format!("scene.{base}")
            };
            if !used_ids.insert(scene_entity_id.clone()) {
                scene_entity_id = format!("scene.{base}_{}", short_uuid_suffix(hm_uuid));
                used_ids.insert(scene_entity_id.clone());
            }
            let meta = KeelSceneMeta {
                quack_scene_id: scene_entity_id.clone(),
                hm_uuid: hm_uuid.to_string(),
                name: sanitize_text(sc.name.trim(), 128),
                executability: sc.executability,
                executable_target_count: sc.executable_target_count,
                unmanaged_target_count: sc.unmanaged_target_count,
                has_privileged_targets: sc.has_privileged_targets,
            };
            let ent = project_scene_entity(&meta);
            next_by_scene.insert(scene_entity_id.clone(), meta);
            next_states.insert(scene_entity_id, ent.clone());
            entities_out.push(ent);
        }

        // Presence + Guest Mode (`GET /v1/presence` — graceful fallback if unavailable)
        let pres_url = format!("{}/v1/presence", self.base_url);
        if let Ok(pres_resp) = self.client.get(&pres_url).bearer_auth(&token).send().await
            && pres_resp.status().is_success()
            && let Ok(pres) = pres_resp.json::<KeelPresenceSnapshot>().await
        {
            let pres_ents = project_presence_entities(
                &pres.people,
                pres.guests.guest_mode.active,
                pres.guests.guest_mode.expires_at.as_deref(),
                pres.guests.guest_mode.note.as_deref(),
            );
            for ent in pres_ents {
                if used_ids.insert(ent.entity_id.clone()) {
                    next_states.insert(ent.entity_id.clone(), ent.clone());
                    entities_out.push(ent);
                }
            }
        }

        {
            let mut cat = self.catalog.write().unwrap();
            cat.by_quack_id = next_by_quack;
            cat.by_raw_id = next_by_raw;
            cat.by_scene_id = next_by_scene;
            cat.last_states = next_states;
            cat.shadow_only = map.shadow_only;
            cat.map_revision = map.map_revision;
        }

        Ok(entities_out)
    }

    async fn ensure_catalog_loaded(&self) -> Result<(), String> {
        let empty = {
            let cat = self.catalog.read().unwrap();
            cat.by_quack_id.is_empty() && cat.by_scene_id.is_empty()
        };
        if empty {
            let _ = self.list_entities().await?;
        }
        Ok(())
    }

    async fn get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        let id = entity_id.trim();
        if id == KEEL_GUEST_MODE_ENTITY_ID || id.starts_with("person.") {
            let token = self.bearer()?;
            let url = format!("{}/v1/presence", self.base_url);
            let resp = self
                .client
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| format!("Keel GET /v1/presence error: {e}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let bytes = resp.bytes().await.unwrap_or_default();
                return Err(Self::format_http_error("GET /v1/presence", status, &bytes));
            }
            let pres: KeelPresenceSnapshot = resp
                .json()
                .await
                .map_err(|e| format!("Keel GET /v1/presence JSON decode: {e}"))?;
            let pres_ents = project_presence_entities(
                &pres.people,
                pres.guests.guest_mode.active,
                pres.guests.guest_mode.expires_at.as_deref(),
                pres.guests.guest_mode.note.as_deref(),
            );
            let mut cat = self.catalog.write().unwrap();
            for ent in &pres_ents {
                cat.last_states.insert(ent.entity_id.clone(), ent.clone());
            }
            return Ok(pres_ents.into_iter().find(|e| e.entity_id == id));
        }

        self.ensure_catalog_loaded().await?;
        if let Some(sc_meta) = self.catalog.read().unwrap().by_scene_id.get(id).cloned() {
            return Ok(Some(project_scene_entity(&sc_meta)));
        }
        let meta = self.catalog.read().unwrap().by_quack_id.get(id).cloned();
        let Some(meta) = meta else {
            return Ok(None);
        };
        let token = self.bearer()?;
        let url = format!("{}/v1/entities/{}", self.base_url, meta.raw_id);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| format!("Keel GET /v1/entities/{} error: {e}", meta.raw_id))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Keel GET /v1/entities/{} body: {e}", meta.raw_id))?;
        if !status.is_success() {
            return Err(Self::format_http_error(
                &format!("GET /v1/entities/{}", meta.raw_id),
                status,
                &bytes,
            ));
        }
        let raw: KeelEntityView = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Keel entity JSON decode: {e}"))?;
        let projected = project_keel_entity(
            &meta,
            &raw.state,
            raw.reachable,
            raw.power_gated_off.unwrap_or(false),
            raw.booting.unwrap_or(false),
            raw.confirmation.as_deref(),
            raw.pending_fields.as_deref().unwrap_or(&[]),
        );
        self.catalog
            .write()
            .unwrap()
            .last_states
            .insert(projected.entity_id.clone(), projected.clone());
        Ok(Some(projected))
    }

    async fn set_guest_mode(&self, action: &str, params: &Value) -> Result<HomeEntity, String> {
        let norm = action.trim().to_ascii_lowercase();
        let active = match norm.as_str() {
            "on" | "turn_on" => true,
            "off" | "turn_off" => false,
            "toggle" => {
                let cur = self.get_entity(KEEL_GUEST_MODE_ENTITY_ID).await?;
                cur.is_none_or(|e| e.state != "on")
            }
            _ => {
                return Err(format!(
                    "unsupported action '{action}' for Keel guest mode (use on/off/toggle)"
                ));
            }
        };
        let mut body = Map::new();
        body.insert("active".into(), json!(active));
        if let Some(ttl) = params
            .get("ttl_minutes")
            .and_then(|v| clamped_u64(v, 1, 525_600))
        {
            body.insert("ttl_minutes".into(), json!(ttl));
        }
        if let Some(note) = params
            .get("note")
            .and_then(Value::as_str)
            .map(|s| sanitize_text(s.trim(), 128))
            .filter(|s| !s.is_empty())
        {
            body.insert("note".into(), json!(note));
        }
        let token = self.bearer()?;
        let url = format!("{}/v1/presence/guest-mode", self.base_url);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&Value::Object(body))
            .send()
            .await
            .map_err(|e| format!("Keel POST /v1/presence/guest-mode error: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Keel POST /v1/presence/guest-mode body: {e}"))?;
        if !status.is_success() {
            return Err(Self::format_http_error(
                "POST /v1/presence/guest-mode",
                status,
                &bytes,
            ));
        }
        let pres: KeelPresenceSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Keel guest-mode response decode: {e}"))?;
        let ents = project_presence_entities(
            &pres.people,
            pres.guests.guest_mode.active,
            pres.guests.guest_mode.expires_at.as_deref(),
            pres.guests.guest_mode.note.as_deref(),
        );
        let guest_ent = ents
            .iter()
            .find(|e| e.entity_id == KEEL_GUEST_MODE_ENTITY_ID)
            .cloned()
            .ok_or("missing guest_mode entity in presence response")?;
        {
            let mut cat = self.catalog.write().unwrap();
            for ent in ents {
                cat.last_states.insert(ent.entity_id.clone(), ent);
            }
        }
        Ok(guest_ent)
    }

    async fn trigger_stateless(
        &self,
        meta: &KeelEntityMeta,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let button = params
            .get("button")
            .and_then(|v| clamped_u64(v, 1, 8))
            .unwrap_or(1) as u8;
        let press = params
            .get("press")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "single" | "double" | "long"))
            .unwrap_or_else(|| "single".into());
        let token = self.bearer()?;
        let url = format!("{}/v1/entities/{}/trigger", self.base_url, meta.raw_id);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({ "button": button, "press": press }))
            .send()
            .await
            .map_err(|e| format!("Keel POST /v1/entities/{}/trigger error: {e}", meta.raw_id))?;
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap_or_default();
        if !status.is_success() {
            return Err(Self::format_http_error(
                &format!("POST /v1/entities/{}/trigger", meta.raw_id),
                status,
                &bytes,
            ));
        }
        Ok(project_keel_entity(
            meta,
            &json!({ "button": button, "press": press }),
            true,
            false,
            false,
            Some("confirmed"),
            &[],
        ))
    }

    async fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let id = entity_id.trim();
        if id == KEEL_GUEST_MODE_ENTITY_ID {
            return self.set_guest_mode(action, params).await;
        }
        self.ensure_catalog_loaded().await?;
        let (meta, cached_state) = {
            let cat = self.catalog.read().unwrap();
            (
                cat.by_quack_id.get(id).cloned(),
                cat.last_states.get(id).cloned(),
            )
        };
        let meta = meta.ok_or_else(|| format!("Keel entity '{id}' not found"))?;
        if matches!(meta.raw_kind.as_str(), "stateless_switch" | "doorbell") {
            return self.trigger_stateless(&meta, params).await;
        }

        let patch = build_keel_write_patch(&meta, action, params, cached_state.as_ref())?;
        let token = self.bearer()?;
        let url = format!("{}/v1/entities/{}/set", self.base_url, meta.raw_id);
        let label = format!("POST /v1/entities/{}/set", meta.raw_id);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({ "patch": patch, "wait_ms": 0 }))
            .send()
            .await
            .map_err(|e| format!("Keel {label} error: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Keel {label} body read: {e}"))?;
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::ACCEPTED {
            return Err(Self::format_http_error(&label, status, &bytes));
        }
        let res: KeelSetResponse = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Keel {label} JSON decode: {e}"))?;
        let confirmation = res.confirmation.as_deref().unwrap_or(if status == reqwest::StatusCode::ACCEPTED {
            "pending"
        } else {
            "confirmed"
        });
        let pending_async = status == reqwest::StatusCode::ACCEPTED || confirmation != "confirmed";

        let mut observed = if let Some(raw_ent) = res.entity {
            project_keel_entity(
                &meta,
                &raw_ent.state,
                raw_ent.reachable,
                raw_ent.power_gated_off.unwrap_or(false),
                raw_ent.booting.unwrap_or(false),
                Some(confirmation),
                if !res.pending_fields.is_empty() {
                    &res.pending_fields
                } else {
                    raw_ent.pending_fields.as_deref().unwrap_or(&[])
                },
            )
        } else {
            cached_state.unwrap_or_else(|| {
                project_keel_entity(&meta, &json!({}), true, false, false, Some(confirmation), &res.pending_fields)
            })
        };

        if let Some(obj) = observed.attributes.as_object_mut() {
            if let Some(epoch) = res.write_epoch {
                obj.insert("write_epoch".into(), json!(epoch));
            }
            if pending_async {
                obj.insert(PENDING_ASYNC_CONFIRM_ATTR.into(), json!(true));
            }
        }
        if !pending_async {
            self.catalog
                .write()
                .unwrap()
                .last_states
                .insert(observed.entity_id.clone(), observed.clone());
        }
        Ok(observed)
    }

    async fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let id = scene_id.trim();
        self.ensure_catalog_loaded().await?;
        let meta = self
            .catalog
            .read()
            .unwrap()
            .by_scene_id
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Keel scene '{id}' not found"))?;
        let token = self.bearer()?;
        // INVARIANT: Always address Keel scenes by immutable hm_uuid (never display name).
        let url = format!("{}/v1/scenes/{}/activate", self.base_url, meta.hm_uuid);
        let label = format!("POST /v1/scenes/{}/activate", meta.hm_uuid);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .map_err(|e| format!("Keel {label} error: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Keel {label} body read: {e}"))?;
        if !status.is_success() {
            if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
                return Err(format!(
                    "Scene '{}' only targets native Apple HomeKit accessories not managed by Keel (use Apple Home or a Keel stateless_switch automation)",
                    meta.name
                ));
            }
            return Err(Self::format_http_error(&label, status, &bytes));
        }
        let res: KeelSceneActivateResponse = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Keel {label} JSON decode: {e}"))?;
        if !res.ok || res.executed.is_empty() {
            if !res.denied_privileged.is_empty() && res.failed.is_empty() {
                return Err(format!(
                    "Scene '{}' denied by policy ({} privileged target(s))",
                    meta.name,
                    res.denied_privileged.len()
                ));
            }
            if !res.failed.is_empty() {
                let details: Vec<String> = res
                    .failed
                    .iter()
                    .take(3)
                    .map(|item| {
                        let eid = item.get("entity_id").and_then(Value::as_str).unwrap_or("?");
                        let code = item.get("code").and_then(Value::as_str).unwrap_or("error");
                        format!("{eid}: {code}")
                    })
                    .collect();
                return Err(format!(
                    "Scene '{}' failed to activate (0 executed, {} failed: {})",
                    meta.name,
                    res.failed.len(),
                    details.join(", ")
                ));
            }
            return Err(format!(
                "Scene '{}' did not execute any targets (status: {})",
                meta.name,
                sanitize_text(&res.status, 32)
            ));
        }
        let mut ent = project_scene_entity(&meta);
        if let Some(obj) = ent.attributes.as_object_mut() {
            obj.insert("scene_status".into(), json!(sanitize_text(&res.status, 32)));
            obj.insert("executed_count".into(), json!(res.executed.len()));
            obj.insert(
                "skipped_unmanaged_count".into(),
                json!(res.skipped_unmanaged.len()),
            );
            obj.insert(
                "denied_privileged_count".into(),
                json!(res.denied_privileged.len()),
            );
            obj.insert("failed_count".into(), json!(res.failed.len()));
        }
        Ok(ent)
    }
}

// ---- Real-Time SSE Event Stream (`GET /v1/events`) ------------------------------------------

/// High-level event emitted by Keel's `GET /v1/events` SSE listener.
#[derive(Debug, Clone)]
pub enum KeelStreamEvent {
    EntityUpdated(HomeEntity),
    PresenceUpdated(Vec<HomeEntity>),
    ResyncRequired { reason: String },
}

struct KeelEventStreamConfig {
    base_url: String,
    tls_pin_sha256: Option<String>,
    allow_loopback: bool,
    token_provider: KeelTokenProvider,
    catalog: Arc<RwLock<KeelCatalogCache>>,
}

/// Incremental RFC 8895 / WHATWG Server-Sent Events parser with strict line and event byte caps.
#[derive(Debug, Default)]
pub struct SseFrameParser {
    buf: Vec<u8>,
    event_name: String,
    event_id: Option<String>,
    data_lines: Vec<String>,
    data_bytes: usize,
}

/// One parsed SSE message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub id: Option<String>,
    pub event: String,
    pub data: String,
}

impl SseFrameParser {
    /// Feed incoming bytes and return every complete SSE frame delimited by a blank line.
    /// Fails closed if an unterminated line exceeds [`MAX_SSE_LINE_BYTES`] or accumulated
    /// event data exceeds [`MAX_SSE_EVENT_BYTES`].
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, String> {
        let mut frames = Vec::new();
        for &b in bytes {
            self.buf.push(b);
            if b != b'\n' {
                if self.buf.len() > MAX_SSE_LINE_BYTES {
                    return Err(format!(
                        "SSE line exceeded {MAX_SSE_LINE_BYTES} byte safety cap"
                    ));
                }
                continue;
            }
            let mut line = std::mem::take(&mut self.buf);
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            let text = String::from_utf8_lossy(&line);
            if text.is_empty() {
                if !self.data_lines.is_empty() || !self.event_name.is_empty() {
                    let event = if self.event_name.is_empty() {
                        "message".to_string()
                    } else {
                        std::mem::take(&mut self.event_name)
                    };
                    let data = self.data_lines.join("\n");
                    self.data_lines.clear();
                    self.data_bytes = 0;
                    frames.push(SseFrame {
                        id: self.event_id.clone(),
                        event,
                        data,
                    });
                }
                continue;
            }
            if text.starts_with(':') {
                continue;
            }
            let (field, value) = match text.split_once(':') {
                Some((f, rest)) => (f, rest.strip_prefix(' ').unwrap_or(rest)),
                None => (text.as_ref(), ""),
            };
            match field {
                "event" => self.event_name = value.to_string(),
                "id" => {
                    if !value.contains('\0') {
                        self.event_id = Some(value.to_string());
                    }
                }
                "data" => {
                    self.data_bytes = self.data_bytes.saturating_add(value.len() + 1);
                    if self.data_bytes > MAX_SSE_EVENT_BYTES {
                        return Err(format!(
                            "SSE event data exceeded {MAX_SSE_EVENT_BYTES} byte safety cap"
                        ));
                    }
                    self.data_lines.push(value.to_string());
                }
                _ => {}
            }
        }
        Ok(frames)
    }
}

fn translate_sse_frame(
    frame: &SseFrame,
    catalog: &RwLock<KeelCatalogCache>,
    last_daemon_started_at: &mut Option<String>,
) -> Option<KeelStreamEvent> {
    match frame.event.as_str() {
        "hello" => {
            if let Ok(hello) = serde_json::from_str::<KeelSseHello>(&frame.data) {
                let restarted = match (
                    last_daemon_started_at.as_deref(),
                    hello.daemon_started_at.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(prev), Some(curr)) => prev != curr,
                    _ => false,
                };
                if let Some(started) = hello.daemon_started_at.filter(|s| !s.is_empty()) {
                    *last_daemon_started_at = Some(started);
                }
                if hello.resync_required || restarted {
                    return Some(KeelStreamEvent::ResyncRequired {
                        reason: if restarted {
                            "daemon_restarted".into()
                        } else {
                            "hello_resync_required".into()
                        },
                    });
                }
            }
            None
        }
        "entity_changed" => {
            let ev = serde_json::from_str::<KeelSseEntityChanged>(&frame.data).ok()?;
            // INVARIANT: Do not clobber optimistic/cached UI state with intermediate
            // unconfirmed (`pending` / `booting`) frames while the device remains reachable;
            // allow offline transitions (`reachable == false`) and confirmed readbacks through.
            if ev.reachable && matches!(ev.confirmation.as_deref(), Some("pending" | "booting")) {
                return None;
            }
            let meta = {
                let cat = catalog.read().unwrap();
                cat.by_raw_id
                    .get(&ev.entity_id)
                    .and_then(|qid| cat.by_quack_id.get(qid))
                    .cloned()
            };
            let Some(meta) = meta else {
                return Some(KeelStreamEvent::ResyncRequired {
                    reason: format!("unknown_entity:{}", ev.entity_id),
                });
            };
            let projected = project_keel_entity(
                &meta,
                &ev.state,
                ev.reachable,
                ev.power_gated_off,
                ev.booting,
                ev.confirmation.as_deref(),
                &ev.pending_fields,
            );
            catalog
                .write()
                .unwrap()
                .last_states
                .insert(projected.entity_id.clone(), projected.clone());
            Some(KeelStreamEvent::EntityUpdated(projected))
        }
        "presence_changed" => {
            let ev = serde_json::from_str::<KeelSsePresenceChanged>(&frame.data).ok()?;
            let ents = project_presence_entities(
                &ev.people,
                ev.guest_mode_active,
                ev.guest_mode_expires_at.as_deref(),
                None,
            );
            {
                let mut cat = catalog.write().unwrap();
                for ent in &ents {
                    cat.last_states.insert(ent.entity_id.clone(), ent.clone());
                }
            }
            Some(KeelStreamEvent::PresenceUpdated(ents))
        }
        "map_updated" => Some(KeelStreamEvent::ResyncRequired {
            reason: "map_updated".into(),
        }),
        "resync_required" => Some(KeelStreamEvent::ResyncRequired {
            reason: "resync_required".into(),
        }),
        "stateless_event" => {
            tracing::debug!(data = %frame.data, "keel stateless_event received");
            None
        }
        _ => None,
    }
}

fn pause_atomic(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(100)));
    }
    !stop.load(Ordering::Acquire)
}

fn run_keel_sse_listener(
    cfg: KeelEventStreamConfig,
    on_event: Arc<dyn Fn(KeelStreamEvent) + Send + Sync>,
    stop: Arc<AtomicBool>,
) {
    let Ok(client) = build_keel_checked_client(
        &cfg.base_url,
        cfg.tls_pin_sha256.as_deref(),
        cfg.allow_loopback,
        None,
    ) else {
        tracing::warn!(url = %cfg.base_url, "keel_home_sse: invalid client config; listener off");
        return;
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };

    let mut backoff_secs = 2u64;
    let mut last_event_id: Option<String> = None;
    let mut last_daemon_started_at: Option<String> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let token = match (cfg.token_provider)() {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            Ok(_) => {
                if !pause_atomic(Duration::from_secs(10), &stop) {
                    return;
                }
                continue;
            }
            Err(err) => {
                tracing::debug!(error = %err, "keel_home_sse token unavailable");
                if !pause_atomic(Duration::from_secs(15), &stop) {
                    return;
                }
                continue;
            }
        };

        let started = Instant::now();
        let res = rt.block_on(keel_sse_session(
            &client,
            &cfg.base_url,
            &token,
            &mut last_event_id,
            &mut last_daemon_started_at,
            &cfg.catalog,
            &on_event,
            &stop,
        ));
        match res {
            Ok(()) => return,
            Err(why) => {
                if started.elapsed() >= Duration::from_secs(30) {
                    backoff_secs = 2;
                }
                tracing::info!(reason = %why, "keel_home_sse disconnected; retrying");
            }
        }
        if !pause_atomic(Duration::from_secs(backoff_secs), &stop) {
            return;
        }
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

async fn keel_sse_session(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    last_event_id: &mut Option<String>,
    last_daemon_started_at: &mut Option<String>,
    catalog: &RwLock<KeelCatalogCache>,
    on_event: &Arc<dyn Fn(KeelStreamEvent) + Send + Sync>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let url = format!("{base_url}/v1/events?topics=entities,presence,map");
    let mut req = client
        .get(&url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "text/event-stream");
    if let Some(id) = last_event_id.as_deref() {
        req = req.header("Last-Event-ID", id);
    }
    let mut resp = tokio::time::timeout(SSE_CONNECT_HEADER_TIMEOUT, req.send())
        .await
        .map_err(|_| "connect GET /v1/events timed out waiting for response headers".to_string())?
        .map_err(|e| format!("connect GET /v1/events: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GET /v1/events HTTP {}", resp.status().as_u16()));
    }
    tracing::info!("keel_home_sse: subscribed to Keel /v1/events");

    let mut parser = SseFrameParser::default();
    let mut last_rx = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let chunk = match tokio::time::timeout(Duration::from_millis(250), resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                last_rx = Instant::now();
                bytes
            }
            Ok(Ok(None)) => return Err("Keel SSE stream closed by server".into()),
            Ok(Err(e)) => return Err(format!("Keel SSE read error: {e}")),
            Err(_) => {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if last_rx.elapsed() >= SSE_READ_TIMEOUT {
                    return Err("Keel SSE stream timed out waiting for keepalive/event".into());
                }
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let frames = parser.push(&chunk)?;
        for frame in frames {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(id) = frame.id.as_ref() {
                *last_event_id = Some(id.clone());
            }
            if let Some(ev) = translate_sse_frame(&frame, catalog, last_daemon_started_at) {
                on_event(ev);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct MockRouteResponse {
        status: u16,
        content_type: &'static str,
        body: String,
    }

    struct CapturedRequest {
        method: String,
        path: String,
        auth: Option<String>,
        has_origin: bool,
        last_event_id: Option<String>,
        body: String,
    }

    async fn spawn_mock_keel_server(
        handler: Arc<dyn Fn(&CapturedRequest) -> MockRouteResponse + Send + Sync>,
    ) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                let cap = Arc::clone(&cap_clone);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let mut auth = None;
                    let mut has_origin = false;
                    let mut last_event_id = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vl = v.trim().to_string();
                            if kl == "authorization" {
                                auth = Some(vl);
                            } else if kl == "origin" {
                                has_origin = true;
                            } else if kl == "last-event-id" {
                                last_event_id = Some(vl);
                            }
                        }
                    }
                    let req = CapturedRequest {
                        method,
                        path,
                        auth,
                        has_origin,
                        last_event_id,
                        body: body.to_string(),
                    };
                    let resp = handler(&req);
                    cap.lock().unwrap().push(req);
                    let reason = match resp.status {
                        200 => "OK",
                        202 => "Accepted",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        409 => "Conflict",
                        422 => "Unprocessable Entity",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let wire = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.status,
                        resp.content_type,
                        resp.body.len(),
                        resp.body
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), captured)
    }

    fn sample_keel_map_json() -> String {
        json!({
            "home_name": "Example Home",
            "hk_truth_synced": true,
            "map_revision": 7,
            "shadow_only": false,
            "rooms": ["Kitchen", "Living Room", "Garage"],
            "scenes": ["Good Night", "Movie Night"],
            "scene_details": [
                {
                    "hm_uuid": "SCENE-GOOD-NIGHT-1111",
                    "name": "Good Night",
                    "action_set_type": "user_defined",
                    "action_count": 3,
                    "executability": "partial",
                    "executable_target_count": 2,
                    "unmanaged_target_count": 1,
                    "has_privileged_targets": false
                },
                {
                    "hm_uuid": "SCENE-DUP-AAAA",
                    "name": "Morning",
                    "action_set_type": "user_defined",
                    "action_count": 1,
                    "executability": "full"
                },
                {
                    "hm_uuid": "SCENE-DUP-BBBB",
                    "name": "Morning",
                    "action_set_type": "user_defined",
                    "action_count": 1,
                    "executability": "native_hk_only"
                },
                {
                    "hm_uuid": "SCENE-HIDDEN-TRIG",
                    "name": "Hidden Trigger",
                    "action_set_type": "trigger_owned",
                    "action_count": 1,
                    "executability": "full"
                }
            ],
            "entities": [
                {
                    "id": "living_lamp",
                    "name": "Living Lamp",
                    "room": "Living Room",
                    "kind": "light",
                    "hm_uuid": "ACC-LIGHT-0001",
                    "privileged": false,
                    "reachable": true,
                    "state": { "on": true, "brightness": 75, "color_temp_mired": 250, "hue": 240.0, "saturation": 100.0 },
                    "controllable": true,
                    "read_only": false,
                    "capabilities": {
                        "supports_brightness": true,
                        "supports_color": true,
                        "supports_color_temp": true,
                        "min_mired": 140,
                        "max_mired": 500
                    }
                },
                {
                    "id": "kitchen_relay",
                    "name": "Kitchen Ceiling",
                    "room": "Kitchen",
                    "kind": "switch",
                    "display_as": "light",
                    "hm_uuid": "ACC-SW-LIGHT-0002",
                    "privileged": false,
                    "reachable": true,
                    "state": { "on": false },
                    "controllable": true,
                    "read_only": false,
                    "capabilities": {}
                },
                {
                    "id": "living_ac",
                    "name": "Living AC",
                    "room": "Living Room",
                    "kind": "heater_cooler",
                    "hm_uuid": "ACC-AC-0003",
                    "privileged": false,
                    "reachable": true,
                    "state": { "active": false, "mode": "cool", "current_c": 24.5, "target_c": 22.0, "swing": true, "fan_mode": "medium" },
                    "controllable": true,
                    "read_only": false,
                    "capabilities": {
                        "min_c": 16.0,
                        "max_c": 30.0,
                        "temp_step": 1.0,
                        "hvac_modes": ["off", "cool", "heat", "auto"],
                        "supports_swing": true,
                        "supports_fan_speed": true,
                        "fan_modes": ["auto", "low", "medium", "high"],
                        "power_model": "separate_active"
                    }
                },
                {
                    "id": "ceiling_fan",
                    "name": "Bedroom Fan",
                    "room": "Bedroom",
                    "kind": "fan",
                    "hm_uuid": "ACC-FAN-0004",
                    "privileged": false,
                    "reachable": true,
                    "power_gated_off": true,
                    "state": { "active": false, "rotation_speed": 0 },
                    "controllable": true,
                    "read_only": false,
                    "capabilities": {
                        "supports_speed": true,
                        "speed_levels": 5,
                        "supports_swing": false
                    }
                },
                {
                    "id": "main_garage",
                    "name": "Main Garage",
                    "room": "Garage",
                    "kind": "garage_door",
                    "hm_uuid": "ACC-GARAGE-0005",
                    "privileged": true,
                    "reachable": true,
                    "state": { "current_state": "closed" },
                    "controllable": true,
                    "capabilities": { "supports_position": false, "device_class": "garage" }
                },
                {
                    "id": "legacy_scene_btn",
                    "name": "Legacy Scene Trigger",
                    "room": "Living Room",
                    "kind": "stateless_switch",
                    "reachable": true,
                    "state": {},
                    "controllable": true,
                    "capabilities": { "buttons": 2, "press_types": ["single", "double", "long"] }
                }
            ]
        })
        .to_string()
    }

    #[test]
    fn keel_url_rejects_non_loopback_plain_http_and_bad_pin() {
        let err = build_keel_checked_client(
            "http://192.0.2.10:7421",
            None,
            true,
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
        assert!(err.contains("loopback"), "unexpected err: {err}");

        let bad_pin = build_keel_checked_client(
            "https://192.0.2.10:7421",
            Some("deadbeef"),
            false,
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
        assert!(bad_pin.contains("64-character"), "unexpected err: {bad_pin}");
    }

    #[test]
    fn pinned_leaf_cert_verifier_accepts_exact_pin_and_rejects_mismatch() {
        let fake_der = b"synthetic-leaf-certificate-der-bytes-for-pin-check";
        let expected = sha256_hex(fake_der);
        let verifier = PinnedLeafCertVerifier::new(&expected).unwrap();
        let cert = CertificateDer::from(fake_der.as_slice());
        let server_name = ServerName::try_from("keel.example").unwrap();
        assert!(
            verifier
                .verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );
        let wrong = CertificateDer::from(b"tampered-leaf-cert".as_slice());
        assert!(
            verifier
                .verify_server_cert(&wrong, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );
    }

    #[test]
    fn keel_adapter_maps_capabilities_display_as_writes_scenes_and_guest_mode() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (base_url, captured) = rt.block_on(spawn_mock_keel_server(Arc::new(|req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/map?include=capabilities") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: sample_keel_map_json(),
                },
                ("GET", "/v1/presence") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "people": [
                            { "id": "alex", "name": "Alex", "role": "resident", "status": "home", "present": true },
                            { "id": "sam", "name": "Sam", "role": "resident", "status": "away", "present": false }
                        ],
                        "guests": {
                            "guest_mode": { "active": false, "expires_at": null, "note": null }
                        }
                    })
                    .to_string(),
                },
                ("POST", "/v1/entities/kitchen_relay/set") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "entity_id": "kitchen_relay",
                        "write_epoch": 1,
                        "confirmation": "confirmed",
                        "pending_fields": [],
                        "entity": {
                            "id": "kitchen_relay",
                            "name": "Kitchen Ceiling",
                            "room": "Kitchen",
                            "kind": "switch",
                            "display_as": "light",
                            "reachable": true,
                            "state": { "on": true }
                        }
                    })
                    .to_string(),
                },
                ("POST", "/v1/entities/ceiling_fan/set") => MockRouteResponse {
                    status: 202,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "entity_id": "ceiling_fan",
                        "write_epoch": 2,
                        "confirmation": "booting",
                        "pending_fields": ["active", "rotation_speed"],
                        "entity": {
                            "id": "ceiling_fan",
                            "name": "Bedroom Fan",
                            "room": "Bedroom",
                            "kind": "fan",
                            "reachable": true,
                            "power_gated_off": false,
                            "booting": true,
                            "state": { "active": false, "rotation_speed": 0 }
                        }
                    })
                    .to_string(),
                },
                ("POST", "/v1/entities/living_ac/set") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "entity_id": "living_ac",
                        "write_epoch": 3,
                        "confirmation": "confirmed",
                        "pending_fields": [],
                        "entity": {
                            "id": "living_ac",
                            "name": "Living AC",
                            "room": "Living Room",
                            "kind": "heater_cooler",
                            "reachable": true,
                            "state": { "active": true, "mode": "cool", "current_c": 24.5, "target_c": 22.0 }
                        }
                    })
                    .to_string(),
                },
                ("POST", "/v1/entities/main_garage/set") => MockRouteResponse {
                    status: 403,
                    content_type: "application/json",
                    body: json!({ "code": "policy_denied", "error": "privileged entity blocked" }).to_string(),
                },
                ("POST", "/v1/entities/legacy_scene_btn/trigger") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({ "ok": true }).to_string(),
                },
                ("POST", "/v1/scenes/SCENE-GOOD-NIGHT-1111/activate") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "scene_uuid": "SCENE-GOOD-NIGHT-1111",
                        "scene_name": "Good Night",
                        "status": "partial",
                        "executed": [{ "entity_id": "living_lamp" }],
                        "skipped_unmanaged": [{ "accessory_name": "Legacy Strip" }],
                        "denied_privileged": [],
                        "failed": []
                    })
                    .to_string(),
                },
                ("POST", "/v1/scenes/SCENE-DUP-BBBB/activate") => MockRouteResponse {
                    status: 422,
                    content_type: "application/json",
                    body: json!({ "code": "unmanaged_only", "error": "native hk only" }).to_string(),
                },
                ("POST", "/v1/presence/guest-mode") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "people": [
                            { "id": "alex", "name": "Alex", "role": "resident", "status": "home", "present": true }
                        ],
                        "guests": {
                            "guest_mode": { "active": true, "expires_at": "2026-12-24T20:00:00Z", "note": "Dinner" }
                        }
                    })
                    .to_string(),
                },
                _ => MockRouteResponse {
                    status: 404,
                    content_type: "application/json",
                    body: json!({ "code": "not_found", "error": "route not mocked" }).to_string(),
                },
            }
        })));

        let test_token = ["keel", "display", "test", "tok"].join("-");
        let adapter = KeelHomeAdapter::new(
            base_url,
            test_token.clone(),
            None,
            Some(Duration::from_secs(3)),
            true,
        )
        .unwrap();

        let ents = adapter.try_list_entities().expect("list keel entities");
        // Hidden trigger_owned scene must be excluded; duplicate "Morning" disambiguated by hm_uuid.
        assert!(!ents.iter().any(|e| e.friendly_name == "Hidden Trigger"));
        let morning_scenes: Vec<&HomeEntity> = ents
            .iter()
            .filter(|e| e.domain == "scene" && e.friendly_name == "Morning")
            .collect();
        assert_eq!(morning_scenes.len(), 2);
        assert_ne!(morning_scenes[0].entity_id, morning_scenes[1].entity_id);

        // Light projection: mired 250 -> 4000 K, brightness_pct 75, hs_color + rgb_color
        let lamp = ents.iter().find(|e| e.entity_id == "light.living_lamp").unwrap();
        assert_eq!(lamp.state, "on");
        assert_eq!(lamp.attributes["brightness_pct"], 75);
        assert_eq!(lamp.attributes["color_temp_kelvin"], 4000);
        assert_eq!(lamp.attributes["area_name"], "Living Room");
        assert_eq!(lamp.attributes[HM_UUID_ATTR], "ACC-LIGHT-0001");

        // Switch with display_as = "light" projects as Quack light, but sends `"on": true` on wire!
        let kitchen = ents.iter().find(|e| e.entity_id == "light.kitchen_relay").unwrap();
        assert_eq!(kitchen.domain, "light");
        assert_eq!(kitchen.attributes["supported_color_modes"], json!(["onoff"]));
        let kitchen_after = adapter
            .set_entity("light.kitchen_relay", "on", &json!({ "brightness_pct": 50 }))
            .expect("switch-as-light write");
        assert_eq!(kitchen_after.state, "on");
        assert!(kitchen_after.attributes.get(PENDING_ASYNC_CONFIRM_ATTR).is_none());

        // HeaterCooler with active=false projects state="off" while keeping target/current temps
        let ac = ents.iter().find(|e| e.entity_id == "climate.living_ac").unwrap();
        assert_eq!(ac.state, "off");
        assert_eq!(ac.attributes["temperature"], 22.0);
        assert_eq!(ac.attributes["current_temperature"], 24.5);
        assert_eq!(ac.attributes["swing_modes"], json!(["off", "on"]));
        let ac_on = adapter
            .set_entity("climate.living_ac", "set_hvac_mode", &json!({ "hvac_mode": "cool" }))
            .expect("heater_cooler set_hvac_mode");
        assert_eq!(ac_on.state, "cool");

        // Power-gated fan: resting OFF & reachable, write returns 202 booting -> PENDING_ASYNC_CONFIRM_ATTR
        let fan = ents.iter().find(|e| e.entity_id == "fan.ceiling_fan").unwrap();
        assert_eq!(fan.state, "off");
        assert_eq!(fan.attributes["power_gated_off"], true);
        let fan_boot = adapter
            .set_entity("fan.ceiling_fan", "set_percentage", &json!({ "percentage": 60 }))
            .expect("fan 202 booting");
        assert_eq!(fan_boot.attributes[PENDING_ASYNC_CONFIRM_ATTR], true);

        // Garage door preserves device_class="garage" and surfaces 403 policy_denied cleanly
        let garage = ents.iter().find(|e| e.entity_id == "cover.main_garage").unwrap();
        assert_eq!(garage.device_class, "garage");
        let denied = adapter
            .set_entity("cover.main_garage", "open", &json!({}))
            .unwrap_err();
        assert!(denied.contains("policy"), "got: {denied}");

        // Stateless switch routes to POST /v1/entities/{id}/trigger
        let _ = adapter
            .set_entity("button.legacy_scene_btn", "on", &json!({ "button": 2, "press": "double" }))
            .expect("stateless trigger");

        // Scene activation addresses Keel by hm_uuid and preserves scene entity_id + partial metadata
        let good_night = adapter
            .activate_scene("scene.good_night")
            .expect("activate partial scene");
        assert_eq!(good_night.entity_id, "scene.good_night");
        assert_eq!(good_night.attributes["scene_status"], "partial");
        assert_eq!(good_night.attributes["skipped_unmanaged_count"], 1);

        // Native-HK-only scene surfaces clear 422 message
        let hk_only_id = morning_scenes
            .iter()
            .find(|s| s.attributes[HM_UUID_ATTR] == "SCENE-DUP-BBBB")
            .unwrap()
            .entity_id
            .clone();
        let hk_err = adapter.activate_scene(&hk_only_id).unwrap_err();
        assert!(hk_err.contains("HomeKit"), "got: {hk_err}");

        // Presence + Guest Mode (`ttl_minutes` wire field!)
        let alex = ents.iter().find(|e| e.entity_id == "person.alex").unwrap();
        assert_eq!(alex.state, "home");
        let sam = ents.iter().find(|e| e.entity_id == "person.sam").unwrap();
        assert_eq!(sam.state, "away");
        let guest_on = adapter
            .set_entity(
                KEEL_GUEST_MODE_ENTITY_ID,
                "on",
                &json!({ "ttl_minutes": 180, "note": "Dinner" }),
            )
            .expect("guest mode on");
        assert_eq!(guest_on.state, "on");

        // Verify wire details: zero Origin headers, Bearer auth, exact wire patches!
        let expected_auth = format!("Bearer {test_token}");
        let reqs = captured.lock().unwrap();
        assert!(reqs.iter().all(|r| !r.has_origin));
        assert!(reqs.iter().all(|r| r.auth.as_deref() == Some(expected_auth.as_str())));

        let relay_req = reqs.iter().find(|r| r.path == "/v1/entities/kitchen_relay/set").unwrap();
        let relay_body: Value = serde_json::from_str(&relay_req.body).unwrap();
        assert_eq!(relay_body["patch"], json!({ "on": true }));

        let fan_req = reqs.iter().find(|r| r.path == "/v1/entities/ceiling_fan/set").unwrap();
        let fan_body: Value = serde_json::from_str(&fan_req.body).unwrap();
        assert_eq!(fan_body["patch"], json!({ "active": true, "rotation_speed": 60 }));

        let ac_req = reqs.iter().find(|r| r.path == "/v1/entities/living_ac/set").unwrap();
        let ac_body: Value = serde_json::from_str(&ac_req.body).unwrap();
        assert_eq!(ac_body["patch"], json!({ "active": true, "mode": "cool" }));

        let guest_req = reqs.iter().find(|r| r.path == "/v1/presence/guest-mode").unwrap();
        let guest_body: Value = serde_json::from_str(&guest_req.body).unwrap();
        assert_eq!(
            guest_body,
            json!({ "active": true, "ttl_minutes": 180, "note": "Dinner" })
        );
    }

    #[test]
    fn sse_parser_and_translator_handle_entity_presence_and_resync() {
        let mut parser = SseFrameParser::default();
        let stream = concat!(
            ": keepalive\n\n",
            "id: 1\nevent: hello\ndata: {\"seq\":1,\"resync_required\":false}\n\n",
            "id: 2\nevent: entity_changed\ndata: {\"entity_id\":\"living_lamp\",\"state\":{\"on\":false},\"reachable\":true,\"power_gated_off\":false,\"booting\":false,\"confirmation\":\"confirmed\",\"pending_fields\":[]}\n\n",
            "id: 3\nevent: presence_changed\ndata: {\"guest_mode_active\":true,\"people\":[{\"id\":\"alex\",\"name\":\"Alex\",\"role\":\"resident\",\"status\":\"home\",\"present\":true}]}\n\n",
            "id: 4\nevent: resync_required\ndata: {\"reason\":\"lagged\"}\n\n"
        );
        let frames = parser.push(stream.as_bytes()).unwrap();
        assert_eq!(frames.len(), 4);

        let catalog = RwLock::new(KeelCatalogCache::default());
        {
            let mut cat = catalog.write().unwrap();
            cat.by_raw_id
                .insert("living_lamp".into(), "light.living_lamp".into());
            cat.by_quack_id.insert(
                "light.living_lamp".into(),
                KeelEntityMeta {
                    raw_id: "living_lamp".into(),
                    raw_kind: "light".into(),
                    quack_entity_id: "light.living_lamp".into(),
                    quack_domain: "light".into(),
                    friendly_name: "Living Lamp".into(),
                    room: Some("Living Room".into()),
                    hm_uuid: Some("ACC-LIGHT-0001".into()),
                    display_as: None,
                    privileged: false,
                    controllable: true,
                    read_only: false,
                    capabilities: KeelCapabilities::default(),
                },
            );
        }

        let mut started_at = None;
        assert!(translate_sse_frame(&frames[0], &catalog, &mut started_at).is_none());
        match translate_sse_frame(&frames[1], &catalog, &mut started_at).unwrap() {
            KeelStreamEvent::EntityUpdated(ent) => {
                assert_eq!(ent.entity_id, "light.living_lamp");
                assert_eq!(ent.state, "off");
                assert_eq!(ent.attributes["area_name"], "Living Room");
                assert!(ent.attributes.get(PENDING_ASYNC_CONFIRM_ATTR).is_none());
            }
            other => panic!("expected EntityUpdated, got {other:?}"),
        }
        match translate_sse_frame(&frames[2], &catalog, &mut started_at).unwrap() {
            KeelStreamEvent::PresenceUpdated(ents) => {
                assert!(ents.iter().any(|e| e.entity_id == "person.alex" && e.state == "home"));
                assert!(ents.iter().any(|e| e.entity_id == KEEL_GUEST_MODE_ENTITY_ID && e.state == "on"));
            }
            other => panic!("expected PresenceUpdated, got {other:?}"),
        }
        match translate_sse_frame(&frames[3], &catalog, &mut started_at).unwrap() {
            KeelStreamEvent::ResyncRequired { reason } => assert_eq!(reason, "resync_required"),
            other => panic!("expected ResyncRequired, got {other:?}"),
        }
    }

    #[test]
    fn keel_sse_listener_receives_live_events_and_sends_last_event_id_on_reconnect() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let sse_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sse_calls_h = Arc::clone(&sse_calls);
        let (base_url, captured) = rt.block_on(spawn_mock_keel_server(Arc::new(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/map?include=capabilities") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: sample_keel_map_json(),
                },
                ("GET", "/v1/presence") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({ "people": [], "guests": { "guest_mode": { "active": false } } })
                        .to_string(),
                },
                ("GET", path) if path.starts_with("/v1/events") => {
                    let n = sse_calls_h.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        MockRouteResponse {
                            status: 200,
                            content_type: "text/event-stream",
                            body: concat!(
                                "id: 10\nevent: entity_changed\ndata: {\"entity_id\":\"living_lamp\",\"state\":{\"on\":false,\"brightness\":0},\"reachable\":true,\"power_gated_off\":false,\"booting\":false,\"confirmation\":\"confirmed\",\"pending_fields\":[]}\n\n",
                                "id: 11\nevent: presence_changed\ndata: {\"guest_mode_active\":true,\"people\":[{\"id\":\"alex\",\"name\":\"Alex\",\"role\":\"resident\",\"status\":\"home\",\"present\":true}]}\n\n"
                            )
                            .to_string(),
                        }
                    } else {
                        MockRouteResponse {
                            status: 200,
                            content_type: "text/event-stream",
                            body: "id: 12\nevent: map_updated\ndata: {\"map_revision\":8}\n\n"
                                .to_string(),
                        }
                    }
                }
                _ => MockRouteResponse {
                    status: 404,
                    content_type: "application/json",
                    body: "{}".into(),
                },
            }
        })));

        let test_token = ["keel", "sse", "test", "tok"].join("-");
        let adapter = KeelHomeAdapter::new(
            base_url,
            test_token,
            None,
            Some(Duration::from_secs(3)),
            true,
        )
        .unwrap();
        // Bootstrap catalog so entity_changed knows living_lamp metadata
        let _ = adapter.try_list_entities().unwrap();

        let (ev_tx, ev_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = adapter
            .spawn_event_listener(
                Arc::new(move |ev| {
                    let _ = ev_tx.send(ev);
                }),
                Arc::clone(&stop),
            )
            .unwrap();

        let mut saw_entity = false;
        let mut saw_presence = false;
        let mut saw_resync = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !(saw_entity && saw_presence && saw_resync) {
            if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    KeelStreamEvent::EntityUpdated(e)
                        if e.entity_id == "light.living_lamp" && e.state == "off" =>
                    {
                        saw_entity = true;
                    }
                    KeelStreamEvent::PresenceUpdated(ents)
                        if ents.iter().any(|e| e.entity_id == KEEL_GUEST_MODE_ENTITY_ID && e.state == "on") =>
                    {
                        saw_presence = true;
                    }
                    KeelStreamEvent::ResyncRequired { reason } if reason == "map_updated" => {
                        saw_resync = true;
                    }
                    _ => {}
                }
            }
        }
        stop.store(true, Ordering::Release);
        let _ = handle.join();

        assert!(saw_entity, "expected live entity_changed SSE update");
        assert!(saw_presence, "expected live presence_changed SSE update");
        assert!(saw_resync, "expected map_updated resync after reconnect");
        let reqs = captured.lock().unwrap();
        let sse_reqs: Vec<&CapturedRequest> = reqs
            .iter()
            .filter(|r| r.path.starts_with("/v1/events"))
            .collect();
        assert!(sse_reqs.len() >= 2, "expected reconnect SSE call");
        assert_eq!(sse_reqs[1].last_event_id.as_deref(), Some("11"));
    }

    #[test]
    fn keel_security_and_edge_case_regressions() {
        // 1. Production HTTPS without tls_pin_sha256 MUST fail closed, and userinfo/query rejected.
        let no_pin = build_keel_checked_client(
            "https://192.0.2.10:7421",
            None,
            false,
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
        assert!(no_pin.contains("tls_pin_sha256"), "got: {no_pin}");

        let userinfo = build_keel_checked_client(
            "https://u:p@192.0.2.10:7421",
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
            false,
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
        assert!(userinfo.contains("userinfo"), "got: {userinfo}");

        // 2. Oversized SSE lines and events fail closed.
        let mut line_parser = SseFrameParser::default();
        let huge_line = vec![b'a'; MAX_SSE_LINE_BYTES + 16];
        assert!(line_parser.push(&huge_line).is_err());

        let mut ev_parser = SseFrameParser::default();
        let chunk = format!("data: {}\n", "x".repeat(4096));
        let mut exceeded = false;
        for _ in 0..80 {
            if ev_parser.push(chunk.as_bytes()).is_err() {
                exceeded = true;
                break;
            }
        }
        assert!(exceeded, "expected SSE event byte cap to trip");

        // 3. Intermediate pending/booting SSE entity_changed frames must NOT clobber cache.
        let catalog = RwLock::new(KeelCatalogCache::default());
        {
            let mut cat = catalog.write().unwrap();
            cat.by_raw_id.insert("fan1".into(), "fan.fan1".into());
            cat.by_quack_id.insert(
                "fan.fan1".into(),
                KeelEntityMeta {
                    raw_id: "fan1".into(),
                    raw_kind: "fan".into(),
                    quack_entity_id: "fan.fan1".into(),
                    quack_domain: "fan".into(),
                    friendly_name: "Fan 1".into(),
                    room: None,
                    hm_uuid: None,
                    display_as: None,
                    privileged: false,
                    controllable: true,
                    read_only: false,
                    capabilities: KeelCapabilities::default(),
                },
            );
        }
        let pending_frame = SseFrame {
            id: Some("1".into()),
            event: "entity_changed".into(),
            data: json!({
                "entity_id": "fan1",
                "state": { "active": false },
                "reachable": true,
                "power_gated_off": false,
                "booting": true,
                "confirmation": "booting",
                "pending_fields": ["active"]
            })
            .to_string(),
        };
        let mut started_at = None;
        assert!(translate_sse_frame(&pending_frame, &catalog, &mut started_at).is_none());
        // A pending frame that reports reachable=false MUST still surface offline immediately.
        let offline_frame = SseFrame {
            id: Some("2".into()),
            event: "entity_changed".into(),
            data: json!({
                "entity_id": "fan1",
                "state": { "active": false },
                "reachable": false,
                "power_gated_off": false,
                "booting": true,
                "confirmation": "booting",
                "pending_fields": ["active"]
            })
            .to_string(),
        };
        match translate_sse_frame(&offline_frame, &catalog, &mut started_at).unwrap() {
            KeelStreamEvent::EntityUpdated(e) => assert_eq!(e.state, "unavailable"),
            other => panic!("expected unavailable EntityUpdated, got {other:?}"),
        }
        // A hello frame with a changed daemon_started_at MUST trigger daemon_restarted resync.
        let hello1 = SseFrame {
            id: Some("1".into()),
            event: "hello".into(),
            data: json!({ "resync_required": false, "daemon_started_at": "2026-12-24T09:00:00Z" }).to_string(),
        };
        assert!(translate_sse_frame(&hello1, &catalog, &mut started_at).is_none());
        let hello2 = SseFrame {
            id: Some("1".into()),
            event: "hello".into(),
            data: json!({ "resync_required": false, "daemon_started_at": "2026-12-24T10:00:00Z" }).to_string(),
        };
        match translate_sse_frame(&hello2, &catalog, &mut started_at).unwrap() {
            KeelStreamEvent::ResyncRequired { reason } => assert_eq!(reason, "daemon_restarted"),
            other => panic!("expected daemon_restarted resync, got {other:?}"),
        }

        // 4. Standard air_purifier ["manual", "auto"] sends target_state, and fan supports set_direction.
        let purifier_meta = KeelEntityMeta {
            raw_id: "air_p".into(),
            raw_kind: "air_purifier".into(),
            quack_entity_id: "fan.air_p".into(),
            quack_domain: "fan".into(),
            friendly_name: "Purifier".into(),
            room: None,
            hm_uuid: None,
            display_as: None,
            privileged: false,
            controllable: true,
            read_only: false,
            capabilities: KeelCapabilities {
                preset_modes: vec!["manual".into(), "auto".into()],
                ..Default::default()
            },
        };
        let p = build_keel_write_patch(&purifier_meta, "set_fan_mode", &json!({ "fan_mode": "auto" }), None).unwrap();
        assert_eq!(p, json!({ "target_state": "auto" }));

        let fan_meta = KeelEntityMeta {
            raw_id: "ceiling_f".into(),
            raw_kind: "fan".into(),
            quack_entity_id: "fan.ceiling_f".into(),
            quack_domain: "fan".into(),
            friendly_name: "Ceiling Fan".into(),
            room: None,
            hm_uuid: None,
            display_as: None,
            privileged: false,
            controllable: true,
            read_only: false,
            capabilities: KeelCapabilities::default(),
        };
        let dir_p = build_keel_write_patch(&fan_meta, "set_direction", &json!({ "direction": "ccw" }), None).unwrap();
        assert_eq!(dir_p, json!({ "direction": "ccw" }));

        // 5. Garage relay with display_as="light", desk-lamp vs desk_lamp collision, and all-failed scene.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (base_url, captured) = rt.block_on(spawn_mock_keel_server(Arc::new(|req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/map?include=capabilities") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "home_name": "Edge Test",
                        "entities": [
                            {
                                "id": "garage_relay",
                                "name": "Garage Door",
                                "kind": "switch",
                                "display_as": "light",
                                "reachable": true,
                                "state": { "on": false }
                            },
                            {
                                "id": "desk-lamp",
                                "name": "Left Desk Lamp",
                                "kind": "light",
                                "reachable": true,
                                "state": { "on": false }
                            },
                            {
                                "id": "desk_lamp",
                                "name": "Right Desk Lamp",
                                "kind": "light",
                                "reachable": true,
                                "state": { "on": false }
                            }
                        ],
                        "scene_details": [
                            {
                                "hm_uuid": "SCENE-FAIL-0001",
                                "name": "Offline Scene",
                                "action_set_type": "user_defined",
                                "action_count": 1,
                                "executability": "full"
                            }
                        ]
                    })
                    .to_string(),
                },
                ("GET", "/v1/presence") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({ "people": [], "guests": { "guest_mode": { "active": false } } }).to_string(),
                },
                ("POST", "/v1/entities/desk-lamp/set") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "entity_id": "desk-lamp",
                        "confirmation": "confirmed",
                        "entity": { "id": "desk-lamp", "kind": "light", "reachable": true, "state": { "on": true } }
                    })
                    .to_string(),
                },
                ("POST", "/v1/entities/desk_lamp/set") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": true,
                        "entity_id": "desk_lamp",
                        "confirmation": "confirmed",
                        "entity": { "id": "desk_lamp", "kind": "light", "reachable": true, "state": { "on": true } }
                    })
                    .to_string(),
                },
                ("POST", "/v1/scenes/SCENE-FAIL-0001/activate") => MockRouteResponse {
                    status: 200,
                    content_type: "application/json",
                    body: json!({
                        "ok": false,
                        "scene_uuid": "SCENE-FAIL-0001",
                        "scene_name": "Offline Scene",
                        "status": "partial",
                        "executed": [],
                        "skipped_unmanaged": [],
                        "denied_privileged": [],
                        "failed": [{ "entity_id": "desk_lamp", "code": "offline", "error": "unreachable" }]
                    })
                    .to_string(),
                },
                _ => MockRouteResponse {
                    status: 404,
                    content_type: "application/json",
                    body: "{}".into(),
                },
            }
        })));

        let tok = ["keel", "edge", "test", "tok"].join("-");
        let adapter = KeelHomeAdapter::new(base_url, tok, None, Some(Duration::from_secs(3)), true).unwrap();
        let ents = adapter.try_list_entities().unwrap();

        // Garage relay switch with display_as="light" MUST remain `switch.*` and evaluate Gate::Never!
        let garage_relay = ents.iter().find(|e| e.friendly_name == "Garage Door").unwrap();
        assert_eq!(garage_relay.domain, "switch");
        assert_eq!(
            SafetyConfig::default().entity_gate(
                &garage_relay.entity_id,
                &garage_relay.device_class,
                &garage_relay.friendly_name
            ),
            Gate::Never
        );

        // Both desk-lamp and desk_lamp MUST get distinct IDs and route to their own Keel slug!
        let left = ents.iter().find(|e| e.friendly_name == "Left Desk Lamp").unwrap();
        let right = ents.iter().find(|e| e.friendly_name == "Right Desk Lamp").unwrap();
        assert_ne!(left.entity_id, right.entity_id);
        let _ = adapter.set_entity(&left.entity_id, "on", &json!({})).unwrap();
        let _ = adapter.set_entity(&right.entity_id, "on", &json!({})).unwrap();
        {
            let reqs = captured.lock().unwrap();
            assert!(reqs.iter().any(|r| r.path == "/v1/entities/desk-lamp/set"));
            assert!(reqs.iter().any(|r| r.path == "/v1/entities/desk_lamp/set"));
        }

        // All-failed HTTP 200 scene (ok: false, executed: []) MUST return Err!
        let sc_err = adapter.activate_scene("scene.offline_scene").unwrap_err();
        assert!(sc_err.contains("failed"), "got: {sc_err}");
    }
}
