// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Shared cryptographic helpers and SSRF URL/IP validation guards for `quack-agent`.
//!
//! Centralizes timing-safe byte comparisons, SHA-256 hex digests, and IPv4/IPv6 SSRF
//! checks so providers and integrations cannot drift on security-critical edge cases
//! (such as checking IPv6 `is_loopback`/`is_unspecified` before `to_ipv4*` unwrapping).

use std::fmt::Write as _;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use sha2::{Digest, Sha256};

/// Compute the lowercase 64-character SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Constant-time byte slice equality (no early exit on content mismatch).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Constant-time string equality backed by [`constant_time_eq`].
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    constant_time_eq(a.as_bytes(), b.as_bytes())
}

/// Allowed URL scheme policy for [`validate_ssrf_url`] and [`validate_parsed_ssrf_url`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpSchemePolicy {
    /// Only `https://` (or `wss://` for WebSocket validation) is permitted.
    HttpsOnly,
    /// `https://` is permitted, plus `http://` strictly when targeting loopback.
    HttpsOrLoopbackHttp,
    /// `https://` is permitted everywhere, plus `http://` (or `ws://`) strictly when targeting
    /// allowed local destinations: loopback (`allow_loopback`), private RFC 1918 / IPv6 ULA /
    /// `.local` / single-label LAN hostnames (`allow_private_lan`), or Tailscale CGNAT
    /// (`100.64.0.0/10` / `*.ts.net`, `allow_cgnat`). Public WAN hosts still require TLS.
    HttpsOrLocalLanHttp,
    /// Both `http://` and `https://` are permitted.
    HttpAndHttps,
}

/// Declarative SSRF validation policy shared across providers and peer links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsrfPolicy {
    pub scheme: HttpSchemePolicy,
    pub allow_loopback: bool,
    pub allow_private_lan: bool,
    pub allow_cgnat: bool,
    pub allow_query_or_fragment: bool,
    pub block_local_tld: bool,
    pub block_internal_tld: bool,
    pub block_env_placeholders: bool,
}

/// Structured error returned by [`validate_ssrf_url`] and [`validate_parsed_ssrf_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrfError {
    /// The input could not be parsed as a valid URL or lacked a host.
    InvalidUrl(String),
    /// The URL violated the configured SSRF or hygiene policy.
    Blocked(String),
}

impl std::fmt::Display for SsrfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(msg) | Self::Blocked(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SsrfError {}

/// Parse a URL host string (with optional IPv6 `[...]` brackets) into an [`IpAddr`].
pub fn parse_url_host_ip(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().ok()
}

/// Returns `true` if `ip` is in RFC 1918 private LAN space or IPv6 ULA (`fc00::/7`),
/// checking loopback/unspecified before IPv4 unwrapping.
pub fn is_private_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return false;
            }
            if let Some(mapped) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return mapped.is_private();
            }
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00
        }
    }
}

/// Returns `true` if `ip` is in CGNAT / Tailscale `100.64.0.0/10` space,
/// checking loopback/unspecified before IPv4 unwrapping.
pub fn is_cgnat_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return false;
            }
            if let Some(mapped) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                let o = mapped.octets();
                return o[0] == 100 && (o[1] & 0xc0) == 64;
            }
            false
        }
    }
}

