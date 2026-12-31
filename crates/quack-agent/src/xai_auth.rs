// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! xAI ("Sign in with xAI" / SuperGrok / X Subscription) OAuth 2.0 device-code login,
//! OIDC discovery, JWT expiry decoding, and coalesced single-use refresh-token rotation
//! backed by `<state_dir>/ai-auth.json` (`0600`).
//!
//! Keeps Quack's independent OAuth grant under provider key `"xai_oauth"` and resolves
//! `token_endpoint` via OIDC discovery (`https://auth.x.ai/.well-known/openid-configuration`)
//! so retired pre-OIDC endpoints (`/oauth/token`) never strand refreshes behind Cloudflare 403s.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

/// Provider ID stored inside `<state_dir>/ai-auth.json` for Sign in with xAI.
pub const XAI_AUTH_PROVIDER_ID: &str = "xai_oauth";

/// Canonical xAI OAuth issuer.
pub const XAI_OAUTH_ISSUER: &str = "https://auth.x.ai";

/// Public xAI OAuth client ID used by RFC 8628 device-code sign-in.
pub const XAI_OAUTH_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

/// Requested scopes for xAI OAuth (SuperGrok / X Subscription realtime & API access).
pub const XAI_OAUTH_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

/// Canonical xAI API base URL (used for `/v1/realtime/client_secrets` & `wss://api.x.ai/v1/realtime`).
pub const XAI_API_BASE_URL: &str = "https://api.x.ai/v1";

const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const MAX_OAUTH_RESPONSE_BYTES: usize = 256 * 1024;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_PROACTIVE_REFRESH_SKEW_SECS: u64 = 120;
const MAX_PROACTIVE_REFRESH_SKEW_SECS: u64 = 3_600;

/// Active RFC 8628 device-code challenge returned by `POST {issuer}/oauth2/device/code`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct XaiDeviceChallenge {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub token_endpoint: String,
    pub interval_secs: u64,
    pub expires_at: u64,
}

/// Poll outcome for an xAI device-code login.
#[derive(Clone, PartialEq, Eq)]
pub enum XaiDevicePollOutcome {
    Pending,
    SlowDown { extra_secs: u64 },
    Authorized(XaiOAuthTokens),
}

impl fmt::Debug for XaiDevicePollOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => f.write_str("Pending"),
            Self::SlowDown { extra_secs } => f
                .debug_struct("SlowDown")
                .field("extra_secs", extra_secs)
                .finish(),
            Self::Authorized(tok) => f.debug_tuple("Authorized").field(tok).finish(),
        }
    }
}

/// Stored/resolved xAI OAuth tokens (redacted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct XaiOAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub token_endpoint: Option<String>,
    pub owner_unit_id: Option<String>,
}

impl fmt::Debug for XaiOAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XaiOAuthTokens")
            .field("access_token", &"<redacted>")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .field("token_endpoint", &self.token_endpoint)
            .field("owner_unit_id", &self.owner_unit_id)
            .finish()
    }
}

/// Structured error for xAI OAuth operations (never embeds raw secret tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XaiAuthError {
    Missing,
    ReloginRequired(String),
    /// HTTP 403 entitlement/tier refusal on xAI OAuth (re-login cannot fix it; fall back).
    TierDenied(String),
    RateLimited {
        retry_after_secs: Option<u64>,
        detail: String,
    },
    Http {
        status: u16,
        detail: String,
    },
    Transport(String),
    OwnerUnavailable(String),
    Storage(String),
}

impl fmt::Display for XaiAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str(
                "Sign in with xAI is not connected yet (sign in via Phone Companion or `quackctl xai-login`)",
            ),
            Self::ReloginRequired(msg) => {
                write!(f, "xAI sign-in requires re-authentication: {msg}")
            }
            Self::TierDenied(msg) => {
                write!(f, "xAI subscription tier refused OAuth API access: {msg}")
            }
            Self::RateLimited {
                retry_after_secs,
                detail,
            } => {
                if let Some(secs) = retry_after_secs {
                    write!(f, "xAI OAuth rate-limited (retry after {secs}s): {detail}")
                } else {
                    write!(f, "xAI OAuth rate-limited: {detail}")
                }
            }
            Self::Http { status, detail } => write!(f, "xAI OAuth HTTP {status}: {detail}"),
            Self::Transport(msg) => write!(f, "xAI OAuth transport error: {msg}"),
            Self::OwnerUnavailable(msg) => {
                write!(f, "xAI subscription owner unit unavailable: {msg}")
            }
            Self::Storage(msg) => write!(f, "xAI auth storage error: {msg}"),
        }
    }
}

impl std::error::Error for XaiAuthError {}

/// On-disk record compatible with `companion.rs::PersistedAiAuth` and `codex_auth.rs`.
fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn build_http_client() -> Result<&'static reqwest::Client, XaiAuthError> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            crate::voice::ensure_rustls_crypto_provider();
            reqwest::Client::builder()
                .redirect(Policy::none())
                .timeout(OAUTH_HTTP_TIMEOUT)
                .pool_idle_timeout(Some(Duration::from_secs(300)))
                .tcp_keepalive(Some(Duration::from_secs(30)))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| XaiAuthError::Transport(e.clone()))
}

