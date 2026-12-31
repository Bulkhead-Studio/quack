// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! OpenAI Codex ("Sign in with ChatGPT") OAuth device-code login, JWT claim extraction,
//! and coalesced proactive token refresh backed by `<state_dir>/ai-auth.json` (`0600`).
//!
//! Keeps Quack's own independent OAuth session under provider key `"openai_codex"` (never
//! touching `~/.codex/auth.json`) so single-use refresh-token rotation never logs out other
//! Codex clients on another machine.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

/// Provider ID stored inside `<state_dir>/ai-auth.json` for Sign in with ChatGPT.
pub const CODEX_AUTH_PROVIDER_ID: &str = "openai_codex";

/// Public Codex OAuth client ID used by OpenAI's device-code flow.
pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Canonical OpenAI OAuth issuer.
pub const CODEX_OAUTH_ISSUER: &str = "https://auth.openai.com";

/// Canonical ChatGPT Codex backend base URL.
pub const CODEX_BACKEND_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Refresh access tokens proactively when <= 120 s remain before JWT `exp`.
pub const CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECS: u64 = 120;

/// Maximum bounded HTTP response size for OAuth endpoints (256 KiB).
const MAX_OAUTH_RESPONSE_BYTES: usize = 256 * 1024;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const DEVICE_CODE_TTL_SECS: u64 = 15 * 60;

/// Device-code challenge returned by `POST {issuer}/api/accounts/deviceauth/usercode`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexDeviceChallenge {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_url: String,
    pub interval_secs: u64,
    pub expires_at: u64,
}

/// Poll outcome from `POST {issuer}/api/accounts/deviceauth/token`.
#[derive(Clone, PartialEq, Eq)]
pub enum CodexDevicePollOutcome {
    Pending,
    Authorized {
        authorization_code: String,
        code_verifier: String,
    },
}

impl fmt::Debug for CodexDevicePollOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => f.write_str("Pending"),
            Self::Authorized { .. } => f
                .debug_struct("Authorized")
                .field("authorization_code", &"<redacted>")
                .field("code_verifier", &"<redacted>")
                .finish(),
        }
    }
}

/// Decoded non-secret workspace metadata extracted from the Codex OAuth JWT payload.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CodexJwtClaims {
    pub exp: Option<u64>,
    pub account_id: Option<String>,
    pub residency: Option<String>,
}

/// Resolved Codex OAuth tokens (redacted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct CodexOAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub account_id: Option<String>,
    pub residency: Option<String>,
    pub owner_unit_id: Option<String>,
}

impl fmt::Debug for CodexOAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexOAuthTokens")
            .field("access_token", &"<redacted>")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .field("account_id", &self.account_id)
            .field("residency", &self.residency)
            .field("owner_unit_id", &self.owner_unit_id)
            .finish()
    }
}

/// Structured error for Codex OAuth operations (never embeds secret token values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexAuthError {
    Missing,
    ReloginRequired(String),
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

impl fmt::Display for CodexAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str(
                "Sign in with ChatGPT is not connected yet (sign in via Phone Companion or `quackctl codex-login`)",
            ),
            Self::ReloginRequired(msg) => write!(f, "ChatGPT sign-in requires re-authentication: {msg}"),
            Self::RateLimited {
                retry_after_secs,
                detail,
            } => {
                if let Some(secs) = retry_after_secs {
                    write!(f, "OpenAI OAuth rate-limited (retry after {secs}s): {detail}")
                } else {
                    write!(f, "OpenAI OAuth rate-limited: {detail}")
                }
            }
            Self::Http { status, detail } => write!(f, "OpenAI OAuth HTTP {status}: {detail}"),
            Self::Transport(msg) => write!(f, "OpenAI OAuth transport error: {msg}"),
            Self::OwnerUnavailable(msg) => {
                write!(f, "ChatGPT subscription owner unit unavailable: {msg}")
            }
            Self::Storage(msg) => write!(f, "Codex auth storage error: {msg}"),
        }
    }
}

impl std::error::Error for CodexAuthError {}

/// On-disk record compatible with `companion.rs::PersistedAiAuth`.
fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn build_oauth_http_client() -> Result<reqwest::Client, CodexAuthError> {
    crate::voice::ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(OAUTH_HTTP_TIMEOUT)
        .build()
        .map_err(|e| CodexAuthError::Transport(e.to_string()))
}