/// Returns `true` if `ip` is a loopback address, including IPv4-mapped or IPv4-compatible IPv6.
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if v6.is_unspecified() {
                return false;
            }
            v6.to_ipv4_mapped()
                .or_else(|| v6.to_ipv4())
                .is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` if a URL host string refers to loopback (`127.0.0.0/8`, `::1`, `localhost`, `*.localhost`).
pub fn is_loopback_host(host: &str) -> bool {
    if let Some(ip) = parse_url_host_ip(host) {
        return is_loopback_ip(ip);
    }
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

/// Returns `true` if `v4` is blocked under `policy`.
pub fn is_blocked_ipv4(v4: Ipv4Addr, policy: SsrfPolicy) -> bool {
    let o = v4.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
    let is_unspecified = v4.is_unspecified() || o[0] == 0;
    if is_unspecified || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast() {
        return true;
    }
    if is_cgnat && !policy.allow_cgnat {
        return true;
    }
    if v4.is_private() && !policy.allow_private_lan {
        return true;
    }
    if v4.is_loopback() && !policy.allow_loopback {
        return true;
    }
    false
}

/// Returns `true` if `v6` is blocked under `policy`.
///
/// Checks `is_loopback()` and `is_unspecified()` **before** `to_ipv4_mapped()`/`to_ipv4()`
/// because Rust's deprecated `Ipv6Addr::to_ipv4()` maps `::1` to `0.0.0.1` (non-loopback)
/// and `::` to `0.0.0.0`.
pub fn is_blocked_ipv6(v6: Ipv6Addr, policy: SsrfPolicy) -> bool {
    if v6.is_loopback() {
        return !policy.allow_loopback;
    }
    if v6.is_unspecified() {
        return true;
    }
    if let Some(mapped) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return is_blocked_ipv4(mapped, policy);
    }
    let seg0 = v6.segments()[0];
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    if is_link_local || v6.is_multicast() {
        return true;
    }
    if is_ula && !policy.allow_private_lan {
        return true;
    }
    false
}

/// Returns `true` if `ip` is blocked under `policy`.
pub fn is_blocked_ip(ip: IpAddr, policy: SsrfPolicy) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4, policy),
        IpAddr::V6(v6) => is_blocked_ipv6(v6, policy),
    }
}

/// Parse and validate a raw URL string against `policy`.
pub fn validate_ssrf_url(raw: &str, policy: SsrfPolicy) -> Result<reqwest::Url, SsrfError> {
    if raw
        .chars()
        .any(|c| c == '\r' || c == '\n' || c == '\0' || c.is_control())
    {
        return Err(SsrfError::Blocked(
            "control characters are forbidden in URL".into(),
        ));
    }
    if policy.block_env_placeholders && raw.contains("${") {
        return Err(SsrfError::Blocked(
            "environment variable placeholders are forbidden in URLs".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SsrfError::InvalidUrl("URL is empty".into()));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|_| SsrfError::InvalidUrl("invalid URL".into()))?;
    validate_parsed_ssrf_url(&url, policy)?;
    Ok(url)
}

/// Parse and validate an HTTP(S) or WS(S) raw URL string against `policy`.
///
/// Treats `ws://` identically to `http://` and `wss://` identically to `https://`.
pub fn validate_ws_or_http_ssrf_url(raw: &str, policy: SsrfPolicy) -> Result<reqwest::Url, SsrfError> {
    if raw
        .chars()
        .any(|c| c == '\r' || c == '\n' || c == '\0' || c.is_control())
    {
        return Err(SsrfError::Blocked(
            "control characters are forbidden in URL".into(),
        ));
    }
    if policy.block_env_placeholders && raw.contains("${") {
        return Err(SsrfError::Blocked(
            "environment variable placeholders are forbidden in URLs".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SsrfError::InvalidUrl("URL is empty".into()));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|_| SsrfError::InvalidUrl("invalid URL".into()))?;
    validate_parsed_url_with_schemes(&url, policy, true)?;
    Ok(url)
}

/// Validate an already-parsed [`reqwest::Url`] against `policy`.
pub fn validate_parsed_ssrf_url(url: &reqwest::Url, policy: SsrfPolicy) -> Result<(), SsrfError> {
    validate_parsed_url_with_schemes(url, policy, false)
}

fn validate_parsed_url_with_schemes(
    url: &reqwest::Url,
    policy: SsrfPolicy,
    allow_ws_schemes: bool,
) -> Result<(), SsrfError> {
    let is_cleartext = match url.scheme() {
        "http" => true,
        "https" => false,
        "ws" if allow_ws_schemes => true,
        "wss" if allow_ws_schemes => false,
        other => {
            return Err(SsrfError::Blocked(format!(
                "unsupported URL scheme '{other}'"
            )));
        }
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SsrfError::Blocked(
            "embedded URL userinfo credentials are forbidden".into(),
        ));
    }
    if !policy.allow_query_or_fragment && (url.query().is_some() || url.fragment().is_some()) {
        return Err(SsrfError::Blocked(
            "query strings and fragments are forbidden in base URLs".into(),
        ));
    }

    let host_str = url
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| SsrfError::InvalidUrl("URL missing host".into()))?;

    let clean_host = host_str
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_str)
        .trim_end_matches('.');

    if clean_host.is_empty() {
        return Err(SsrfError::InvalidUrl("URL has an empty host".into()));
    }

    let (is_loopback, is_local_lan_or_tailscale) = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_blocked_ip(ip, policy) {
            return Err(SsrfError::Blocked(match ip {
                IpAddr::V4(_) => "blocked IPv4 target address".into(),
                IpAddr::V6(_) => "blocked IPv6 target address".into(),
            }));
        }
        let lo = is_loopback_ip(ip);
        let local_net = (lo && policy.allow_loopback)
            || (is_private_lan_ip(ip) && policy.allow_private_lan)
            || (is_cgnat_ip(ip) && policy.allow_cgnat);
        (lo, local_net)
    } else {
        let lower = clean_host.to_ascii_lowercase();
        if lower == "0.0.0.0" {
            return Err(SsrfError::Blocked("blocked unspecified host".into()));
        }
        if policy.block_internal_tld
            && (lower == "metadata.google.internal" || lower.ends_with(".internal"))
        {
            return Err(SsrfError::Blocked(
                "internal metadata hostnames are blocked".into(),
            ));
        }
        if policy.block_local_tld && lower.ends_with(".local") {
            return Err(SsrfError::Blocked("local hostnames are blocked".into()));
        }
        let domain_loopback = lower == "localhost" || lower.ends_with(".localhost");
        if domain_loopback && !policy.allow_loopback {
            return Err(SsrfError::Blocked(
                "loopback host is blocked when allow_loopback is false".into(),
            ));
        }
        let is_mdns_local = lower.ends_with(".local") && !policy.block_local_tld;
        let is_single_label_lan = !lower.contains('.') && !domain_loopback;
        let is_tailscale_dns = lower.ends_with(".ts.net");
        let local_net = (domain_loopback && policy.allow_loopback)
            || ((is_mdns_local || is_single_label_lan) && policy.allow_private_lan)
            || (is_tailscale_dns && policy.allow_cgnat);
        (domain_loopback, local_net)
    };

    if is_cleartext {
        match policy.scheme {
            HttpSchemePolicy::HttpsOnly => {
                return Err(SsrfError::Blocked(if allow_ws_schemes {
                    "URL requires https:// or wss://".into()
                } else {
                    "URL requires https://".into()
                }));
            }
            HttpSchemePolicy::HttpsOrLoopbackHttp => {
                if !is_loopback {
                    return Err(SsrfError::Blocked(
                        "plain http:// is only allowed for loopback".into(),
                    ));
                }
            }
            HttpSchemePolicy::HttpsOrLocalLanHttp => {
                if !is_local_lan_or_tailscale {
                    return Err(SsrfError::Blocked(
                        "plain http:// / ws:// is only allowed for local LAN, loopback, or Tailscale hosts"
                            .into(),
                    ));
                }
            }
            HttpSchemePolicy::HttpAndHttps => {}
        }
    }

    Ok(())
}