fn normalized_issuer(issuer_override: Option<&str>) -> String {
    let raw = issuer_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(XAI_OAUTH_ISSUER);
    raw.trim_end_matches('/').to_string()
}

fn valid_token_str(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.chars().any(char::is_control)
}

fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("https://localhost/").expect("valid static url");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or("").to_string()
}

async fn read_bounded_bytes(resp: reqwest::Response) -> Result<Vec<u8>, XaiAuthError> {
    let mut out = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                XaiAuthError::Transport("oauth request timed out".into())
            } else {
                XaiAuthError::Transport(e.without_url().to_string())
            }
        })?
    {
        let remaining = MAX_OAUTH_RESPONSE_BYTES.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(out)
}

fn sanitize_http_detail(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        for key in ["error_description", "message", "detail", "error"] {
            if let Some(s) = v.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return s.trim().chars().take(240).collect();
            }
        }
    }
    raw.trim().chars().take(240).collect()
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// True for the retired pre-OIDC `https://auth.x.ai/oauth/token` endpoint that returns Cloudflare 403s.
fn is_retired_token_endpoint(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|h| h.eq_ignore_ascii_case("auth.x.ai"))
        && matches!(url.port(), None | Some(443))
        && matches!(url.path(), "/oauth/token" | "/oauth/token/")
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Validate that a discovered/cached OAuth endpoint stays on the expected issuer origin
/// (prevents sending refresh tokens to an off-origin URL via a hand-edited config).
pub fn validate_xai_oauth_endpoint(
    endpoint: &str,
    issuer_override: Option<&str>,
) -> Result<String, XaiAuthError> {
    let trimmed = endpoint.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| XaiAuthError::Transport(format!("invalid xAI OAuth endpoint URL: {e}")))?;
    let issuer = normalized_issuer(issuer_override);
    let issuer_url = reqwest::Url::parse(&issuer)
        .map_err(|e| XaiAuthError::Transport(format!("invalid xAI issuer URL: {e}")))?;

    let is_loopback_test = issuer_override.is_some()
        && parsed
            .host_str()
            .and_then(crate::security::parse_url_host_ip)
            .is_some_and(|ip| ip.is_loopback());

    if !is_loopback_test && parsed.scheme() != "https" {
        return Err(XaiAuthError::Transport(
            "xAI OAuth endpoint must use https".into(),
        ));
    }
    if parsed.host_str() != issuer_url.host_str() || parsed.port_or_known_default() != issuer_url.port_or_known_default() {
        return Err(XaiAuthError::Transport(
            "xAI OAuth endpoint origin does not match issuer".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Decode JWT `exp` and `iat` claims from an xAI OAuth access token (never logs secrets).
pub fn decode_xai_jwt_exp_iat(access_token: &str) -> (Option<u64>, Option<u64>) {
    let mut parts = access_token.trim().split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return (None, None);
    };
    if payload_b64.is_empty() {
        return (None, None);
    }
    let Ok(decoded) = URL_SAFE_NO_PAD.decode(payload_b64.trim_end_matches('=')) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_slice::<Value>(&decoded) else {
        return (None, None);
    };
    let exp = val
        .get("exp")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)));
    let iat = val
        .get("iat")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)));
    (exp, iat)
}

/// Adaptive proactive-refresh lead time: short-lived (~15 min) device-code JWTs refresh ~2 min
/// early, while long-lived (~6 h) JWTs refresh up to 1 hour early.
pub fn proactive_refresh_skew_secs(access_token: &str) -> u64 {
    let (Some(exp), Some(iat)) = decode_xai_jwt_exp_iat(access_token) else {
        return DEFAULT_PROACTIVE_REFRESH_SKEW_SECS;
    };
    let lifetime = exp.saturating_sub(iat);
    if lifetime == 0 {
        return DEFAULT_PROACTIVE_REFRESH_SKEW_SECS;
    }
    (lifetime / 5).clamp(DEFAULT_PROACTIVE_REFRESH_SKEW_SECS, MAX_PROACTIVE_REFRESH_SKEW_SECS)
}