fn normalized_issuer(issuer_override: Option<&str>) -> String {
    let raw = issuer_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CODEX_OAUTH_ISSUER);
    raw.trim_end_matches('/').to_string()
}

fn valid_token_str(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.chars().any(char::is_control)
}

async fn read_bounded_bytes(resp: reqwest::Response) -> Result<Vec<u8>, CodexAuthError> {
    let mut out = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                CodexAuthError::Transport("oauth request timed out".into())
            } else {
                CodexAuthError::Transport(e.without_url().to_string())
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
            if let Some(s) = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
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

/// Decode non-secret claims (`exp`, `chatgpt_account_id`, `chatgpt_data_residency` /
/// `chatgpt_compute_residency`) from a Codex OAuth JWT access token.
pub fn decode_codex_jwt_claims(access_token: &str) -> CodexJwtClaims {
    let mut parts = access_token.trim().split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return CodexJwtClaims::default();
    };
    if payload_b64.is_empty() {
        return CodexJwtClaims::default();
    }
    let decoded = match URL_SAFE_NO_PAD.decode(payload_b64.trim_end_matches('=')) {
        Ok(b) => b,
        Err(_) => return CodexJwtClaims::default(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&decoded) else {
        return CodexJwtClaims::default();
    };
    let exp = val
        .get("exp")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)));
    let auth_ns = val.get("https://api.openai.com/auth");
    let account_id = auth_ns
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let residency = auth_ns
        .and_then(|a| {
            a.get("chatgpt_data_residency")
                .or_else(|| a.get("chatgpt_compute_residency"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    CodexJwtClaims {
        exp,
        account_id,
        residency,
    }
}

/// Returns `true` when the official `https://chatgpt.com/backend-api/codex` endpoint is targeted.
pub fn is_official_codex_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let path = url.path().trim_end_matches('/');
    url.scheme() == "https"
        && url.host_str() == Some("chatgpt.com")
        && matches!(url.port(), None | Some(443))
        && (path == "/backend-api/codex" || path.starts_with("/backend-api/codex/"))
}

/// Build the required identity + workspace + bearer headers for ChatGPT Codex requests.
pub fn codex_request_headers(
    access_token: &str,
    base_url: &str,
) -> Result<HeaderMap, CodexAuthError> {
    let mut headers = HeaderMap::new();
    let auth_val = HeaderValue::from_str(&format!("Bearer {}", access_token.trim()))
        .map_err(|e| CodexAuthError::Storage(format!("invalid bearer header: {e}")))?;
    headers.insert(AUTHORIZATION, auth_val);

    let (ua, originator) = if is_official_codex_base_url(base_url) {
        (
            format!("Quack/{}", env!("CARGO_PKG_VERSION")),
            "quack",
        )
    } else {
        (
            format!("codex_cli_rs/0.0.0 (Quack/{})", env!("CARGO_PKG_VERSION")),
            "codex_cli_rs",
        )
    };
    if let Ok(v) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Ok(v) = HeaderValue::from_str(originator) {
        headers.insert(HeaderName::from_static("originator"), v);
    }

    let claims = decode_codex_jwt_claims(access_token);
    if let Some(acct) = claims.account_id
        && let Ok(v) = HeaderValue::from_str(&acct)
    {
        headers.insert(HeaderName::from_static("chatgpt-account-id"), v);
    }
    if let Some(residency) = claims.residency
        && let Ok(v) = HeaderValue::from_str(&residency)
    {
        headers.insert(
            HeaderName::from_static("x-openai-internal-codex-residency"),
            v,
        );
    }
    Ok(headers)
}

/// Step 1 of Codex Device-Code Login: request a user code and verification URL.
pub async fn start_device_code_login(
    issuer_override: Option<&str>,
) -> Result<CodexDeviceChallenge, CodexAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let client = build_oauth_http_client()?;
    let url = format!("{issuer}/api/accounts/deviceauth/usercode");
    let resp = client
        .post(&url)
        .header(CONTENT_TYPE, "application/json")
        .json(&json!({ "client_id": CODEX_OAUTH_CLIENT_ID }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                CodexAuthError::Transport("oauth request timed out".into())
            } else {
                CodexAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 429 {
        return Err(CodexAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if status != 200 {
        return Err(CodexAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }

    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| CodexAuthError::Transport(format!("invalid deviceauth json: {e}")))?;
    let device_auth_id = parsed
        .get("device_auth_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CodexAuthError::Transport("deviceauth missing device_auth_id".into()))?
        .to_string();
    let user_code = parsed
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CodexAuthError::Transport("deviceauth missing user_code".into()))?
        .to_string();
    let interval_secs = parsed
        .get("interval")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(5)
        .max(3);

    Ok(CodexDeviceChallenge {
        device_auth_id,
        user_code,
        verification_url: format!("{issuer}/codex/device"),
        interval_secs,
        expires_at: now_epoch_secs().saturating_add(DEVICE_CODE_TTL_SECS),
    })
}

/// Step 2 of Codex Device-Code Login: poll once for completion (HTTP 403/404 = still pending).
pub async fn poll_device_code_once(
    challenge: &CodexDeviceChallenge,
    issuer_override: Option<&str>,
) -> Result<CodexDevicePollOutcome, CodexAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let client = build_oauth_http_client()?;
    let url = format!("{issuer}/api/accounts/deviceauth/token");
    let resp = client
        .post(&url)
        .header(CONTENT_TYPE, "application/json")
        .json(&json!({
            "device_auth_id": challenge.device_auth_id,
            "user_code": challenge.user_code,
        }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                CodexAuthError::Transport("oauth request timed out".into())
            } else {
                CodexAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 403 || status == 404 {
        return Ok(CodexDevicePollOutcome::Pending);
    }
    if status == 429 {
        return Err(CodexAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if status != 200 {
        return Err(CodexAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }

    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| CodexAuthError::Transport(format!("invalid deviceauth poll json: {e}")))?;
    let authorization_code = parsed
        .get("authorization_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .ok_or_else(|| {
            CodexAuthError::Transport("deviceauth poll missing authorization_code".into())
        })?
        .to_string();
    let code_verifier = parsed
        .get("code_verifier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .ok_or_else(|| {
            CodexAuthError::Transport("deviceauth poll missing code_verifier".into())
        })?
        .to_string();

    Ok(CodexDevicePollOutcome::Authorized {
        authorization_code,
        code_verifier,
    })
}

fn parse_token_response(bytes: &[u8]) -> Result<CodexOAuthTokens, CodexAuthError> {
    let parsed: Value = serde_json::from_slice(bytes)
        .map_err(|e| CodexAuthError::Transport(format!("invalid oauth token json: {e}")))?;
    let access_token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .ok_or_else(|| {
            CodexAuthError::Transport("oauth token response missing access_token".into())
        })?
        .to_string();
    let refresh_token = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_token_str(s))
        .map(str::to_string);
    let claims = decode_codex_jwt_claims(&access_token);
    let expires_at = claims.exp.or_else(|| {
        parsed
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(|secs| now_epoch_secs().saturating_add(secs))
    });
    Ok(CodexOAuthTokens {
        access_token,
        refresh_token,
        expires_at,
        account_id: claims.account_id,
        residency: claims.residency,
        owner_unit_id: None,
    })
}

fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("https://localhost/").expect("valid static url");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or("").to_string()
}

/// Step 3 of Codex Device-Code Login: exchange the authorization code for OAuth tokens.
pub async fn exchange_device_authorization_code(
    authorization_code: &str,
    code_verifier: &str,
    issuer_override: Option<&str>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let client = build_oauth_http_client()?;
    let token_url = format!("{issuer}/oauth/token");
    let redirect_uri = format!("{issuer}/deviceauth/callback");
    let form = encode_form_pairs(&[
        ("grant_type", "authorization_code"),
        ("code", authorization_code.trim()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", CODEX_OAUTH_CLIENT_ID),
        ("code_verifier", code_verifier.trim()),
    ]);
    let resp = client
        .post(&token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                CodexAuthError::Transport("oauth request timed out".into())
            } else {
                CodexAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 429 {
        return Err(CodexAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if status != 200 {
        return Err(CodexAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }
    parse_token_response(&body)
}

/// Refresh a Codex OAuth access token using its single-use rotating `refresh_token`.
pub async fn refresh_codex_tokens(
    refresh_token: &str,
    issuer_override: Option<&str>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    let issuer = normalized_issuer(issuer_override);
    let client = build_oauth_http_client()?;
    let token_url = format!("{issuer}/oauth/token");
    let form = encode_form_pairs(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.trim()),
        ("client_id", CODEX_OAUTH_CLIENT_ID),
    ]);
    let resp = client
        .post(&token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                CodexAuthError::Transport("oauth request timed out".into())
            } else {
                CodexAuthError::Transport(e.without_url().to_string())
            }
        })?;

    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_bounded_bytes(resp).await?;

    if status == 429 {
        return Err(CodexAuthError::RateLimited {
            retry_after_secs: retry_after,
            detail: sanitize_http_detail(&body),
        });
    }
    if matches!(status, 400 | 401 | 403) {
        return Err(CodexAuthError::ReloginRequired(sanitize_http_detail(&body)));
    }
    if status != 200 {
        return Err(CodexAuthError::Http {
            status,
            detail: sanitize_http_detail(&body),
        });
    }
    let mut tokens = parse_token_response(&body)?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.trim().to_string());
    }
    Ok(tokens)
}

fn codex_tokens_from_stored(entry: &crate::ai_auth_store::StoredAuthCredential) -> Option<CodexOAuthTokens> {
    if !valid_token_str(&entry.credential) {
        return None;
    }
    let claims = decode_codex_jwt_claims(&entry.credential);
    Some(CodexOAuthTokens {
        access_token: entry.credential.trim().to_string(),
        refresh_token: entry
            .refresh_token
            .as_deref()
            .filter(|s| valid_token_str(s))
            .map(|s| s.trim().to_string()),
        expires_at: entry.expires_at.or(claims.exp),
        account_id: entry.account_id.clone().or(claims.account_id),
        residency: entry.residency.clone().or(claims.residency),
        owner_unit_id: entry.owner_unit_id.clone(),
    })
}

fn stored_from_codex_tokens(tokens: &CodexOAuthTokens) -> crate::ai_auth_store::StoredAuthCredential {
    crate::ai_auth_store::StoredAuthCredential {
        credential: tokens.access_token.clone(),
        refresh_token: tokens.refresh_token.clone(),
        source: "oauth".to_string(),
        updated_at: now_epoch_secs(),
        expires_at: tokens.expires_at,
        account_id: tokens.account_id.clone(),
        residency: tokens.residency.clone(),
        token_endpoint: None,
        owner_unit_id: tokens.owner_unit_id.clone(),
    }
}

/// Persist Codex OAuth tokens atomically (`0600`) under `"openai_codex"` in `<state_dir>/ai-auth.json`,
/// advancing the provider Lamport revision so Flock sync observes CLI and Companion logins alike.
pub fn save_codex_tokens(
    state_dir: &Path,
    tokens: &CodexOAuthTokens,
) -> Result<(), CodexAuthError> {
    crate::ai_auth_store::save_provider_credential(
        state_dir,
        CODEX_AUTH_PROVIDER_ID,
        stored_from_codex_tokens(tokens),
        tokens.owner_unit_id.as_deref(),
    )
    .map(|_| ())
    .map_err(CodexAuthError::Storage)
}

/// Read stored Codex OAuth tokens without refreshing (for status / readiness checks).
pub fn load_codex_tokens_readonly(state_dir: &Path) -> Option<CodexOAuthTokens> {
    let file = crate::ai_auth_store::read_ai_auth_readonly(state_dir).ok()?;
    let entry = file.providers.get(CODEX_AUTH_PROVIDER_ID)?;
    codex_tokens_from_stored(entry)
}

fn load_codex_tokens_with_revision(
    state_dir: &Path,
) -> Option<(CodexOAuthTokens, Option<crate::family_link::AiAuthFlockRevision>)> {
    let file = crate::ai_auth_store::read_ai_auth_readonly(state_dir).ok()?;
    let entry = file.providers.get(CODEX_AUTH_PROVIDER_ID)?;
    let tokens = codex_tokens_from_stored(entry)?;
    let rev = file.provider_revisions.get(CODEX_AUTH_PROVIDER_ID).cloned();
    Some((tokens, rev))
}

/// Fast non-network check for whether `"openai_codex"` is configured in `<state_dir>/ai-auth.json`.
pub fn has_codex_credentials(state_dir: &Path) -> bool {
    load_codex_tokens_readonly(state_dir).is_some()
}

fn token_needs_refresh(tokens: &CodexOAuthTokens, now_epoch: u64) -> bool {
    tokens
        .expires_at
        .is_some_and(|exp| now_epoch.saturating_add(CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECS) >= exp)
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

/// Optional Flock refresh hook for single-use Codex refresh-token brokering across SameHome units.
/// Accepts `(state_dir, force, failed_access_token)` and returns a typed [`FlockRefreshOutcome`]
/// distinguishing local ownership from an unreachable owner so followers never double-spend
/// single-use refresh tokens.
pub type CodexFlockRefreshHook = Arc<
    dyn Fn(
            PathBuf,
            bool,
            Option<String>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::ai_auth_store::FlockRefreshOutcome<(
                            CodexOAuthTokens,
                            Option<crate::family_link::AiAuthFlockRevision>,
                        )>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// Resolve a fresh Codex OAuth access token from `<state_dir>/ai-auth.json`, coalescing
/// concurrent proactive refreshes and atomically persisting rotated refresh tokens (`0600`).
pub async fn resolve_codex_access_token(
    state_dir: &Path,
    issuer_override: Option<&str>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    resolve_codex_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        false,
        None,
        None,
        None,
    )
    .await
}

/// Same as [`resolve_codex_access_token`], optionally forcing an immediate refresh (or coalescing
/// concurrent forced retries against a specific rejected `failed_access_token`).
pub async fn resolve_codex_access_token_forced(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force: bool,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    resolve_codex_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        force,
        None,
        None,
        None,
    )
    .await
}

/// Same as [`resolve_codex_access_token_forced`], coalescing forced refreshes when another caller
/// already rotated past `failed_access_token`.
pub async fn resolve_codex_access_token_with_failed(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force: bool,
    failed_access_token: Option<&str>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    resolve_codex_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        force,
        failed_access_token,
        None,
        None,
    )
    .await
}

/// Same as [`resolve_codex_access_token`], with optional Flock owner-brokering and post-refresh
/// broadcast so all SameHome units stay on one single-use refresh chain.
pub async fn resolve_codex_access_token_with_flock(
    state_dir: &Path,
    issuer_override: Option<&str>,
    broker_from_owner: Option<CodexFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    resolve_codex_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        false,
        None,
        broker_from_owner,
        on_rotated_broadcast,
    )
    .await
}

/// Retry-after-401 helper: forces a coalesced refresh only if disk still holds `failed_access_token`
/// (otherwise returns the already-rotated token without burning another single-use refresh).
pub async fn resolve_codex_access_token_after_unauthorized(
    state_dir: &Path,
    issuer_override: Option<&str>,
    failed_access_token: &str,
    broker_from_owner: Option<CodexFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    resolve_codex_access_token_with_flock_inner(
        state_dir,
        issuer_override,
        true,
        Some(failed_access_token),
        broker_from_owner,
        on_rotated_broadcast,
    )
    .await
}

async fn resolve_codex_access_token_with_flock_inner(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force: bool,
    failed_access_token: Option<&str>,
    broker_from_owner: Option<CodexFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    let now = now_epoch_secs();
    let Some((current, _)) = load_codex_tokens_with_revision(state_dir) else {
        return Err(CodexAuthError::Missing);
    };
    let current_is_rejected = failed_access_token
        .is_some_and(|bad| current.access_token == bad.trim());
    let needs_forced = if failed_access_token.is_some() {
        current_is_rejected
    } else {
        force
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
        rotate_codex_tokens_locked(
            &state_dir,
            issuer_override.as_deref(),
            force,
            failed_access_token.as_deref(),
            &current.access_token,
            broker_from_owner,
            on_rotated_broadcast,
        )
        .await
    })
    .await
    .unwrap_or_else(|_| {
        Err(CodexAuthError::Transport(
            "ChatGPT token refresh was interrupted".into(),
        ))
    })
}