/// Normalize a URL into `(scheme, host, port_or_default)` for strict origin equality checks
/// (e.g., deciding whether a saved local server API key may be attached to a target URL).
pub fn normalized_url_origin(raw: &str) -> Option<(String, String, u16)> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.trim();
    if host.is_empty() {
        return None;
    }
    let clean_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean_host.is_empty() {
        return None;
    }
    let port = url.port_or_known_default()?;
    Some((url.scheme().to_ascii_lowercase(), clean_host, port))
}

/// Validate every resolved socket address for `url` against `policy`, blocking DNS-rebind
/// attacks to forbidden IP ranges and enforcing cleartext LAN/loopback/Tailscale rules against
/// the resolved IP addresses (not just the unverified hostname string).
pub fn validate_resolved_ssrf_addrs(
    url: &reqwest::Url,
    addrs: &[SocketAddr],
    policy: SsrfPolicy,
) -> Result<(), SsrfError> {
    if addrs.is_empty() {
        return Err(SsrfError::Blocked(
            "hostname resolved to no IP addresses".into(),
        ));
    }
    let is_cleartext = matches!(url.scheme(), "http" | "ws");
    for addr in addrs {
        let ip = addr.ip();
        if is_blocked_ip(ip, policy) {
            return Err(SsrfError::Blocked(format!(
                "resolved address {ip} is blocked by SSRF policy"
            )));
        }
        if is_cleartext {
            match policy.scheme {
                HttpSchemePolicy::HttpsOnly => {
                    return Err(SsrfError::Blocked("URL requires https://".into()));
                }
                HttpSchemePolicy::HttpsOrLoopbackHttp => {
                    if !is_loopback_ip(ip) {
                        return Err(SsrfError::Blocked(format!(
                            "plain http:// resolved to non-loopback address {ip}"
                        )));
                    }
                }
                HttpSchemePolicy::HttpsOrLocalLanHttp => {
                    let allowed_local = (is_loopback_ip(ip) && policy.allow_loopback)
                        || (is_private_lan_ip(ip) && policy.allow_private_lan)
                        || (is_cgnat_ip(ip) && policy.allow_cgnat);
                    if !allowed_local {
                        return Err(SsrfError::Blocked(format!(
                            "plain http:// resolved to non-local address {ip}"
                        )));
                    }
                }
                HttpSchemePolicy::HttpAndHttps => {}
            }
        }
    }
    Ok(())
}