/// Discover `token_endpoint` via OIDC (`{issuer}/.well-known/openid-configuration`).
pub async fn discover_xai_token_endpoint(
    issuer_override: Option<&str>,
) -> Result<String, XaiAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let client = build_http_client()?;
    let url = format!("{issuer}/.well-known/openid-configuration");
    let resp = client
        .get(&url)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                XaiAuthError::Transport("oauth request timed out".into())
            } else {
                XaiAuthError::Transport(e.without_url().to_string())
            }
        })?;
    let status = resp.status().as_u16();
    let body = read_bounded_bytes(resp).await?;
    if status != 200 {
        return Err(XaiAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| XaiAuthError::Transport(format!("invalid xAI OIDC json: {e}")))?;
    let raw_endpoint = parsed
        .get("token_endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| XaiAuthError::Transport("xAI OIDC discovery missing token_endpoint".into()))?;
    validate_xai_oauth_endpoint(raw_endpoint, issuer_override)
}

async fn resolve_xai_token_endpoint(
    cached: Option<&str>,
    issuer_override: Option<&str>,
) -> Result<String, XaiAuthError> {
    if let Some(ep) = cached.map(str::trim).filter(|s| !s.is_empty())
        && !is_retired_token_endpoint(ep)
        && let Ok(valid) = validate_xai_oauth_endpoint(ep, issuer_override)
    {
        return Ok(valid);
    }
    discover_xai_token_endpoint(issuer_override).await
}

/// Step 1 of Sign in with xAI: run OIDC discovery and request a device-code challenge.
pub async fn start_xai_device_code_login(
    issuer_override: Option<&str>,
) -> Result<XaiDeviceChallenge, XaiAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let token_endpoint = discover_xai_token_endpoint(issuer_override).await?;
    let client = build_http_client()?;
    let url = format!("{issuer}/oauth2/device/code");
    let form = encode_form_pairs(&[
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("scope", XAI_OAUTH_SCOPE),
    ]);
    let resp = client
        .post(&url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                XaiAuthError::Transport("oauth request timed out".into())
            } else {
                XaiAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 429 {
        return Err(XaiAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if status != 200 {
        return Err(XaiAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }

    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| XaiAuthError::Transport(format!("invalid xAI device_code json: {e}")))?;
    let req_str = |key: &str| -> Result<String, XaiAuthError> {
        parsed
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| XaiAuthError::Transport(format!("xAI device_code missing {key}")))
    };
    let device_code = req_str("device_code")?;
    let user_code = req_str("user_code")?;
    let verification_uri = req_str("verification_uri")?;
    let verification_uri_complete = parsed
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| verification_uri.clone());
    let expires_in = parsed
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(600);
    let interval_secs = parsed
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(2);

    Ok(XaiDeviceChallenge {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        token_endpoint,
        interval_secs,
        expires_at: now_epoch_secs().saturating_add(expires_in),
    })
}

fn parse_xai_token_payload(
    bytes: &[u8],
    token_endpoint: String,
    fallback_refresh: Option<&str>,
    owner_unit_id: Option<String>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    let parsed: Value = serde_json::from_slice(bytes)
        .map_err(|e| XaiAuthError::Transport(format!("invalid xAI token json: {e}")))?;
    let access_token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .ok_or_else(|| XaiAuthError::Transport("xAI token response missing access_token".into()))?
        .to_string();
    let refresh_token = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .map(str::to_string)
        .or_else(|| {
            fallback_refresh
                .map(str::trim)
                .filter(|s| valid_token_str(s))
                .map(str::to_string)
        });
    let (jwt_exp, _) = decode_xai_jwt_exp_iat(&access_token);
    let expires_at = jwt_exp.or_else(|| {
        parsed
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(|secs| now_epoch_secs().saturating_add(secs))
    });
    Ok(XaiOAuthTokens {
        access_token,
        refresh_token,
        expires_at,
        token_endpoint: Some(token_endpoint),
        owner_unit_id,
    })
}

/// Step 2 of Sign in with xAI: poll `token_endpoint` once for device authorization completion.
pub async fn poll_xai_device_code_once(
    challenge: &XaiDeviceChallenge,
    issuer_override: Option<&str>,
) -> Result<XaiDevicePollOutcome, XaiAuthError> {
    let token_endpoint =
        validate_xai_oauth_endpoint(&challenge.token_endpoint, issuer_override)?;
    let client = build_http_client()?;
    let form = encode_form_pairs(&[
        ("grant_type", DEVICE_CODE_GRANT_TYPE),
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("device_code", challenge.device_code.trim()),
    ]);
    let resp = client
        .post(&token_endpoint)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                XaiAuthError::Transport("oauth request timed out".into())
            } else {
                XaiAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 200 {
        let tokens = parse_xai_token_payload(&body, token_endpoint, None, None)?;
        return Ok(XaiDevicePollOutcome::Authorized(tokens));
    }
    if status == 429 {
        return Err(XaiAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if let Ok(v) = serde_json::from_slice::<Value>(&body)
        && let Some(err_code) = v.get("error").and_then(Value::as_str)
    {
        match err_code {
            "authorization_pending" => return Ok(XaiDevicePollOutcome::Pending),
            "slow_down" => return Ok(XaiDevicePollOutcome::SlowDown { extra_secs: 5 }),
            "expired_token" | "access_denied" => {
                return Err(XaiAuthError::ReloginRequired(sanitize_http_detail(&body)));
            }
            _ => {}
        }
    }
    Err(XaiAuthError::Http {
        status,
        detail: sanitize_http_detail(&body),
    })
}

/// Refresh an xAI OAuth access token using its single-use rotating `refresh_token`.
pub async fn refresh_xai_tokens(
    refresh_token: &str,
    cached_token_endpoint: Option<&str>,
    issuer_override: Option<&str>,
    owner_unit_id: Option<String>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    let token_endpoint =
        resolve_xai_token_endpoint(cached_token_endpoint, issuer_override).await?;
    let client = build_http_client()?;
    let form = encode_form_pairs(&[
        ("grant_type", "refresh_token"),
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("refresh_token", refresh_token.trim()),
    ]);
    let resp = client
        .post(&token_endpoint)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                XaiAuthError::Transport("oauth request timed out".into())
            } else {
                XaiAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 429 {
        return Err(XaiAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if status == 403 {
        return Err(XaiAuthError::TierDenied(sanitize_http_detail(&body)));
    }
    if matches!(status, 400 | 401) {
        return Err(XaiAuthError::ReloginRequired(sanitize_http_detail(&body)));
    }
    if status != 200 {
        return Err(XaiAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }
    parse_xai_token_payload(&body, token_endpoint, Some(refresh_token), owner_unit_id)
}

fn xai_tokens_from_stored(entry: &crate::ai_auth_store::StoredAuthCredential) -> Option<XaiOAuthTokens> {
    if !valid_token_str(&entry.credential) {
        return None;
    }
    let (jwt_exp, _) = decode_xai_jwt_exp_iat(&entry.credential);
    Some(XaiOAuthTokens {
        access_token: entry.credential.trim().to_string(),
        refresh_token: entry
            .refresh_token
            .as_deref()
            .filter(|s| valid_token_str(s))
            .map(|s| s.trim().to_string()),
        expires_at: entry.expires_at.or(jwt_exp),
        token_endpoint: entry.token_endpoint.clone(),
        owner_unit_id: entry.owner_unit_id.clone(),
    })
}

fn stored_from_xai_tokens(tokens: &XaiOAuthTokens) -> crate::ai_auth_store::StoredAuthCredential {
    crate::ai_auth_store::StoredAuthCredential {
        credential: tokens.access_token.clone(),
        refresh_token: tokens.refresh_token.clone(),
        source: "oauth".to_string(),
        updated_at: now_epoch_secs(),
        expires_at: tokens.expires_at,
        account_id: None,
        residency: None,
        token_endpoint: tokens.token_endpoint.clone(),
        owner_unit_id: tokens.owner_unit_id.clone(),
    }
}

/// Persist xAI OAuth tokens atomically (`0600`) under `"xai_oauth"` in `<state_dir>/ai-auth.json`,
/// advancing the provider Lamport revision so Flock sync observes CLI and Companion logins alike.
pub fn save_xai_tokens(state_dir: &Path, tokens: &XaiOAuthTokens) -> Result<(), XaiAuthError> {
    let res = crate::ai_auth_store::save_provider_credential(
        state_dir,
        XAI_AUTH_PROVIDER_ID,
        stored_from_xai_tokens(tokens),
        tokens.owner_unit_id.as_deref(),
    )
    .map(|_| ())
    .map_err(XaiAuthError::Storage);
    if res.is_ok() {
        crate::voice_xai_grok::clear_cached_xai_client_secret();
    }
    res
}

/// Read stored xAI OAuth tokens without network I/O (for status/readiness checks).
pub fn load_xai_tokens_readonly(state_dir: &Path) -> Option<XaiOAuthTokens> {
    let file = crate::ai_auth_store::read_ai_auth_readonly(state_dir).ok()?;
    let entry = file.providers.get(XAI_AUTH_PROVIDER_ID)?;
    xai_tokens_from_stored(entry)
}

/// Check the connected grant against the inference service's advertised
/// catalog. This neither refreshes the session nor requests a billable image.
pub async fn image_model_availability(state_dir: &Path) -> &'static str {
    let Some(connected) = load_xai_tokens_readonly(state_dir) else {
        return "not_connected";
    };
    let Ok(client) = build_http_client() else {
        return "unavailable";
    };
    let Ok(response) = client
        .get(format!("{XAI_API_BASE_URL}/models"))
        .bearer_auth(&connected.access_token)
        .header(ACCEPT, "application/json")
        .send()
        .await
    else {
        return "unavailable";
    };
    match response.status().as_u16() {
        401 => return "sign_in_required",
        403 => return "access_denied",
        402 => return "credits_depleted",
        429 => return "rate_limited",
        200 => (),
        _ => return "unavailable",
    }
    let Ok(bytes) = read_bounded_bytes(response).await else {
        return "unavailable";
    };
    advertised_image_route(&bytes)
}

fn advertised_image_route(bytes: &[u8]) -> &'static str {
    let Ok(report) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return "invalid_report";
    };
    let Some(models) = report["data"].as_array() else {
        return "invalid_report";
    };
    if models.iter().any(|m| m["id"] == "grok-imagine-image-2.0") {
        "advertised"
    } else if models.iter().any(|m| {
        matches!(
            m["id"].as_str(),
            Some("grok-imagine-image" | "grok-imagine-image-pro")
        )
    }) {
        "earlier_model_only"
    } else {
        "not_listed"
    }
}

#[test]
fn image_availability_requires_a_model_id_in_the_catalog() {
    for (body, status) in [
        (
            r#"{"data":[{"id":"grok-imagine-image-2.0"}]}"#,
            "advertised",
        ),
        (
            r#"{"data":[{"id":"grok-imagine-image"}]}"#,
            "earlier_model_only",
        ),
        (
            r#"{"data":[{"id":"grok-voice-latest","description":"grok-imagine-image-2.0"}]}"#,
            "not_listed",
        ),
        (r#"{"error":"not available"}"#, "invalid_report"),
        ("", "invalid_report"),
    ] {
        assert_eq!(advertised_image_route(body.as_bytes()), status);
    }
}

fn load_xai_tokens_with_revision(
    state_dir: &Path,
) -> Option<(XaiOAuthTokens, Option<crate::family_link::AiAuthFlockRevision>)> {
    let file = crate::ai_auth_store::read_ai_auth_readonly(state_dir).ok()?;
    let entry = file.providers.get(XAI_AUTH_PROVIDER_ID)?;
    let tokens = xai_tokens_from_stored(entry)?;
    let rev = file.provider_revisions.get(XAI_AUTH_PROVIDER_ID).cloned();
    Some((tokens, rev))
}

/// Cheap non-network readiness probe: true when `"xai_oauth"` (or optional `XAI_API_KEY`) is present.
pub fn has_xai_oauth_credentials(state_dir: &Path) -> bool {
    load_xai_tokens_readonly(state_dir).is_some()
}

fn token_needs_refresh(tokens: &XaiOAuthTokens, now_epoch: u64) -> bool {
    let skew = proactive_refresh_skew_secs(&tokens.access_token);
    tokens
        .expires_at
        .is_some_and(|exp| now_epoch.saturating_add(skew) >= exp)
}

fn refresh_lock_for_state_dir(state_dir: &Path) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<BTreeMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let key = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let mut guard = map.lock().unwrap();
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// Optional Flock refresh hook for single-use xAI refresh-token brokering across SameHome units.
/// Accepts `(state_dir, force, failed_access_token)` and returns a typed [`FlockRefreshOutcome`]
/// distinguishing local ownership from an unreachable owner so followers never double-spend
/// single-use refresh tokens.
pub type XaiFlockRefreshHook = Arc<
    dyn Fn(
            PathBuf,
            bool,
            Option<String>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::ai_auth_store::FlockRefreshOutcome<(
                            XaiOAuthTokens,
                            Option<crate::family_link::AiAuthFlockRevision>,
                        )>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// Resolve a fresh xAI OAuth access token from `<state_dir>/ai-auth.json`, coalescing
/// concurrent refreshes and persisting single-use rotated refresh tokens atomically (`0600`).
pub async fn resolve_xai_access_token(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force_refresh: bool,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    resolve_xai_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        force_refresh,
        None,
        None,
        None,
    )
    .await
}

/// Same as [`resolve_xai_access_token`], coalescing forced retries against `failed_access_token`.
pub async fn resolve_xai_access_token_with_failed(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force_refresh: bool,
    failed_access_token: Option<&str>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    resolve_xai_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        force_refresh,
        failed_access_token,
        None,
        None,
    )
    .await
}

/// Same as [`resolve_xai_access_token`], with optional Flock owner-brokering and post-refresh
/// broadcast callbacks so all SameHome units stay on one single-use refresh chain.
pub async fn resolve_xai_access_token_with_flock(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force_refresh: bool,
    broker_from_owner: Option<XaiFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    resolve_xai_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        force_refresh,
        None,
        broker_from_owner,
        on_rotated_broadcast,
    )
    .await
}

/// Retry-after-401 helper: forces a coalesced refresh only if disk still holds `failed_access_token`.
pub async fn resolve_xai_access_token_after_unauthorized(
    state_dir: &Path,
    issuer_override: Option<&str>,
    failed_access_token: &str,
    broker_from_owner: Option<XaiFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    resolve_xai_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        true,
        Some(failed_access_token),
        broker_from_owner,
        on_rotated_broadcast,
    )
    .await
}

async fn resolve_xai_access_token_with_flock_inner(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force_refresh: bool,
    failed_access_token: Option<&str>,
    broker_from_owner: Option<XaiFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    let now = now_epoch_secs();
    let Some((current, _)) = load_xai_tokens_with_revision(state_dir) else {
        crate::voice_xai_grok::clear_cached_xai_client_secret();
        return Err(XaiAuthError::Missing);
    };
    let current_is_rejected = failed_access_token
        .is_some_and(|bad| current.access_token == bad.trim());
    let needs_forced = if failed_access_token.is_some() {
        current_is_rejected
    } else {
        force_refresh
    };
    if !needs_forced && !token_needs_refresh(&current, now) {
        return Ok(current);
    }

    let guard = refresh_lock_for_state_dir(state_dir).lock_owned().await;
    // INVARIANT: refresh tokens are single use, so the token request and the save that follows
    // must both finish once started. A detached task, which also owns the lock, survives a
    // caller dropped by a barge-in or a lost search race; otherwise the household is signed out.
    let state_dir = state_dir.to_path_buf();
    let issuer_override = issuer_override.map(str::to_string);
    let failed_access_token = failed_access_token.map(str::to_string);
    tokio::spawn(async move {
        let _guard = guard;
        rotate_xai_tokens_locked(
            &state_dir,
            issuer_override.as_deref(),
            force_refresh,
            failed_access_token.as_deref(),
            &current.access_token,
            broker_from_owner,
            on_rotated_broadcast,
        )
        .await
    })
    .await
    .unwrap_or_else(|_| {
        Err(XaiAuthError::Transport(
            "xAI token refresh was interrupted".into(),
        ))
    })
}

/// Rotate and save the stored tokens. The caller must hold the state-dir refresh lock and run
/// this in a task that is never cancelled half-way.
async fn rotate_xai_tokens_locked(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force_refresh: bool,
    failed_access_token: Option<&str>,
    previous_access_token: &str,
    broker_from_owner: Option<XaiFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<XaiOAuthTokens, XaiAuthError> {
    // Re-check disk under lock so concurrent callers (including forced 401 retries) coalesce onto
    // a single rotation when another caller already rotated past `failed_access_token`.
    let now_after_lock = now_epoch_secs();
    let Some((reloaded, expected_rev)) = load_xai_tokens_with_revision(state_dir) else {
        crate::voice_xai_grok::clear_cached_xai_client_secret();
        return Err(XaiAuthError::Missing);
    };
    let still_rejected = failed_access_token
        .is_some_and(|bad| reloaded.access_token == bad.trim());
    let still_needs_forced = if failed_access_token.is_some() {
        still_rejected
    } else {
        force_refresh && reloaded.access_token == previous_access_token
    };
    if !still_needs_forced && !token_needs_refresh(&reloaded, now_after_lock) {
        return Ok(reloaded);
    }

    // Layer 2 Flock collision guard: strictly one authority rotates a single-use refresh token.
    if let Some(broker) = broker_from_owner {
        let broker_failed = failed_access_token
            .map(str::to_string)
            .or_else(|| still_needs_forced.then(|| reloaded.access_token.clone()));
        match broker(state_dir.to_path_buf(), still_needs_forced, broker_failed).await {
            crate::ai_auth_store::FlockRefreshOutcome::Brokered((brokered, inc_rev)) => {
                match crate::ai_auth_store::commit_provider_refresh(
                    state_dir,
                    XAI_AUTH_PROVIDER_ID,
                    &reloaded.access_token,
                    reloaded.refresh_token.as_deref(),
                    expected_rev.as_ref(),
                    stored_from_xai_tokens(&brokered),
                    inc_rev,
                    brokered.owner_unit_id.as_deref(),
                )
                .map_err(XaiAuthError::Storage)?
                {
                    crate::ai_auth_store::RefreshCommitOutcome::Committed(_) => return Ok(brokered),
                    crate::ai_auth_store::RefreshCommitOutcome::Disconnected => {
                        crate::voice_xai_grok::clear_cached_xai_client_secret();
                        return Err(XaiAuthError::Missing);
                    }
                    crate::ai_auth_store::RefreshCommitOutcome::Superseded(newer) => {
                        return xai_tokens_from_stored(&newer).ok_or(XaiAuthError::Missing);
                    }
                }
            }
            crate::ai_auth_store::FlockRefreshOutcome::OwnerUnavailable(reason) => {
                return Err(XaiAuthError::OwnerUnavailable(reason));
            }
            crate::ai_auth_store::FlockRefreshOutcome::LocalOwner => {}
        }
    }

    let Some(refresh_tok) = reloaded.refresh_token.as_deref() else {
        return Err(XaiAuthError::ReloginRequired(
            "stored xAI OAuth token expired and has no refresh_token".into(),
        ));
    };

    let refreshed = refresh_xai_tokens(
        refresh_tok,
        reloaded.token_endpoint.as_deref(),
        issuer_override,
        reloaded.owner_unit_id.clone(),
    )
    .await?;
    match crate::ai_auth_store::commit_provider_refresh(
        state_dir,
        XAI_AUTH_PROVIDER_ID,
        &reloaded.access_token,
        reloaded.refresh_token.as_deref(),
        expected_rev.as_ref(),
        stored_from_xai_tokens(&refreshed),
        None,
        refreshed.owner_unit_id.as_deref(),
    )
    .map_err(XaiAuthError::Storage)?
    {
        crate::ai_auth_store::RefreshCommitOutcome::Committed(_) => {
            if let Some(notify) = on_rotated_broadcast {
                notify();
            }
            log::info!(
                event = "xai_oauth_refreshed",
                has_refresh_token = refreshed.refresh_token.is_some();
                "xAI oauth access token refreshed"
            );
            Ok(refreshed)
        }
        crate::ai_auth_store::RefreshCommitOutcome::Disconnected => {
            crate::voice_xai_grok::clear_cached_xai_client_secret();
            Err(XaiAuthError::Missing)
        }
        crate::ai_auth_store::RefreshCommitOutcome::Superseded(newer) => {
            xai_tokens_from_stored(&newer).ok_or(XaiAuthError::Missing)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn fake_jwt(iat: u64, exp: u64) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::json!({ "iat": iat, "exp": exp }).to_string());
        format!("{header}.{body}.sig")
    }

    async fn spawn_mock_xai_oauth_server(
        handler: impl Fn(String, String, String) -> (u16, String) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_srv = base.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                let b = base_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                    let (status, resp_body) = h(b, path, body);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        base
    }

    #[test]
    fn shared_http_client_is_reused_across_calls() {
        let a = build_http_client().unwrap();
        let b = build_http_client().unwrap();
        assert!(std::ptr::eq(a, b));
    }

    #[test]
    fn adaptive_skew_and_retired_endpoint_guard() {
        let now = now_epoch_secs();
        let short_jwt = fake_jwt(now, now + 900); // 15 min -> 180s skew
        assert_eq!(proactive_refresh_skew_secs(&short_jwt), 180);
        let long_jwt = fake_jwt(now, now + 21_600); // 6 h -> capped at 3600s
        assert_eq!(proactive_refresh_skew_secs(&long_jwt), 3_600);

        assert!(is_retired_token_endpoint("https://auth.x.ai/oauth/token"));
        assert!(!is_retired_token_endpoint("https://auth.x.ai/oauth2/token"));
        assert!(validate_xai_oauth_endpoint("https://evil.example/oauth2/token", None).is_err());
        assert!(validate_xai_oauth_endpoint("https://auth.x.ai/oauth2/token", None).is_ok());
    }

    #[test]
    fn debug_redacts_xai_secrets() {
        let fake_access = ["xai", "fixture", "val", "01"].join("-");
        let fake_refresh = ["xai", "fixture", "rot", "02"].join("-");
        let tok = XaiOAuthTokens {
            access_token: fake_access.clone(),
            refresh_token: Some(fake_refresh.clone()),
            expires_at: Some(12345),
            token_endpoint: Some("https://auth.x.ai/oauth2/token".into()),
            owner_unit_id: Some("unit-1".into()),
        };
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains(&fake_access));
        assert!(!dbg.contains(&fake_refresh));
        assert!(dbg.contains("<redacted>"));
    }

    #[tokio::test]
    async fn xai_device_code_discovery_poll_and_coalesced_refresh_end_to_end() {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let poll_c = Arc::clone(&poll_count);
        let refresh_c = Arc::clone(&refresh_count);

        let now = now_epoch_secs();
        let expiring_jwt = fake_jwt(now.saturating_sub(800), now + 60);
        let fresh_jwt = fake_jwt(now, now + 21_600);
        let exp_srv = expiring_jwt.clone();
        let fresh_srv = fresh_jwt.clone();

        let issuer = spawn_mock_xai_oauth_server(move |base, path, body| match path.as_str() {
            "/.well-known/openid-configuration" => (
                200,
                serde_json::json!({
                    "authorization_endpoint": format!("{base}/oauth2/authorize"),
                    "token_endpoint": format!("{base}/oauth2/token")
                })
                .to_string(),
            ),
            "/oauth2/device/code" => (
                200,
                serde_json::json!({
                    "device_code": "xai_dev_123",
                    "user_code": "GROK-4242",
                    "verification_uri": format!("{base}/device"),
                    "verification_uri_complete": format!("{base}/device?user_code=GROK-4242"),
                    "expires_in": 600,
                    "interval": 3
                })
                .to_string(),
            ),
            "/oauth2/token" => {
                if body.contains("device_code") {
                    let n = poll_c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (400, serde_json::json!({"error": "authorization_pending"}).to_string())
                    } else {
                        (
                            200,
                            serde_json::json!({
                                "access_token": exp_srv,
                                "refresh_token": "xai_rt_1",
                                "token_type": "Bearer"
                            })
                            .to_string(),
                        )
                    }
                } else {
                    refresh_c.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        serde_json::json!({
                            "access_token": fresh_srv,
                            "refresh_token": "xai_rt_2",
                            "token_type": "Bearer"
                        })
                        .to_string(),
                    )
                }
            }
            _ => (404, "{}".into()),
        })
        .await;

        let challenge = start_xai_device_code_login(Some(&issuer)).await.unwrap();
        assert_eq!(challenge.user_code, "GROK-4242");
        assert!(challenge.token_endpoint.ends_with("/oauth2/token"));

        assert_eq!(
            poll_xai_device_code_once(&challenge, Some(&issuer))
                .await
                .unwrap(),
            XaiDevicePollOutcome::Pending
        );
        let XaiDevicePollOutcome::Authorized(mut initial) =
            poll_xai_device_code_once(&challenge, Some(&issuer))
                .await
                .unwrap()
        else {
            panic!("expected Authorized");
        };
        initial.owner_unit_id = Some("unit-kitchen".into());

        let dir = tempfile::tempdir().unwrap();
        save_xai_tokens(dir.path(), &initial).unwrap();

        let (r1, r2) = tokio::join!(
            resolve_xai_access_token(dir.path(), Some(&issuer), false),
            resolve_xai_access_token(dir.path(), Some(&issuer), false),
        );
        let t1 = r1.unwrap();
        let t2 = r2.unwrap();
        assert_eq!(t1.access_token, fresh_jwt);
        assert_eq!(t2.access_token, fresh_jwt);
        assert_eq!(t1.refresh_token.as_deref(), Some("xai_rt_2"));
        assert_eq!(t1.owner_unit_id.as_deref(), Some("unit-kitchen"));
        assert_eq!(refresh_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn owner_unavailable_never_rotates_single_use_token_locally() {
        let now = now_epoch_secs();
        let exp_jwt = fake_jwt(now - 300, now + 5);
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let issuer = spawn_mock_xai_oauth_server(move |_base, _path, _body| {
            refresh_c.fetch_add(1, Ordering::SeqCst);
            (200, serde_json::json!({ "access_token": "never" }).to_string())
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        save_xai_tokens(
            dir.path(),
            &XaiOAuthTokens {
                access_token: exp_jwt,
                refresh_token: Some(["xai", "rt", "owner", "1"].join("-")),
                expires_at: Some(now + 5),
                token_endpoint: Some(format!("{issuer}/oauth2/token")),
                owner_unit_id: Some(uuid::Uuid::new_v4().to_string()),
            },
        )
        .unwrap();

        let broker: XaiFlockRefreshHook = Arc::new(|_dir, _force, _failed| {
            Box::pin(async {
                crate::ai_auth_store::FlockRefreshOutcome::OwnerUnavailable(
                    "simulated broker timeout".into(),
                )
            })
        });
        let err = resolve_xai_access_token_with_flock(
            dir.path(),
            Some(&issuer),
            false,
            Some(broker),
            None,
        )
        .await
        .expect_err("follower must NOT locally rotate xAI token when owner is unavailable");
        assert!(matches!(err, XaiAuthError::OwnerUnavailable(_)), "got {err:?}");
        assert_eq!(refresh_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn forced_unauthorized_refreshes_coalesce_onto_single_rotation() {
        let now = now_epoch_secs();
        let revoked_jwt = fake_jwt(now - 60, now + 7200);
        let fresh_jwt = fake_jwt(now, now + 14400);
        let fresh_srv = fresh_jwt.clone();
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let issuer = spawn_mock_xai_oauth_server(move |_base, path, _body| {
            if path == "/oauth2/token" {
                refresh_c.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                let next_rt = ["xai", "rt", "coal", "2"].join("-");
                (
                    200,
                    serde_json::json!({
                        "access_token": fresh_srv,
                        "refresh_token": next_rt,
                        "token_type": "Bearer"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        save_xai_tokens(
            dir.path(),
            &XaiOAuthTokens {
                access_token: revoked_jwt.clone(),
                refresh_token: Some(["xai", "rt", "coal", "1"].join("-")),
                expires_at: Some(now + 7200),
                token_endpoint: Some(format!("{issuer}/oauth2/token")),
                owner_unit_id: None,
            },
        )
        .unwrap();

        let (r1, r2) = tokio::join!(
            resolve_xai_access_token_after_unauthorized(
                dir.path(),
                Some(&issuer),
                &revoked_jwt,
                None,
                None,
            ),
            resolve_xai_access_token_after_unauthorized(
                dir.path(),
                Some(&issuer),
                &revoked_jwt,
                None,
                None,
            ),
        );
        assert_eq!(r1.unwrap().access_token, fresh_jwt);
        assert_eq!(r2.unwrap().access_token, fresh_jwt);
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            1,
            "concurrent forced xAI 401 retries must coalesce to ONE rotation"
        );
    }

    // Multi-threaded because the mock token server blocks its worker until released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn dropped_caller_never_loses_the_rotated_single_use_token() {
        let now = now_epoch_secs();
        let old_rt = ["xai", "rt", "drop", "1"].join("-");
        let new_rt = ["xai", "rt", "drop", "2"].join("-");
        let fresh_jwt = fake_jwt(now, now + 14400);
        let (fresh_srv, new_rt_srv) = (fresh_jwt.clone(), new_rt.clone());
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = StdMutex::new(release_rx);
        let issuer = spawn_mock_xai_oauth_server(move |_base, path, _body| {
            if path != "/oauth2/token" {
                return (404, "{}".into());
            }
            refresh_c.fetch_add(1, Ordering::SeqCst);
            let _ = seen_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            (
                200,
                serde_json::json!({ "access_token": fresh_srv, "refresh_token": new_rt_srv }).to_string(),
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        save_xai_tokens(
            dir.path(),
            &XaiOAuthTokens {
                access_token: fake_jwt(now, now + 5),
                refresh_token: Some(old_rt.clone()),
                expires_at: Some(now + 5),
                token_endpoint: Some(format!("{issuer}/oauth2/token")),
                owner_unit_id: None,
            },
        )
        .unwrap();

        let (caller_dir, caller_issuer) = (dir.path().to_path_buf(), issuer.clone());
        let caller = tokio::spawn(async move {
            resolve_xai_access_token(&caller_dir, Some(&caller_issuer), false).await
        });
        tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
            .await
            .expect("the token request must reach the server")
            .expect("mock server alive");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        // Negative control: the server spent the old token, but nothing new is saved yet.
        let stored_rt = || load_xai_tokens_readonly(dir.path()).and_then(|t| t.refresh_token);
        assert_eq!(stored_rt().as_deref(), Some(old_rt.as_str()));

        release_tx.send(()).unwrap();
        for _ in 0..500 {
            if stored_rt().as_deref() == Some(new_rt.as_str()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stored_rt().as_deref(), Some(new_rt.as_str()));

        // The lock was released and the saved token serves the next caller without a rotation.
        let next = resolve_xai_access_token(dir.path(), Some(&issuer), false)
            .await
            .unwrap();
        assert_eq!(next.access_token, fresh_jwt);
        assert_eq!(refresh_count.load(Ordering::SeqCst), 1);
    }
}