/// Rotate and save the stored tokens. The caller must hold the state-dir refresh lock and run
/// this in a task that is never cancelled half-way.
async fn rotate_codex_tokens_locked(
    state_dir: &Path,
    issuer_override: Option<&str>,
    force: bool,
    failed_access_token: Option<&str>,
    previous_access_token: &str,
    broker_from_owner: Option<CodexFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<CodexOAuthTokens, CodexAuthError> {
    // Re-check disk under lock so concurrent callers (including forced 401 retries) coalesce onto
    // a single rotation when another caller already rotated past `failed_access_token`.
    let now_after_lock = now_epoch_secs();
    let Some((reloaded, expected_rev)) = load_codex_tokens_with_revision(state_dir) else {
        return Err(CodexAuthError::Missing);
    };
    let still_rejected = failed_access_token
        .is_some_and(|bad| reloaded.access_token == bad.trim());
    let still_needs_forced = if failed_access_token.is_some() {
        still_rejected
    } else {
        force && reloaded.access_token == previous_access_token
    };
    if !still_needs_forced && !token_needs_refresh(&reloaded, now_after_lock) {
        return Ok(reloaded);
    }

    if let Some(broker) = broker_from_owner {
        let broker_failed = failed_access_token
            .map(str::to_string)
            .or_else(|| still_needs_forced.then(|| reloaded.access_token.clone()));
        match broker(state_dir.to_path_buf(), still_needs_forced, broker_failed).await {
            crate::ai_auth_store::FlockRefreshOutcome::Brokered((brokered, inc_rev)) => {
                match crate::ai_auth_store::commit_provider_refresh(
                    state_dir,
                    CODEX_AUTH_PROVIDER_ID,
                    &reloaded.access_token,
                    reloaded.refresh_token.as_deref(),
                    expected_rev.as_ref(),
                    stored_from_codex_tokens(&brokered),
                    inc_rev,
                    brokered.owner_unit_id.as_deref(),
                )
                .map_err(CodexAuthError::Storage)?
                {
                    crate::ai_auth_store::RefreshCommitOutcome::Committed(_) => return Ok(brokered),
                    crate::ai_auth_store::RefreshCommitOutcome::Disconnected => {
                        return Err(CodexAuthError::Missing);
                    }
                    crate::ai_auth_store::RefreshCommitOutcome::Superseded(newer) => {
                        return codex_tokens_from_stored(&newer).ok_or(CodexAuthError::Missing);
                    }
                }
            }
            crate::ai_auth_store::FlockRefreshOutcome::OwnerUnavailable(reason) => {
                // Single-authority invariant: NEVER fall back to local rotation of a single-use
                // refresh token when a trusted SameHome owner peer exists but could not be reached.
                return Err(CodexAuthError::OwnerUnavailable(reason));
            }
            crate::ai_auth_store::FlockRefreshOutcome::LocalOwner => {}
        }
    }

    let Some(refresh_tok) = reloaded.refresh_token.as_deref() else {
        return Err(CodexAuthError::ReloginRequired(
            "stored ChatGPT token expired and has no refresh_token".into(),
        ));
    };

    let mut refreshed = refresh_codex_tokens(refresh_tok, issuer_override).await?;
    refreshed.owner_unit_id = reloaded.owner_unit_id.clone();
    match crate::ai_auth_store::commit_provider_refresh(
        state_dir,
        CODEX_AUTH_PROVIDER_ID,
        &reloaded.access_token,
        reloaded.refresh_token.as_deref(),
        expected_rev.as_ref(),
        stored_from_codex_tokens(&refreshed),
        None,
        refreshed.owner_unit_id.as_deref(),
    )
    .map_err(CodexAuthError::Storage)?
    {
        crate::ai_auth_store::RefreshCommitOutcome::Committed(_) => {
            if let Some(notify) = on_rotated_broadcast {
                notify();
            }
            log::info!(
                event = "codex_oauth_refreshed",
                has_account_id = refreshed.account_id.is_some(),
                has_residency = refreshed.residency.is_some();
                "codex oauth access token refreshed"
            );
            Ok(refreshed)
        }
        crate::ai_auth_store::RefreshCommitOutcome::Disconnected => Err(CodexAuthError::Missing),
        crate::ai_auth_store::RefreshCommitOutcome::Superseded(newer) => {
            codex_tokens_from_stored(&newer).ok_or(CodexAuthError::Missing)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn fake_jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{header}.{body}.sig")
    }

    async fn spawn_mock_oauth_server(
        handler: impl Fn(String, String) -> (u16, String) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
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
                    let body = req
                        .split("\r\n\r\n")
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let (status, resp_body) = h(path, body);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn decodes_jwt_claims_and_builds_codex_headers() {
        let token = fake_jwt(json!({
            "exp": 1_900_000_000u64,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_family_123",
                "chatgpt_data_residency": "eu",
            }
        }));
        let claims = decode_codex_jwt_claims(&token);
        assert_eq!(claims.exp, Some(1_900_000_000));
        assert_eq!(claims.account_id.as_deref(), Some("acct_family_123"));
        assert_eq!(claims.residency.as_deref(), Some("eu"));

        let headers = codex_request_headers(&token, CODEX_BACKEND_BASE_URL).unwrap();
        assert_eq!(headers["chatgpt-account-id"], "acct_family_123");
        assert_eq!(headers["x-openai-internal-codex-residency"], "eu");
        assert_eq!(headers["originator"], "quack");
        assert!(headers[USER_AGENT].to_str().unwrap().starts_with("Quack/"));
    }

    #[test]
    fn debug_redacts_tokens() {
        let fake_access = ["fixture", "access", "val", "01"].join("-");
        let fake_refresh = ["fixture", "refresh", "val", "02"].join("-");
        let tok = CodexOAuthTokens {
            access_token: fake_access.clone(),
            refresh_token: Some(fake_refresh.clone()),
            expires_at: Some(12345),
            account_id: Some("acct_1".into()),
            residency: None,
            owner_unit_id: None,
        };
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains(&fake_access));
        assert!(!dbg.contains(&fake_refresh));
        assert!(dbg.contains("<redacted>"));
    }

    #[tokio::test]
    async fn device_code_login_and_coalesced_refresh_end_to_end() {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let poll_c = Arc::clone(&poll_count);
        let refresh_c = Arc::clone(&refresh_count);

        let fresh_jwt = fake_jwt(json!({
            "exp": now_epoch_secs() + 3600,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_rotated_99"
            }
        }));
        let expiring_jwt = fake_jwt(json!({
            "exp": now_epoch_secs() + 30,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_initial_01"
            }
        }));
        let fresh_jwt_srv = fresh_jwt.clone();
        let expiring_jwt_srv = expiring_jwt.clone();

        let issuer = spawn_mock_oauth_server(move |path, body| match path.as_str() {
            "/api/accounts/deviceauth/usercode" => (
                200,
                json!({
                    "device_auth_id": "dev_123",
                    "user_code": "QUACK-9000",
                    "interval": "4"
                })
                .to_string(),
            ),
            "/api/accounts/deviceauth/token" => {
                let n = poll_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (404, json!({"error": "authorization_pending"}).to_string())
                } else {
                    (
                        200,
                        json!({
                            "authorization_code": "auth_code_xyz",
                            "code_verifier": "verifier_abc"
                        })
                        .to_string(),
                    )
                }
            }
            "/oauth/token" => {
                if body.contains("grant_type=authorization_code") {
                    (
                        200,
                        json!({
                            "access_token": expiring_jwt_srv,
                            "refresh_token": "rt_initial"
                        })
                        .to_string(),
                    )
                } else {
                    refresh_c.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "access_token": fresh_jwt_srv,
                            "refresh_token": "rt_rotated_2"
                        })
                        .to_string(),
                    )
                }
            }
            _ => (404, "{}".into()),
        })
        .await;

        let challenge = start_device_code_login(Some(&issuer)).await.unwrap();
        assert_eq!(challenge.user_code, "QUACK-9000");
        assert_eq!(challenge.interval_secs, 4);

        let first_poll = poll_device_code_once(&challenge, Some(&issuer)).await.unwrap();
        assert_eq!(first_poll, CodexDevicePollOutcome::Pending);

        let second_poll = poll_device_code_once(&challenge, Some(&issuer)).await.unwrap();
        let CodexDevicePollOutcome::Authorized {
            authorization_code,
            code_verifier,
        } = second_poll
        else {
            panic!("expected Authorized");
        };

        let initial_tokens =
            exchange_device_authorization_code(&authorization_code, &code_verifier, Some(&issuer))
                .await
                .unwrap();
        assert_eq!(initial_tokens.account_id.as_deref(), Some("acct_initial_01"));

        let dir = tempfile::tempdir().unwrap();
        save_codex_tokens(dir.path(), &initial_tokens).unwrap();

        // Two concurrent resolutions on an expiring token must coalesce onto ONE refresh call.
        let (r1, r2) = tokio::join!(
            resolve_codex_access_token(dir.path(), Some(&issuer)),
            resolve_codex_access_token(dir.path(), Some(&issuer)),
        );
        let t1 = r1.unwrap();
        let t2 = r2.unwrap();
        assert_eq!(t1.access_token, fresh_jwt);
        assert_eq!(t2.access_token, fresh_jwt);
        assert_eq!(t1.refresh_token.as_deref(), Some("rt_rotated_2"));
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            1,
            "concurrent Codex refreshes must coalesce"
        );
    }

    #[tokio::test]
    async fn owner_unavailable_never_rotates_single_use_token_locally() {
        let now = now_epoch_secs();
        let expiring_jwt = fake_jwt(json!({ "exp": now + 10 }));
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let issuer = spawn_mock_oauth_server(move |_path, _body| {
            refresh_c.fetch_add(1, Ordering::SeqCst);
            (200, json!({ "access_token": "should-not-run" }).to_string())
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let init_rt = ["rt", "owner", "single", "use"].join("-");
        save_codex_tokens(
            dir.path(),
            &CodexOAuthTokens {
                access_token: expiring_jwt,
                refresh_token: Some(init_rt),
                expires_at: Some(now + 10),
                account_id: Some("acct_owner".into()),
                residency: None,
                owner_unit_id: Some(uuid::Uuid::new_v4().to_string()),
            },
        )
        .unwrap();

        let broker: CodexFlockRefreshHook = Arc::new(|_dir, _force, _failed| {
            Box::pin(async {
                crate::ai_auth_store::FlockRefreshOutcome::OwnerUnavailable(
                    "simulated broker timeout".into(),
                )
            })
        });
        let err = resolve_codex_access_token_with_flock(
            dir.path(),
            Some(&issuer),
            Some(broker),
            None,
        )
        .await
        .expect_err("follower must NOT locally rotate when trusted owner is unavailable");
        assert!(matches!(err, CodexAuthError::OwnerUnavailable(_)), "got {err:?}");
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            0,
            "local OAuth /token must never be called when owner broker fails"
        );
    }

    #[tokio::test]
    async fn forced_unauthorized_refreshes_coalesce_onto_single_rotation() {
        let now = now_epoch_secs();
        let revoked_jwt = fake_jwt(json!({ "exp": now + 7200 }));
        let fresh_jwt = fake_jwt(json!({ "exp": now + 14400 }));
        let fresh_srv = fresh_jwt.clone();
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let issuer = spawn_mock_oauth_server(move |path, _body| {
            if path == "/oauth/token" {
                refresh_c.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                let next_rt = ["rt", "coalesced", "2"].join("-");
                (
                    200,
                    json!({
                        "access_token": fresh_srv,
                        "refresh_token": next_rt,
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        save_codex_tokens(
            dir.path(),
            &CodexOAuthTokens {
                access_token: revoked_jwt.clone(),
                refresh_token: Some(["rt", "coalesced", "1"].join("-")),
                expires_at: Some(now + 7200),
                account_id: Some("acct_coal".into()),
                residency: None,
                owner_unit_id: None,
            },
        )
        .unwrap();

        let (r1, r2) = tokio::join!(
            resolve_codex_access_token_after_unauthorized(
                dir.path(),
                Some(&issuer),
                &revoked_jwt,
                None,
                None,
            ),
            resolve_codex_access_token_after_unauthorized(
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
            "concurrent 401 retries on the same rejected token must coalesce to ONE rotation"
        );
    }

    // Multi-threaded because the mock token server blocks its worker until released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn dropped_caller_never_loses_the_rotated_single_use_token() {
        let now = now_epoch_secs();
        let old_rt = ["codex", "rt", "drop", "1"].join("-");
        let new_rt = ["codex", "rt", "drop", "2"].join("-");
        let fresh_jwt = fake_jwt(json!({ "exp": now + 14400 }));
        let (fresh_srv, new_rt_srv) = (fresh_jwt.clone(), new_rt.clone());
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_count);
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = StdMutex::new(release_rx);
        let issuer = spawn_mock_oauth_server(move |path, _body| {
            if path != "/oauth/token" {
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
                json!({ "access_token": fresh_srv, "refresh_token": new_rt_srv }).to_string(),
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        save_codex_tokens(
            dir.path(),
            &CodexOAuthTokens {
                access_token: fake_jwt(json!({ "exp": now + 5 })),
                refresh_token: Some(old_rt.clone()),
                expires_at: Some(now + 5),
                account_id: None,
                residency: None,
                owner_unit_id: None,
            },
        )
        .unwrap();

        let (caller_dir, caller_issuer) = (dir.path().to_path_buf(), issuer.clone());
        let caller = tokio::spawn(async move {
            resolve_codex_access_token(&caller_dir, Some(&caller_issuer)).await
        });
        tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
            .await
            .expect("the token request must reach the server")
            .expect("mock server alive");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        // Negative control: the server spent the old token, but nothing new is saved yet.
        let stored_rt = || load_codex_tokens_readonly(dir.path()).and_then(|t| t.refresh_token);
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
        let next = resolve_codex_access_token(dir.path(), Some(&issuer))
            .await
            .unwrap();
        assert_eq!(next.access_token, fresh_jwt);
        assert_eq!(refresh_count.load(Ordering::SeqCst), 1);
    }
}