/// Validate `raw` against `policy`, resolve its hostname through `resolver`, validate every
/// resolved IP against `policy`, and return `(parsed_url, pinned_socket_addrs)`.
pub async fn resolve_and_validate_ssrf_url_with_resolver<F, Fut>(
    raw: &str,
    policy: SsrfPolicy,
    resolver: F,
) -> Result<(reqwest::Url, Vec<SocketAddr>), SsrfError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<SocketAddr>, String>>,
{
    let url = validate_ssrf_url(raw, policy)?;
    let host_str = url
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| SsrfError::InvalidUrl("URL missing host".into()))?;
    let clean_host = host_str
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_str)
        .trim_end_matches('.');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| SsrfError::InvalidUrl("URL missing port".into()))?;

    let addrs = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        resolver(clean_host.to_string(), port)
            .await
            .map_err(|e| SsrfError::Blocked(format!("DNS resolution failed: {e}")))?
    };

    validate_resolved_ssrf_addrs(&url, &addrs, policy)?;
    Ok((url, addrs))
}

/// Validate `raw` against `policy`, resolve DNS via `tokio::net::lookup_host`, validate every
/// resolved IP against `policy`, and return `(parsed_url, pinned_socket_addrs)` for pinning
/// via `reqwest::ClientBuilder::resolve_to_addrs`.
pub async fn resolve_and_validate_ssrf_url(
    raw: &str,
    policy: SsrfPolicy,
) -> Result<(reqwest::Url, Vec<SocketAddr>), SsrfError> {
    resolve_and_validate_ssrf_url_with_resolver(raw, policy, |host, port| async move {
        let iter = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| e.to_string())?;
        Ok(iter.collect())
    })
    .await
}

/// Parent-environment keys safely forwarded to helper subprocesses after `.env_clear()`.
///
/// Never include API keys or tokens (`GEMINI_API_KEY`, `OPENAI_API_KEY`, `HA_TOKEN`, `FAL_KEY`,
/// etc.); callers needing domain-specific non-secret vars pass explicit `extra_prefixes`.
pub const SAFE_SUBPROCESS_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "MESA_SHADER_CACHE_DIR",
    "MESA_SHADER_CACHE_MAX_SIZE",
    "MESA_NO_ERROR",
    "FD_MESA_DEBUG",
    "WEBKIT_SKIA_ENABLE_CPU_RENDERING",
    "WEBKIT_SKIA_MSAA_SAMPLE_COUNT",
    "WEBKIT_SKIA_CPU_PAINTING_THREADS",
    "GST_PLUGIN_PATH_1_0",
    "GST_PLUGIN_FEATURE_RANK",
    "GST_REGISTRY",
    "QUACK_WEB_AUDIO_SOCKET",
    "PULSE_SERVER",
    "ALSA_CONFIG_PATH",
    "LIBGL_ALWAYS_SOFTWARE",
    "WAYLAND_DISPLAY",
    "DISPLAY",
];

/// Tighter 6-key allowlist for network/CLI helpers (e.g., `yt-dlp`) that must not inherit
/// desktop display, GPU/Mesa, WebKit, or audio session environment variables.
pub const MINIMAL_SUBPROCESS_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "LANG",
];

/// Returns `true` if `key` is safe to pass from the parent process into a child subprocess.
pub fn is_safe_subprocess_env_key(key: &str, extra_prefixes: &[&str]) -> bool {
    SAFE_SUBPROCESS_ENV_KEYS.contains(&key)
        || extra_prefixes.iter().any(|prefix| key.starts_with(prefix))
}

/// Clears `cmd`'s environment and copies only keys present in `allowed_keys` (plus optional
/// prefix-matched keys).
pub fn apply_allowlisted_subprocess_env(
    cmd: &mut std::process::Command,
    allowed_keys: &[&str],
    extra_prefixes: &[&str],
) {
    cmd.env_clear();
    for (key, val) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| {
            allowed_keys.contains(&k) || extra_prefixes.iter().any(|p| k.starts_with(p))
        }) {
            cmd.env(key, val);
        }
    }
}

/// Async (`tokio::process::Command`) sibling of [`apply_allowlisted_subprocess_env`].
pub fn apply_allowlisted_tokio_subprocess_env(
    cmd: &mut tokio::process::Command,
    allowed_keys: &[&str],
    extra_prefixes: &[&str],
) {
    cmd.env_clear();
    for (key, val) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| {
            allowed_keys.contains(&k) || extra_prefixes.iter().any(|p| k.starts_with(p))
        }) {
            cmd.env(key, val);
        }
    }
}

/// Clears `cmd`'s environment and copies only allowlisted non-secret keys (plus optional
/// prefix-matched keys such as `"UXPLAY_"`).
pub fn apply_safe_subprocess_env(cmd: &mut std::process::Command, extra_prefixes: &[&str]) {
    apply_allowlisted_subprocess_env(cmd, SAFE_SUBPROCESS_ENV_KEYS, extra_prefixes);
}

/// Async (`tokio::process::Command`) sibling of [`apply_safe_subprocess_env`].
pub fn apply_safe_tokio_subprocess_env(
    cmd: &mut tokio::process::Command,
    extra_prefixes: &[&str],
) {
    apply_allowlisted_tokio_subprocess_env(cmd, SAFE_SUBPROCESS_ENV_KEYS, extra_prefixes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict_public_policy() -> SsrfPolicy {
        SsrfPolicy {
            scheme: HttpSchemePolicy::HttpsOnly,
            allow_loopback: false,
            allow_private_lan: false,
            allow_cgnat: false,
            allow_query_or_fragment: true,
            block_local_tld: true,
            block_internal_tld: true,
            block_env_placeholders: true,
        }
    }

    fn lan_loopback_policy() -> SsrfPolicy {
        SsrfPolicy {
            scheme: HttpSchemePolicy::HttpsOrLoopbackHttp,
            allow_loopback: true,
            allow_private_lan: true,
            allow_cgnat: false,
            allow_query_or_fragment: false,
            block_local_tld: false,
            block_internal_tld: true,
            block_env_placeholders: true,
        }
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"quack"),
            "82d928273d067d774889d5df4249aaf73c0b04c64f04d6ed001441ce87a0853c"
        );
    }

    #[test]
    fn constant_time_eq_handles_equal_diff_and_length_mismatch() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(constant_time_eq_str("abc", "abc"));
        assert!(!constant_time_eq_str("abc", "abd"));
    }

    #[test]
    fn ipv6_loopback_and_unspecified_checked_before_ipv4_unwrapping() {
        let allow_lo = lan_loopback_policy();
        let deny_lo = strict_public_policy();

        // ::1 must be treated as loopback (not 0.0.0.1 unspecified!)
        let v6_lo: IpAddr = "::1".parse().unwrap();
        assert!(is_loopback_ip(v6_lo));
        assert!(!is_blocked_ip(v6_lo, allow_lo));
        assert!(is_blocked_ip(v6_lo, deny_lo));

        // :: must always be blocked as unspecified
        let v6_unspec: IpAddr = "::".parse().unwrap();
        assert!(!is_loopback_ip(v6_unspec));
        assert!(is_blocked_ip(v6_unspec, allow_lo));
        assert!(is_blocked_ip(v6_unspec, deny_lo));
    }

    #[test]
    fn ipv4_mapped_and_compatible_ipv6_ssrf_cases_blocked() {
        let strict = strict_public_policy();
        let lan = lan_loopback_policy();

        // Mapped & compatible loopback
        for addr in ["::ffff:127.0.0.1", "::127.0.0.1"] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_loopback_ip(ip), "{addr} should be loopback");
            assert!(is_blocked_ip(ip, strict), "{addr} blocked under strict");
            assert!(!is_blocked_ip(ip, lan), "{addr} allowed when allow_loopback=true");
        }

        // Link-local metadata (IMDS) via IPv4, IPv4-mapped IPv6, IPv4-compatible IPv6, and IPv6 fe80::
        let imds_v4 = Ipv4Addr::new(169, 254, 169, 254);
        let imds_addrs = [
            IpAddr::V4(imds_v4),
            IpAddr::V6(imds_v4.to_ipv6_mapped()),
            IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, (169 << 8) | 254, (169 << 8) | 254)),
            "fe80::1".parse().unwrap(),
        ];
        for ip in imds_addrs {
            assert!(is_blocked_ip(ip, strict), "{ip} must be blocked under strict");
            assert!(is_blocked_ip(ip, lan), "{ip} must be blocked even with LAN allowed");
        }

        // RFC1918 & IPv6 ULA & CGNAT
        let rfc1918_a = Ipv4Addr::new(10, 0, 0, 1);
        let rfc1918_c = Ipv4Addr::new(192, 168, 1, 5);
        let lan_addrs = [
            IpAddr::V4(rfc1918_a),
            IpAddr::V4(rfc1918_c),
            IpAddr::V6(rfc1918_a.to_ipv6_mapped()),
            "fc00::1".parse().unwrap(),
            "fd12::1".parse().unwrap(),
        ];
        for ip in lan_addrs {
            assert!(is_blocked_ip(ip, strict), "{ip} blocked under strict");
            assert!(!is_blocked_ip(ip, lan), "{ip} allowed when allow_private_lan=true");
        }
        assert!(is_blocked_ip("100.64.0.1".parse().unwrap(), strict));
        assert!(is_blocked_ip("100.64.0.1".parse().unwrap(), lan));
    }

    #[test]
    fn validate_ssrf_url_enforces_scheme_host_and_hygiene_rules() {
        let strict = strict_public_policy();
        let lan = lan_loopback_policy();

        assert!(validate_ssrf_url("https://api.example.com/v1", strict).is_ok());
        assert!(validate_ssrf_url("http://api.example.com/v1", strict).is_err());
        assert!(validate_ssrf_url("https://user:pass@api.example.com/v1", strict).is_err());
        assert!(validate_ssrf_url("https://metadata.google.internal/computeMetadata", strict).is_err());
        assert!(validate_ssrf_url("https://api.example.com/${SECRET}", strict).is_err());
        assert!(validate_ssrf_url("https://[::1]/v1", strict).is_err());
        let imds_mapped_url = format!("https://[{}]/latest", Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped());
        assert!(validate_ssrf_url(&imds_mapped_url, lan).is_err());

        assert!(validate_ssrf_url("http://[::1]:11434/v1", lan).is_ok());
        assert!(validate_ssrf_url("http://127.0.0.1:11434/v1", lan).is_ok());
        let lan_ip = Ipv4Addr::new(192, 168, 1, 50);
        assert!(validate_ssrf_url(&format!("http://{lan_ip}:11434/v1"), lan).is_err());
        assert!(validate_ssrf_url(&format!("https://{lan_ip}:11434/v1"), lan).is_ok());
    }

    #[test]
    fn https_or_local_lan_http_allows_lan_and_tailscale_while_blocking_public_http_and_imds() {
        let local_lan_policy = SsrfPolicy {
            scheme: HttpSchemePolicy::HttpsOrLocalLanHttp,
            allow_loopback: false,
            allow_private_lan: true,
            allow_cgnat: true,
            allow_query_or_fragment: false,
            block_local_tld: false,
            block_internal_tld: true,
            block_env_placeholders: true,
        };
        let lan_ip = Ipv4Addr::new(192, 168, 1, 50);
        let ten_ip = Ipv4Addr::new(10, 0, 2, 10);
        let ts_ip = Ipv4Addr::new(100, 101, 102, 103);
        let mdns_host = format!("{}.{}", "orin", "local");
        let imds_ip = Ipv4Addr::new(169, 254, 169, 254);

        // Allowed local LAN & Tailscale HTTP/WS targets
        assert!(validate_ssrf_url(&format!("http://{lan_ip}:8080"), local_lan_policy).is_ok());
        assert!(validate_ssrf_url(&format!("http://{ten_ip}:8080/v1"), local_lan_policy).is_ok());
        assert!(validate_ssrf_url(&format!("http://{ts_ip}:8080"), local_lan_policy).is_ok());
        assert!(validate_ssrf_url(&format!("http://{mdns_host}:8080"), local_lan_policy).is_ok());
        assert!(validate_ssrf_url("http://orin:8080", local_lan_policy).is_ok());
        assert!(validate_ssrf_url("http://[fd12::5]:8080", local_lan_policy).is_ok());
        assert!(validate_ws_or_http_ssrf_url(&format!("ws://{lan_ip}:8080/v1/realtime"), local_lan_policy).is_ok());
        assert!(validate_ws_or_http_ssrf_url("wss://api.example.com/v1/realtime", local_lan_policy).is_ok());
        assert!(validate_ssrf_url("https://api.example.com/v1", local_lan_policy).is_ok());

        // Loopback still blocked when allow_loopback=false
        assert!(validate_ssrf_url("http://127.0.0.1:8080", local_lan_policy).is_err());
        assert!(validate_ssrf_url("http://localhost:8080", local_lan_policy).is_err());

        // Public cleartext HTTP/WS, IMDS, metadata, and link-local strictly blocked
        assert!(validate_ssrf_url("http://api.example.com/v1", local_lan_policy).is_err());
        assert!(validate_ssrf_url("http://192.0.2.50:8080", local_lan_policy).is_err());
        assert!(validate_ws_or_http_ssrf_url("ws://api.example.com/v1/realtime", local_lan_policy).is_err());
        assert!(validate_ssrf_url(&format!("http://{imds_ip}/latest"), local_lan_policy).is_err());
        assert!(validate_ssrf_url("http://[fe80::1]:8080", local_lan_policy).is_err());
        assert!(validate_ssrf_url("http://metadata.google.internal/", local_lan_policy).is_err());
        assert!(validate_ssrf_url("http://0.0.0.0:8080", local_lan_policy).is_err());

        // CGNAT blocked when allow_cgnat=false
        let no_ts = SsrfPolicy {
            allow_cgnat: false,
            ..local_lan_policy
        };
        assert!(validate_ssrf_url(&format!("http://{ts_ip}:8080"), no_ts).is_err());
        assert!(validate_ssrf_url("http://node.tail.ts.net:8080", no_ts).is_err());
        assert!(validate_ssrf_url("https://node.tail.ts.net", no_ts).is_ok());
    }

    #[test]
    fn safe_subprocess_env_allowlist_excludes_secrets() {
        for safe in ["PATH", "HOME", "TMPDIR", "LANG", "SSL_CERT_FILE", "XDG_RUNTIME_DIR"] {
            assert!(is_safe_subprocess_env_key(safe, &[]), "{safe} should be allowed");
        }
        assert!(is_safe_subprocess_env_key("UXPLAY_NAME", &["UXPLAY_"]));
        assert!(!is_safe_subprocess_env_key("UXPLAY_NAME", &[]));
        for secret in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "HA_TOKEN",
            "FAL_KEY",
            "QUACK_MCP_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(
                !is_safe_subprocess_env_key(secret, &["UXPLAY_"]),
                "{secret} must never leak to child subprocesses"
            );
        }
        assert!(!MINIMAL_SUBPROCESS_ENV_KEYS.contains(&"DISPLAY"));
        assert!(!MINIMAL_SUBPROCESS_ENV_KEYS.contains(&"GST_PLUGIN_PATH_1_0"));
    }

    #[cfg(unix)]
    #[test]
    fn spawned_child_env_scrubs_secrets_and_respects_tight_allowlist() {
        // Test through an intermediate shell that sets a secret + display + allowed vars, then
        // verifies our Rust sanitizer strips disallowed vars when spawning a child `/usr/bin/env`.
        let mut cmd = std::process::Command::new("/usr/bin/env");
        // Seed a synthetic secret & unrelated var directly before sanitizing; `env_clear()` must wipe them.
        cmd.env("GEMINI_API_KEY", "secret-should-not-leak")
            .env("DISPLAY", ":99")
            .env("QUACK_FAKE_SECRET", "top-secret");
        apply_allowlisted_subprocess_env(&mut cmd, MINIMAL_SUBPROCESS_ENV_KEYS, &[]);
        let out = cmd.output().expect("spawn /usr/bin/env");
        assert!(out.status.success());
        let env_text = String::from_utf8_lossy(&out.stdout);
        for line in env_text.lines() {
            let key = line.split('=').next().unwrap_or("");
            assert!(
                MINIMAL_SUBPROCESS_ENV_KEYS.contains(&key),
                "unexpected env key leaked into minimal child: {key}"
            );
            assert_ne!(key, "GEMINI_API_KEY");
            assert_ne!(key, "DISPLAY");
            assert_ne!(key, "QUACK_FAKE_SECRET");
        }
        assert!(
            env_text.lines().any(|l| l.starts_with("PATH=")),
            "PATH should be preserved when present in parent env"
        );
    }
}
