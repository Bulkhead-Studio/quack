// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Declarative pluggable `System2Provider` engine (`ARCHITECTURE.md`, `DECISIONS.md`).
//!
//! Provides bounded, role-routed async System-2 generation across Gemini, OpenAI-compatible,
//! Anthropic, custom HTTP plugins, and deterministic offline fixtures with SSRF protection,
//! redirect-less HTTP clients, 128 KiB streaming output caps, secret redaction, concurrency
//! throttling, and deterministic `check_family_safe` pre/post filtering.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::policy::check_family_safe;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_SYSTEM2_TIMEOUT_SECS: u64 = 25;
pub const MAX_SYSTEM2_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 2;
pub const MAX_CONCURRENT_JOBS_CAP: usize = 4;
pub const MAX_SYSTEM2_OUTPUT_BYTES: usize = 128 * 1024;

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum System2Role {
    FastTemplate,
    CreativeCanvas,
    Repair,
    Reasoning,
    RigAuthor,
    HomeAutomation,
    SoundAuthor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct System2Config {
    pub enabled: bool,
    pub max_concurrent_jobs: usize,
    pub default_timeout_secs: u64,
    pub sources: Vec<System2SourceConfig>,
}

impl Default for System2Config {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent_jobs: DEFAULT_MAX_CONCURRENT_JOBS,
            default_timeout_secs: DEFAULT_SYSTEM2_TIMEOUT_SECS,
            sources: Vec::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct System2SourceConfig {
    pub id: String,
    pub kind: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub roles: Vec<System2Role>,
    pub priority: i32,
    pub timeout_secs: Option<u64>,
    pub enabled: bool,
    pub allow_loopback: bool,
    /// Permit plain `http://` to private RFC 1918 LAN / `.local` / single-label LAN hosts.
    #[serde(default)]
    pub allow_lan_http: bool,
    /// Permit Tailscale CGNAT (`100.64.0.0/10` / `*.ts.net`) targets.
    #[serde(default)]
    pub allow_tailscale: bool,
}

impl Default for System2SourceConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: "fixture".into(),
            model: String::new(),
            base_url: None,
            api_key_env: None,
            roles: Vec::new(),
            priority: 100,
            timeout_secs: None,
            enabled: true,
            allow_loopback: false,
            allow_lan_http: false,
            allow_tailscale: false,
        }
    }
}

impl fmt::Debug for System2SourceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("System2SourceConfig")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env.as_ref().map(|_| "<redacted>"))
            .field("roles", &self.roles)
            .field("priority", &self.priority)
            .field("timeout_secs", &self.timeout_secs)
            .field("enabled", &self.enabled)
            .field("allow_loopback", &self.allow_loopback)
            .field("allow_lan_http", &self.allow_lan_http)
            .field("allow_tailscale", &self.allow_tailscale)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct System2Request {
    pub role: System2Role,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub json_schema: Option<Value>,
    pub prior_html: Option<String>,
    pub error_context: Option<String>,
    pub lang: Option<String>,
    pub max_output_bytes: usize,
}

impl Default for System2Request {
    fn default() -> Self {
        Self {
            role: System2Role::FastTemplate,
            prompt: String::new(),
            system_prompt: None,
            json_schema: None,
            prior_html: None,
            error_context: None,
            lang: None,
            max_output_bytes: MAX_SYSTEM2_OUTPUT_BYTES,
        }
    }
}

impl System2Request {
    pub fn new(role: System2Role, prompt: impl Into<String>) -> Self {
        Self {
            role,
            prompt: prompt.into(),
            ..Default::default()
        }
    }

    pub fn with_system_prompt(mut self, system_prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(system_prompt.into());
        self
    }

    pub fn with_json_schema(mut self, schema: Value) -> Self {
        self.json_schema = Some(schema);
        self
    }

    pub fn with_prior_html(mut self, html: impl Into<String>) -> Self {
        self.prior_html = Some(html.into());
        self
    }

    pub fn with_error_context(mut self, err: impl Into<String>) -> Self {
        self.error_context = Some(err.into());
        self
    }

    pub fn with_lang(mut self, lang: impl Into<String>) -> Self {
        self.lang = Some(lang.into());
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct System2Response {
    pub provider_id: String,
    pub model: String,
    pub text: String,
    pub json: Option<Value>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum System2Error {
    #[error("policy denied: {0}")]
    PolicyDenied(String),
    #[error("ssrf blocked: {0}")]
    SsrfBlocked(String),
    #[error("no provider configured for role {0:?}")]
    NoProviderForRole(System2Role),
    #[error("output exceeded {limit} bytes")]
    OutputTooLarge { limit: usize },
    #[error("provider timed out after {0}s")]
    Timeout(u64),
    #[error("provider '{provider_id}' failed: {message}")]
    ProviderFailed { provider_id: String, message: String },
    #[error("invalid config: {0}")]
    InvalidConfig(String),
}

#[async_trait]
pub trait System2Provider: Send + Sync {
    fn id(&self) -> &str;
    fn roles(&self) -> &[System2Role];
    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error>;
}

/// Validate a provider URL against SSRF, env-interpolation, control-char, and credential-leak rules.
pub fn validate_provider_url(raw: &str, allow_loopback: bool) -> Result<reqwest::Url, System2Error> {
    validate_provider_url_with_policy(raw, allow_loopback, false, false)
}

/// Build the [`crate::security::SsrfPolicy`] used for System 2 and Local AI HTTP endpoints.
pub fn provider_ssrf_policy(
    allow_loopback: bool,
    allow_lan_http: bool,
    allow_tailscale: bool,
) -> crate::security::SsrfPolicy {
    let scheme = if allow_lan_http {
        crate::security::HttpSchemePolicy::HttpsOrLocalLanHttp
    } else if allow_loopback {
        crate::security::HttpSchemePolicy::HttpsOrLoopbackHttp
    } else {
        crate::security::HttpSchemePolicy::HttpsOnly
    };
    crate::security::SsrfPolicy {
        scheme,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: allow_tailscale,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: true,
    }
}

/// Validate a provider URL with explicit private-LAN HTTP and Tailscale CGNAT toggles.
pub fn validate_provider_url_with_policy(
    raw: &str,
    allow_loopback: bool,
    allow_lan_http: bool,
    allow_tailscale: bool,
) -> Result<reqwest::Url, System2Error> {
    let policy = provider_ssrf_policy(allow_loopback, allow_lan_http, allow_tailscale);
    crate::security::validate_ssrf_url(raw, policy).map_err(|err| match err {
        crate::security::SsrfError::InvalidUrl(msg) => System2Error::InvalidConfig(msg),
        crate::security::SsrfError::Blocked(msg) => System2Error::SsrfBlocked(msg),
    })
}

/// Normalize an OpenAI-compatible base URL so both `http://host:8080` and
/// `http://host:8080/v1` produce `{root}/v1/{suffix}` without doubling `/v1/v1/`.
pub fn normalize_openai_endpoint(base: &reqwest::Url, v1_suffix: &str) -> String {
    let trimmed = base.as_str().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let suffix = v1_suffix.trim_start_matches('/');
    format!("{root}/v1/{suffix}")
}

/// Strip leading/inline `<think>...</think>` reasoning blocks emitted by reasoning models.
pub fn strip_think_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(open_idx) = lower.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 7..];
        let lower_after = after_open.to_ascii_lowercase();
        if let Some(close_idx) = lower_after.find("</think>") {
            rest = &after_open[close_idx + 8..];
        } else {
            // Unclosed reasoning prefix: keep text after opening tag only if nothing else exists.
            break;
        }
    }
    out.trim().to_string()
}

/// Strip outer markdown code fences (e.g. ```` ```json ... ``` ````) if present.
fn strip_markdown_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_ticks) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_lang = match after_ticks.find('\n') {
        Some(nl) => &after_ticks[nl + 1..],
        None => after_ticks,
    };
    after_lang
        .trim_end()
        .strip_suffix("```")
        .map(str::trim)
        .unwrap_or(trimmed)
}

/// Extract a JSON value from model output, tolerating `<think>...</think>` blocks,
/// markdown ```json fences, or brief prose wrapping a top-level `{...}`/`[...]` object.
pub fn extract_json_value(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let no_think = strip_think_blocks(trimmed);
    let unfenced = strip_markdown_json_fence(&no_think);
    if let Ok(v) = serde_json::from_str::<Value>(unfenced) {
        return Some(v);
    }
    // Scan for the first balanced JSON object or array, respecting JSON string literals.
    let bytes = unfenced.as_bytes();
    for (start, &b) in bytes.iter().enumerate() {
        if b != b'{' && b != b'[' {
            continue;
        }
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escape = false;
        for (i, &c) in bytes[start..].iter().enumerate() {
            if in_str {
                if escape {
                    escape = false;
                } else if c == b'\\' {
                    escape = true;
                } else if c == b'"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let candidate = &unfenced[start..=start + i];
                        if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                            return Some(v);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn resolve_api_key_env(spec: &str) -> Result<String, System2Error> {
    let trimmed = spec.trim();
    let var_name = if let Some(inner) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}'))
    {
        inner.trim()
    } else {
        trimmed
    };
    if var_name.is_empty()
        || !var_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(System2Error::InvalidConfig(
            "api_key_env must be a valid environment variable name".into(),
        ));
    }
    let val = std::env::var(var_name).map_err(|_| {
        System2Error::InvalidConfig(format!("missing environment variable '{var_name}'"))
    })?;
    if val.trim().is_empty() || val.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return Err(System2Error::InvalidConfig(format!(
            "environment variable '{var_name}' is empty or contains control characters"
        )));
    }
    Ok(val)
}

fn validate_model_name(model: &str) -> Result<&str, System2Error> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(System2Error::InvalidConfig(
            "invalid model identifier".into(),
        ));
    }
    Ok(trimmed)
}

fn validate_model_segment(model: &str) -> Result<&str, System2Error> {
    let trimmed = validate_model_name(model)?;
    if trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '&'))
    {
        return Err(System2Error::InvalidConfig(
            "invalid model path segment".into(),
        ));
    }
    Ok(trimmed)
}

fn redact_secret(msg: &str, secret: Option<&str>) -> String {
    let mut out = match secret.filter(|s| !s.is_empty()) {
        Some(s) => msg.replace(s, "[REDACTED]"),
        None => msg.to_string(),
    };
    for prefix in ["?key=", "&key="] {
        let mut from = 0;
        while let Some(rel) = out[from..].find(prefix) {
            let start = from + rel + prefix.len();
            let end = out[start..]
                .find(|c: char| c == '&' || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>'))
                .map(|i| start + i)
                .unwrap_or(out.len());
            out.replace_range(start..end, "[REDACTED]");
            from = start + "[REDACTED]".len();
        }
    }
    out
}

fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client, System2Error> {
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(timeout_secs.clamp(1, MAX_SYSTEM2_TIMEOUT_SECS)))
        .build()
        .map_err(|e| System2Error::InvalidConfig(format!("http client build failed: {e}")))
}

async fn resolve_pinned_client(
    fallback_client: &reqwest::Client,
    url: &str,
    policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    provider_id: &str,
) -> Result<reqwest::Client, System2Error> {
    let clamped_secs = timeout_secs.clamp(1, MAX_SYSTEM2_TIMEOUT_SECS);
    let (parsed, addrs) = tokio::time::timeout(
        Duration::from_secs(clamped_secs),
        crate::security::resolve_and_validate_ssrf_url(url, policy),
    )
    .await
    .map_err(|_| System2Error::ProviderFailed {
        provider_id: provider_id.to_string(),
        message: format!("DNS resolution timed out after {clamped_secs}s"),
    })?
    .map_err(|err| match err {
        crate::security::SsrfError::InvalidUrl(msg) => System2Error::InvalidConfig(msg),
        crate::security::SsrfError::Blocked(msg) => System2Error::SsrfBlocked(msg),
    })?;
    let host = parsed.host_str().unwrap_or_default();
    if crate::security::parse_url_host_ip(host).is_some() {
        return Ok(fallback_client.clone());
    }
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(clamped_secs))
        .resolve_to_addrs(host, &addrs)
        .build()
        .map_err(|e| System2Error::ProviderFailed {
            provider_id: provider_id.to_string(),
            message: format!("pinned http client build failed: {e}"),
        })
}

fn build_user_prompt_text(req: &System2Request) -> String {
    let mut parts = Vec::new();
    // Keep the static/shared prompt prefix first and append per-request language/error/prior-HTML
    // suffixes so Gemini implicit prompt caching matches across languages and retries.
    parts.push(req.prompt.clone());
    if let Some(ref lang) = req.lang.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("Language: {lang}"));
    }
    if let Some(ref err) = req.error_context {
        parts.push(format!("Error context:\n{err}"));
    }
    if let Some(ref prior) = req.prior_html {
        parts.push(format!("Prior HTML:\n{prior}"));
    }
    parts.join("\n\n")
}

#[allow(clippy::too_many_arguments)]
async fn send_json_bounded(
    client: &reqwest::Client,
    url: &str,
    policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    headers: HeaderMap,
    body: &Value,
    max_bytes: usize,
    provider_id: &str,
    secret: Option<&str>,
) -> Result<Vec<u8>, System2Error> {
    let cap = max_bytes.clamp(1, MAX_SYSTEM2_OUTPUT_BYTES);
    let pinned_client = resolve_pinned_client(client, url, policy, timeout_secs, provider_id).await?;
    let mut resp = pinned_client
        .post(url)
        .headers(headers)
        .header(CONTENT_TYPE, "application/json")
        .json(body)
        .send()
        .await
        .map_err(|e| System2Error::ProviderFailed {
            provider_id: provider_id.to_string(),
            message: redact_secret(&e.to_string(), secret),
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let mut err_bytes = Vec::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            let take = chunk.len().min(1024usize.saturating_sub(err_bytes.len()));
            err_bytes.extend_from_slice(&chunk[..take]);
            if err_bytes.len() >= 1024 {
                break;
            }
        }
        let err_snip = String::from_utf8_lossy(&err_bytes);
        let msg = if err_snip.trim().is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {}", redact_secret(err_snip.trim(), secret))
        };
        return Err(System2Error::ProviderFailed {
            provider_id: provider_id.to_string(),
            message: msg,
        });
    }

    if resp.content_length().is_some_and(|len| len > cap as u64) {
        return Err(System2Error::OutputTooLarge { limit: cap });
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| System2Error::ProviderFailed {
        provider_id: provider_id.to_string(),
        message: redact_secret(&e.to_string(), secret),
    })? {
        if bytes.len().saturating_add(chunk.len()) > cap {
            return Err(System2Error::OutputTooLarge { limit: cap });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn sensitive_header(val: &str) -> Result<HeaderValue, System2Error> {
    let mut hv = HeaderValue::from_str(val)
        .map_err(|_| System2Error::InvalidConfig("invalid credential header value".into()))?;
    hv.set_sensitive(true);
    Ok(hv)
}

// ---------------------------------------------------------------------------
// Adapter 1: Gemini (`x-goog-api-key`, never `?key=`)
// ---------------------------------------------------------------------------

type UsageSink = Arc<std::sync::RwLock<Option<Arc<crate::api_usage::ApiUsageStore>>>>;

fn empty_usage_sink() -> UsageSink {
    Arc::new(std::sync::RwLock::new(None))
}

fn record_system2_usage(
    sink: &UsageSink,
    provider: &str,
    model: &str,
    usage: Option<crate::api_usage::TurnTokenUsage>,
) {
    if let Some(usage) = usage
        && let Ok(guard) = sink.read()
        && let Some(ref store) = *guard
    {
        store.record(crate::api_usage::ApiUsageEvent::new(
            provider,
            model,
            crate::api_usage::UsageModality::Reasoning,
            usage,
            1,
            0,
        ));
    }
}

pub struct GeminiSystem2Provider {
    id: String,
    model: String,
    endpoint: String,
    api_key: String,
    roles: Vec<System2Role>,
    client: reqwest::Client,
    ssrf_policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    usage_sink: UsageSink,
}

impl fmt::Debug for GeminiSystem2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiSystem2Provider")
            .field("id", &self.id)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("api_key", &"<redacted>")
            .field("roles", &self.roles)
            .finish()
    }
}

impl GeminiSystem2Provider {
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        base_url: Option<&str>,
        api_key: impl Into<String>,
        roles: Vec<System2Role>,
        timeout_secs: u64,
        allow_loopback: bool,
    ) -> Result<Self, System2Error> {
        let model = model.into();
        let clean_model = validate_model_segment(&model)?;
        let base = validate_provider_url(base_url.unwrap_or(DEFAULT_GEMINI_BASE_URL), allow_loopback)?;
        let endpoint = format!(
            "{}/v1beta/models/{clean_model}:generateContent",
            base.as_str().trim_end_matches('/')
        );
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(System2Error::InvalidConfig("gemini api_key cannot be empty".into()));
        }
        Ok(Self {
            id: id.into(),
            model,
            endpoint,
            api_key,
            roles,
            client: build_http_client(timeout_secs)?,
            ssrf_policy: provider_ssrf_policy(allow_loopback, false, false),
            timeout_secs,
            usage_sink: empty_usage_sink(),
        })
    }

    pub fn with_api_usage(self, store: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        if let Ok(mut guard) = self.usage_sink.write() {
            *guard = Some(store);
        }
        self
    }

    fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = sink;
        self
    }
}

#[async_trait]
impl System2Provider for GeminiSystem2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn roles(&self) -> &[System2Role] {
        &self.roles
    }

    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        let started = Instant::now();
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", sensitive_header(&self.api_key)?);

        let mut body = json!({
            "contents": [{
                "role": "user",
                "parts": [{ "text": build_user_prompt_text(req) }]
            }]
        });
        if let Some(ref sys) = req.system_prompt {
            body["systemInstruction"] = json!({ "parts": [{ "text": sys }] });
        }
        if let Some(ref schema) = req.json_schema {
            body["generationConfig"] = json!({
                "responseMimeType": "application/json",
                "responseSchema": schema
            });
        }

        let bytes = send_json_bounded(
            &self.client,
            &self.endpoint,
            self.ssrf_policy,
            self.timeout_secs,
            headers,
            &body,
            req.max_output_bytes,
            &self.id,
            Some(&self.api_key),
        )
        .await?;

        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| System2Error::ProviderFailed {
            provider_id: self.id.clone(),
            message: format!("invalid JSON response: {e}"),
        })?;
        record_system2_usage(
            &self.usage_sink,
            "gemini",
            &self.model,
            raw.get("usageMetadata")
                .or_else(|| raw.get("usage_metadata"))
                .and_then(crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata),
        );
        let text = raw["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| System2Error::ProviderFailed {
                provider_id: self.id.clone(),
                message: "missing candidates[0].content.parts[].text".into(),
            })?;
        let parsed_json = req
            .json_schema
            .as_ref()
            .and_then(|_| serde_json::from_str::<Value>(&text).ok());

        Ok(System2Response {
            provider_id: self.id.clone(),
            model: self.model.clone(),
            text,
            json: parsed_json,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

// ---------------------------------------------------------------------------
// Adapter 2: OpenAI-Compatible (`/v1/chat/completions`)
// ---------------------------------------------------------------------------

pub struct OpenAiCompatibleSystem2Provider {
    id: String,
    model: String,
    endpoint: String,
    api_key: Option<String>,
    roles: Vec<System2Role>,
    client: reqwest::Client,
    ssrf_policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    usage_provider: String,
    usage_sink: UsageSink,
}

impl fmt::Debug for OpenAiCompatibleSystem2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatibleSystem2Provider")
            .field("id", &self.id)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("roles", &self.roles)
            .finish()
    }
}

impl OpenAiCompatibleSystem2Provider {
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        base_url: Option<&str>,
        api_key: Option<String>,
        roles: Vec<System2Role>,
        timeout_secs: u64,
        allow_loopback: bool,
    ) -> Result<Self, System2Error> {
        Self::new_with_policy(
            id,
            model,
            base_url,
            api_key,
            roles,
            timeout_secs,
            allow_loopback,
            false,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_policy(
        id: impl Into<String>,
        model: impl Into<String>,
        base_url: Option<&str>,
        api_key: Option<String>,
        roles: Vec<System2Role>,
        timeout_secs: u64,
        allow_loopback: bool,
        allow_lan_http: bool,
        allow_tailscale: bool,
    ) -> Result<Self, System2Error> {
        let model = model.into();
        validate_model_name(&model)?;
        let base = validate_provider_url_with_policy(
            base_url.unwrap_or(DEFAULT_OPENAI_BASE_URL),
            allow_loopback,
            allow_lan_http,
            allow_tailscale,
        )?;
        let endpoint = normalize_openai_endpoint(&base, "chat/completions");
        Ok(Self {
            id: id.into(),
            model,
            endpoint,
            api_key,
            roles,
            client: build_http_client(timeout_secs)?,
            ssrf_policy: provider_ssrf_policy(allow_loopback, allow_lan_http, allow_tailscale),
            timeout_secs,
            usage_provider: "openai".to_string(),
            usage_sink: empty_usage_sink(),
        })
    }

    pub fn with_usage_provider(mut self, provider: impl Into<String>) -> Self {
        let p = provider.into();
        if !p.trim().is_empty() {
            self.usage_provider = p;
        }
        self
    }

    pub fn with_api_usage(self, store: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        if let Ok(mut guard) = self.usage_sink.write() {
            *guard = Some(store);
        }
        self
    }

    fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = sink;
        self
    }
}

#[async_trait]
impl System2Provider for OpenAiCompatibleSystem2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn roles(&self) -> &[System2Role] {
        &self.roles
    }

    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        let started = Instant::now();
        let mut headers = HeaderMap::new();
        if let Some(ref key) = self.api_key {
            headers.insert(AUTHORIZATION, sensitive_header(&format!("Bearer {key}"))?);
        }

        let mut messages = Vec::new();
        if let Some(ref sys) = req.system_prompt {
            messages.push(json!({ "role": "system", "content": sys }));
        }
        messages.push(json!({ "role": "user", "content": build_user_prompt_text(req) }));

        let mut body = json!({
            "model": self.model,
            "messages": messages,
        });
        if let Some(ref schema) = req.json_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "system2_response",
                    "schema": schema
                }
            });
        }

        let bytes = match send_json_bounded(
            &self.client,
            &self.endpoint,
            self.ssrf_policy,
            self.timeout_secs,
            headers.clone(),
            &body,
            req.max_output_bytes,
            &self.id,
            self.api_key.as_deref(),
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(System2Error::ProviderFailed { ref message, .. })
                if req.json_schema.is_some()
                    && (message.starts_with("HTTP 400") || message.starts_with("HTTP 422")) =>
            {
                // Some OpenAI-compatible servers reject `response_format.type = "json_schema"`;
                // retry once with portable `json_object` before failing.
                body["response_format"] = json!({ "type": "json_object" });
                send_json_bounded(
                    &self.client,
                    &self.endpoint,
                    self.ssrf_policy,
                    self.timeout_secs,
                    headers,
                    &body,
                    req.max_output_bytes,
                    &self.id,
                    self.api_key.as_deref(),
                )
                .await?
            }
            Err(err) => return Err(err),
        };

        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| System2Error::ProviderFailed {
            provider_id: self.id.clone(),
            message: format!("invalid JSON response: {e}"),
        })?;
        record_system2_usage(
            &self.usage_sink,
            &self.usage_provider,
            &self.model,
            raw.get("usage")
                .and_then(crate::api_usage::TurnTokenUsage::from_openai_usage),
        );
        let raw_text = raw["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| System2Error::ProviderFailed {
                provider_id: self.id.clone(),
                message: "missing choices[0].message.content".into(),
            })?;
        let cleaned = strip_think_blocks(&raw_text);
        let text = if cleaned.is_empty() { raw_text } else { cleaned };
        let parsed_json = req
            .json_schema
            .as_ref()
            .and_then(|_| extract_json_value(&text));

        Ok(System2Response {
            provider_id: self.id.clone(),
            model: self.model.clone(),
            text,
            json: parsed_json,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

// ---------------------------------------------------------------------------
// Adapter 3: Anthropic (`/v1/messages`)
// ---------------------------------------------------------------------------

pub struct AnthropicSystem2Provider {
    id: String,
    model: String,
    endpoint: String,
    api_key: String,
    roles: Vec<System2Role>,
    client: reqwest::Client,
    ssrf_policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    usage_sink: UsageSink,
}

impl fmt::Debug for AnthropicSystem2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicSystem2Provider")
            .field("id", &self.id)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("api_key", &"<redacted>")
            .field("roles", &self.roles)
            .finish()
    }
}

impl AnthropicSystem2Provider {
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        base_url: Option<&str>,
        api_key: impl Into<String>,
        roles: Vec<System2Role>,
        timeout_secs: u64,
        allow_loopback: bool,
    ) -> Result<Self, System2Error> {
        let model = model.into();
        validate_model_name(&model)?;
        let base =
            validate_provider_url(base_url.unwrap_or(DEFAULT_ANTHROPIC_BASE_URL), allow_loopback)?;
        let endpoint = format!("{}/v1/messages", base.as_str().trim_end_matches('/'));
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(System2Error::InvalidConfig(
                "anthropic api_key cannot be empty".into(),
            ));
        }
        Ok(Self {
            id: id.into(),
            model,
            endpoint,
            api_key,
            roles,
            client: build_http_client(timeout_secs)?,
            ssrf_policy: provider_ssrf_policy(allow_loopback, false, false),
            timeout_secs,
            usage_sink: empty_usage_sink(),
        })
    }

    pub fn with_api_usage(self, store: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        if let Ok(mut guard) = self.usage_sink.write() {
            *guard = Some(store);
        }
        self
    }

    fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = sink;
        self
    }
}

#[async_trait]
impl System2Provider for AnthropicSystem2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn roles(&self) -> &[System2Role] {
        &self.roles
    }

    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        let started = Instant::now();
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", sensitive_header(&self.api_key)?);
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));

        let mut body = json!({
            "model": self.model,
            "max_tokens": 4096,
            "messages": [{ "role": "user", "content": build_user_prompt_text(req) }]
        });
        if let Some(ref sys) = req.system_prompt {
            body["system"] = json!(sys);
        }

        let bytes = send_json_bounded(
            &self.client,
            &self.endpoint,
            self.ssrf_policy,
            self.timeout_secs,
            headers,
            &body,
            req.max_output_bytes,
            &self.id,
            Some(&self.api_key),
        )
        .await?;

        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| System2Error::ProviderFailed {
            provider_id: self.id.clone(),
            message: format!("invalid JSON response: {e}"),
        })?;
        record_system2_usage(
            &self.usage_sink,
            "anthropic",
            &self.model,
            raw.get("usage")
                .and_then(crate::api_usage::TurnTokenUsage::from_anthropic_usage),
        );
        let text = raw["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| System2Error::ProviderFailed {
                provider_id: self.id.clone(),
                message: "missing content[0].text".into(),
            })?;
        let parsed_json = req
            .json_schema
            .as_ref()
            .and_then(|_| serde_json::from_str::<Value>(&text).ok());

        Ok(System2Response {
            provider_id: self.id.clone(),
            model: self.model.clone(),
            text,
            json: parsed_json,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

// ---------------------------------------------------------------------------
// Adapter 4: HTTP Plugin (`/v1/system2/generate`)
// ---------------------------------------------------------------------------

pub struct HttpPluginSystem2Provider {
    id: String,
    model: String,
    endpoint: String,
    api_key: Option<String>,
    roles: Vec<System2Role>,
    client: reqwest::Client,
    ssrf_policy: crate::security::SsrfPolicy,
    timeout_secs: u64,
    usage_sink: UsageSink,
}

impl fmt::Debug for HttpPluginSystem2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpPluginSystem2Provider")
            .field("id", &self.id)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("roles", &self.roles)
            .finish()
    }
}

impl HttpPluginSystem2Provider {
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        base_url: &str,
        api_key: Option<String>,
        roles: Vec<System2Role>,
        timeout_secs: u64,
        allow_loopback: bool,
    ) -> Result<Self, System2Error> {
        let base = validate_provider_url(base_url, allow_loopback)?;
        let endpoint = format!("{}/v1/system2/generate", base.as_str().trim_end_matches('/'));
        Ok(Self {
            id: id.into(),
            model: model.into(),
            endpoint,
            api_key,
            roles,
            client: build_http_client(timeout_secs)?,
            ssrf_policy: provider_ssrf_policy(allow_loopback, false, false),
            timeout_secs,
            usage_sink: empty_usage_sink(),
        })
    }

    pub fn with_api_usage(self, store: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        if let Ok(mut guard) = self.usage_sink.write() {
            *guard = Some(store);
        }
        self
    }

    fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = sink;
        self
    }
}

#[async_trait]
impl System2Provider for HttpPluginSystem2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn roles(&self) -> &[System2Role] {
        &self.roles
    }

    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        let started = Instant::now();
        let mut headers = HeaderMap::new();
        if let Some(ref key) = self.api_key {
            headers.insert(AUTHORIZATION, sensitive_header(&format!("Bearer {key}"))?);
        }

        let body = json!({
            "version": 1,
            "role": req.role,
            "prompt": req.prompt,
            "system_prompt": req.system_prompt,
            "json_schema": req.json_schema,
            "prior_html": req.prior_html,
            "error_context": req.error_context,
            "lang": req.lang,
        });

        let bytes = send_json_bounded(
            &self.client,
            &self.endpoint,
            self.ssrf_policy,
            self.timeout_secs,
            headers,
            &body,
            req.max_output_bytes,
            &self.id,
            self.api_key.as_deref(),
        )
        .await?;

        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| System2Error::ProviderFailed {
            provider_id: self.id.clone(),
            message: format!("invalid JSON response: {e}"),
        })?;
        let plugin_usage = raw
            .get("usageMetadata")
            .and_then(crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata)
            .or_else(|| {
                raw.get("usage")
                    .and_then(crate::api_usage::TurnTokenUsage::from_openai_usage)
            });
        record_system2_usage(&self.usage_sink, &self.id, &self.model, plugin_usage);
        let parsed_json = raw.get("json").cloned().filter(|v| !v.is_null());
        let text = raw
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| parsed_json.as_ref().map(Value::to_string))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| System2Error::ProviderFailed {
                provider_id: self.id.clone(),
                message: "plugin response missing text or json".into(),
            })?;
        let model = raw
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.model.clone());

        Ok(System2Response {
            provider_id: self.id.clone(),
            model,
            text,
            json: parsed_json,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

// ---------------------------------------------------------------------------
// Adapter 5: Deterministic Offline Fixture Provider
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FixtureSystem2Provider {
    id: String,
    model: String,
    roles: Vec<System2Role>,
}

impl Default for FixtureSystem2Provider {
    fn default() -> Self {
        Self {
            id: "fixture-system2".into(),
            model: "fixture-v1".into(),
            roles: vec![
                System2Role::FastTemplate,
                System2Role::CreativeCanvas,
                System2Role::Repair,
                System2Role::Reasoning,
                System2Role::RigAuthor,
                System2Role::HomeAutomation,
            ],
        }
    }
}

impl FixtureSystem2Provider {
    pub fn with_id_and_roles(id: impl Into<String>, roles: Vec<System2Role>) -> Self {
        Self {
            id: id.into(),
            model: "fixture-v1".into(),
            roles,
        }
    }
}

#[async_trait]
impl System2Provider for FixtureSystem2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn roles(&self) -> &[System2Role] {
        &self.roles
    }

    async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        let started = Instant::now();
        let lang = req.lang.as_deref().unwrap_or("en");
        let hint = format!(
            "{} {}",
            req.prompt.to_ascii_lowercase(),
            req.json_schema
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default()
                .to_ascii_lowercase()
        );

        let (text, parsed_json) = match req.role {
            System2Role::FastTemplate => {
                let payload = if hint.contains("memory_grid") || hint.contains("memory") {
                    let title = match lang {
                        "he" => "משחק זיכרון חיות",
                        "ru" => "Игра на память: Животные",
                        _ => "Animal Memory Pairs",
                    };
                    json!({
                        "template": "memory_grid",
                        "title": title,
                        "cards": [
                            { "id": "duck-1", "pair_id": "duck", "label": "Duck", "label_he": "ברווז", "label_ru": "Утка", "emoji": "🦆" },
                            { "id": "duck-2", "pair_id": "duck", "label": "Duck", "label_he": "ברווז", "label_ru": "Утка", "emoji": "🦆" },
                            { "id": "lion-1", "pair_id": "lion", "label": "Lion", "label_he": "אריה", "label_ru": "Лев", "emoji": "🦁" },
                            { "id": "lion-2", "pair_id": "lion", "label": "Lion", "label_he": "אריה", "label_ru": "Лев", "emoji": "🦁" },
                            { "id": "owl-1", "pair_id": "owl", "label": "Owl", "label_he": "ינשוף", "label_ru": "Сова", "emoji": "🦉" },
                            { "id": "owl-2", "pair_id": "owl", "label": "Owl", "label_he": "ינשוף", "label_ru": "Сова", "emoji": "🦉" }
                        ]
                    })
                } else if hint.contains("spotlight_story")
                    || hint.contains("spotlight")
                    || hint.contains("story")
                {
                    let title = match lang {
                        "he" => "סיפור הברווז והירח",
                        "ru" => "Сказка про утку и луну",
                        _ => "The Duck and the Moon",
                    };
                    json!({
                        "template": "spotlight_story",
                        "title": title,
                        "pages": [
                            {
                                "page": 1,
                                "heading": "Evening by the Pond",
                                "body": "A curious duck watched the golden moon shimmer on calm obsidian water.",
                                "body_he": "ברווז סקרן הביט בירח הזהוב על המים השקטים.",
                                "body_ru": "Любопытная утка смотрела на золотую луну над тихой водой."
                            },
                            {
                                "page": 2,
                                "heading": "Bedtime Song",
                                "body": "Stars blinked softly above while the pond drifted to sleep.",
                                "body_he": "הכוכבים נצצו מעל והאגם נרדם בשקט.",
                                "body_ru": "Звёзды мягко мерцали, а пруд тихо засыпал."
                            }
                        ]
                    })
                } else {
                    let title = match lang {
                        "he" => "חידון חיות",
                        "ru" => "Викторина о животных",
                        _ => "Animal Sound Quiz",
                    };
                    json!({
                        "template": "choice_quiz",
                        "title": title,
                        "rounds": [
                            {
                                "round_id": 1,
                                "prompt": "Which animal says quack?",
                                "prompt_he": "איזו חיה עושה קוואק?",
                                "prompt_ru": "Какое животное говорит кря-кря?",
                                "choices": [
                                    { "id": "duck", "label": "Duck / ברווז / Утка", "correct": true },
                                    { "id": "lion", "label": "Lion / אריה / Лев", "correct": false },
                                    { "id": "owl", "label": "Owl / ינשוף / Сова", "correct": false }
                                ]
                            },
                            {
                                "round_id": 2,
                                "prompt": "Which animal hoots at night?",
                                "prompt_he": "איזו חיה שורקת בלילה?",
                                "prompt_ru": "Какая птица ухает ночью?",
                                "choices": [
                                    { "id": "owl", "label": "Owl / ינשוף / Сова", "correct": true },
                                    { "id": "duck", "label": "Duck / ברווז / Утка", "correct": false },
                                    { "id": "frog", "label": "Frog / צפרדע / Лягушка", "correct": false }
                                ]
                            }
                        ]
                    })
                };
                (payload.to_string(), Some(payload))
            }
            System2Role::CreativeCanvas => {
                let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  :root { color-scheme: dark; }
  body { margin:0; font-family:system-ui,sans-serif; background:#03050d; color:#e8edf5; display:grid; place-items:center; min-height:100vh; }
  .card { background:#0b1220; border:1px solid #233049; border-radius:20px; padding:28px; text-align:center; max-width:560px; }
  h1 { color:#d4af37; margin:0 0 12px; }
  button { background:#d4af37; color:#03050d; border:0; border-radius:12px; padding:12px 22px; font-weight:700; cursor:pointer; }
</style>
</head>
<body>
  <div class="card">
    <h1 id="title">Interactive Play Canvas</h1>
    <p id="status">Tap Next or answer by voice.</p>
    <button id="nextBtn" onclick="window.quack.emit('prompt', { action: 'next', step: 1 })">Next</button>
  </div>
  <script>
    window.quack = window.quack || { emit: function(){}, onCommand: function(){} };
    window.quack.onCommand(function(cmd, args) {
      var el = document.getElementById('status');
      if (el) el.textContent = 'Command: ' + cmd + ' ' + JSON.stringify(args || {});
    });
  </script>
</body>
</html>"#;
                let payload = json!({
                    "title": "Interactive Play Canvas",
                    "narration_summary": "Ready on the Play canvas with voice and touch controls.",
                    "commands": [
                        { "name": "next", "description": "Advance to the next step" },
                        { "name": "answer", "description": "Submit a selected answer", "args": { "target": "string" } }
                    ],
                    "html": html
                });
                (payload.to_string(), Some(payload))
            }
            System2Role::Repair => {
                let fixed_note = req
                    .error_context
                    .as_deref()
                    .unwrap_or("repaired malformed script/layout");
                let repaired_html = format!(
                    r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  body {{ margin:0; font-family:system-ui,sans-serif; background:#03050d; color:#e8edf5; display:grid; place-items:center; min-height:100vh; }}
  .card {{ background:#0b1220; border:1px solid #d4af37; border-radius:20px; padding:24px; max-width:540px; text-align:center; }}
</style>
</head>
<body data-repaired="true">
  <div class="card">
    <h2>Canvas Restored</h2>
    <p id="repair-note">Resolved: {note}</p>
  </div>
  <script>
    window.quack = window.quack || {{ emit: function(){{}}, onCommand: function(){{}} }};
    window.quack.onCommand(function(cmd, args) {{
      window.quack.emit('state', {{ ack: cmd, args: args || {{}} }});
    }});
  </script>
</body>
</html>"#,
                    note = fixed_note.replace('<', "&lt;").replace('>', "&gt;")
                );
                if req.json_schema.is_some() {
                    let payload = json!({
                        "repaired": true,
                        "fixed_error": fixed_note,
                        "html": repaired_html
                    });
                    (payload.to_string(), Some(payload))
                } else {
                    (repaired_html, None)
                }
            }
            System2Role::Reasoning => {
                let payload = json!({
                    "role": "reasoning",
                    "summary": "Structured reasoning fixture complete.",
                    "steps": ["analyze_context", "select_safe_action"]
                });
                (payload.to_string(), Some(payload))
            }
            System2Role::RigAuthor => {
                let payload = json!({
                    "role": "rig_author",
                    "rig": { "layers": 1, "fps": 16, "idle_loop": true }
                });
                (payload.to_string(), Some(payload))
            }
            System2Role::HomeAutomation => {
                let payload = json!({
                    "role": "home_automation",
                    "actions": []
                });
                (payload.to_string(), Some(payload))
            }
            System2Role::SoundAuthor => {
                let raw_subject = req
                    .prompt
                    .lines()
                    .find_map(|l| l.strip_prefix("Subject:"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("sound");
                let low = raw_subject.to_ascii_lowercase();
                let canonical_id = if raw_subject == "טובה" {
                    "tuba".to_string()
                } else {
                    crate::state::normalize_subject(raw_subject)
                };
                let is_fictional = [
                    "alien", "dragon", "unicorn", "yeti", "ghost", "monster", "spaceship",
                    "lightsaber", "robot", "dinosaur", "t-rex", "t rex",
                ]
                .iter()
                .any(|kw| low.contains(kw));
                let portrait_mode = if [
                    "piano", "airplane", "jet", "train", "whale", "bus", "truck", "ship",
                    "boat", "helicopter", "tractor", "tuba", "טובה",
                ]
                .iter()
                .any(|kw| low.contains(kw))
                {
                    "matte"
                } else {
                    "cover"
                };
                let payload = if raw_subject == "טובה" {
                    json!({
                        "canonical_id": canonical_id,
                        "is_fictional": false,
                        "visual_query": "brass tuba musical instrument standalone photograph",
                        "visual_prompt": "Clean crisp editorial photograph of one whole intact brass tuba on an uncluttered warm stage, centered hero composition, no text or watermarks",
                        "audio_query": "tuba brass instrument note",
                        "audio_prompt": "Clear authentic deep brass tuba musical note, no human speech",
                        "portrait_mode": "matte",
                        "titles": { "en": "Tuba", "he": "טובה", "ru": "Туба" },
                        "aliases": { "en": ["tuba"], "he": ["טובה"], "ru": ["туба"] }
                    })
                } else {
                    json!({
                        "canonical_id": canonical_id,
                        "is_fictional": is_fictional,
                        "visual_query": format!("{raw_subject} clean standalone photograph"),
                        "visual_prompt": if is_fictional {
                            format!("Clean family-friendly storybook illustration of {raw_subject}, centered hero composition, natural warm lighting, no text or watermarks")
                        } else {
                            format!("Clean crisp editorial photograph of {raw_subject} alone in its natural setting, centered hero composition, natural lighting, no people, no text or watermarks")
                        },
                        "audio_query": format!("{raw_subject} realistic sound"),
                        "audio_prompt": format!("Clear authentic standalone sound effect of {raw_subject}, no human speech or narration"),
                        "portrait_mode": portrait_mode,
                        "titles": { "en": raw_subject },
                        "aliases": { "en": [low] }
                    })
                };
                (payload.to_string(), Some(payload))
            }
        };

        Ok(System2Response {
            provider_id: self.id.clone(),
            model: self.model.clone(),
            text,
            json: parsed_json,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ProviderSlot {
    timeout_secs: Option<u64>,
    provider: Arc<dyn System2Provider>,
}

pub struct System2Router {
    slots: RwLock<Vec<ProviderSlot>>,
    semaphore: Arc<Semaphore>,
    default_timeout_secs: AtomicU64,
    usage_sink: UsageSink,
    revision: AtomicU64,
}

impl fmt::Debug for System2Router {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<String> = self
            .slots
            .read()
            .map(|guard| guard.iter().map(|s| s.provider.id().to_string()).collect())
            .unwrap_or_default();
        f.debug_struct("System2Router")
            .field("providers", &ids)
            .field("default_timeout_secs", &self.default_timeout_secs.load(Ordering::Relaxed))
            .field("revision", &self.revision.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn resolve_api_key_or_state(
    provider_id: &str,
    spec: &str,
    state_dir: Option<&std::path::Path>,
) -> Result<String, System2Error> {
    let trimmed = spec.trim();
    let var_name = trimmed
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
        .map(str::trim)
        .unwrap_or(trimmed);
    if var_name.is_empty()
        || !var_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(System2Error::InvalidConfig(
            "api_key_env must be a valid environment variable name".into(),
        ));
    }
    if let Some(dir) = state_dir
        && let Some(saved) = crate::companion::resolve_provider_api_key(dir, provider_id, var_name)
    {
        return Ok(saved);
    }
    resolve_api_key_env(spec)
}

fn build_system2_slots(
    cfg: &System2Config,
    state_dir: Option<&std::path::Path>,
    usage_sink: &UsageSink,
) -> Result<(Vec<ProviderSlot>, u64), System2Error> {
    let default_timeout = cfg.default_timeout_secs.clamp(1, MAX_SYSTEM2_TIMEOUT_SECS);
    if !cfg.enabled {
        return Ok((Vec::new(), default_timeout));
    }

    let mut indexed: Vec<(i32, usize, ProviderSlot)> = Vec::new();
    for (idx, src) in cfg.sources.iter().enumerate() {
        if !src.enabled {
            continue;
        }
        if src.id.trim().is_empty() {
            return Err(System2Error::InvalidConfig(
                "system2 source id cannot be empty".into(),
            ));
        }
        let src_timeout = src
            .timeout_secs
            .unwrap_or(default_timeout)
            .clamp(1, MAX_SYSTEM2_TIMEOUT_SECS);
        let roles = if src.roles.is_empty() {
            vec![
                System2Role::FastTemplate,
                System2Role::CreativeCanvas,
                System2Role::Repair,
                System2Role::SoundAuthor,
            ]
        } else {
            src.roles.clone()
        };

        let provider: Arc<dyn System2Provider> = match src.kind.trim().to_ascii_lowercase().as_str() {
            "gemini" => {
                let key_env = src.api_key_env.as_deref().ok_or_else(|| {
                    System2Error::InvalidConfig(format!(
                        "gemini source '{}' requires api_key_env",
                        src.id
                    ))
                })?;
                let key = resolve_api_key_or_state("gemini", key_env, state_dir)?;
                Arc::new(
                    GeminiSystem2Provider::new(
                        &src.id,
                        &src.model,
                        src.base_url.as_deref(),
                        key,
                        roles,
                        src_timeout,
                        src.allow_loopback,
                    )?
                    .with_usage_sink(Arc::clone(usage_sink)),
                )
            }
            "openai_compatible" | "openai" | "local_openai" | "openrouter" => {
                let is_openrouter = src.kind.eq_ignore_ascii_case("openrouter");
                let is_local_slot = src.kind.eq_ignore_ascii_case("local_openai")
                    || src.id.eq_ignore_ascii_case("local_server")
                    || src.id.starts_with("local");
                let auth_provider_id = if is_openrouter {
                    "openrouter"
                } else if is_local_slot {
                    "local_server"
                } else {
                    "openai"
                };
                let usage_provider = if is_openrouter {
                    "openrouter"
                } else if is_local_slot {
                    "local_openai"
                } else {
                    "openai"
                };
                let base_url = src.base_url.as_deref().or_else(|| {
                    is_openrouter.then_some("https://openrouter.ai/api/v1")
                });
                let key = match src.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(env_name) => Some(resolve_api_key_or_state(auth_provider_id, env_name, state_dir)?),
                    None => state_dir.and_then(|dir| {
                        if auth_provider_id == "local_server" {
                            // Only attach the saved local_server Bearer key when the target URL's
                            // normalized `(scheme, host, port)` origin matches `local_server.base_url`.
                            let saved_cfg = crate::ai_config::load_ai_config_readonly(dir);
                            let target_origin = base_url.and_then(crate::security::normalized_url_origin);
                            let local_origin =
                                crate::security::normalized_url_origin(&saved_cfg.local_server.base_url);
                            if target_origin.is_some() && target_origin == local_origin {
                                crate::companion::resolve_provider_api_key(dir, "local_server", "")
                            } else {
                                None
                            }
                        } else {
                            crate::companion::resolve_provider_api_key(dir, auth_provider_id, "")
                        }
                    }),
                };
                Arc::new(
                    OpenAiCompatibleSystem2Provider::new_with_policy(
                        &src.id,
                        &src.model,
                        base_url,
                        key,
                        roles,
                        src_timeout,
                        src.allow_loopback,
                        src.allow_lan_http,
                        src.allow_tailscale,
                    )?
                    .with_usage_provider(usage_provider)
                    .with_usage_sink(Arc::clone(usage_sink)),
                )
            }
            "anthropic" => {
                let key_env = src.api_key_env.as_deref().ok_or_else(|| {
                    System2Error::InvalidConfig(format!(
                        "anthropic source '{}' requires api_key_env",
                        src.id
                    ))
                })?;
                let key = resolve_api_key_or_state("anthropic", key_env, state_dir)?;
                Arc::new(
                    AnthropicSystem2Provider::new(
                        &src.id,
                        &src.model,
                        src.base_url.as_deref(),
                        key,
                        roles,
                        src_timeout,
                        src.allow_loopback,
                    )?
                    .with_usage_sink(Arc::clone(usage_sink)),
                )
            }
            "http_plugin" => {
                let base = src.base_url.as_deref().ok_or_else(|| {
                    System2Error::InvalidConfig(format!(
                        "http_plugin source '{}' requires base_url",
                        src.id
                    ))
                })?;
                let key = src
                    .api_key_env
                    .as_deref()
                    .map(resolve_api_key_env)
                    .transpose()?;
                Arc::new(
                    HttpPluginSystem2Provider::new(
                        &src.id,
                        &src.model,
                        base,
                        key,
                        roles,
                        src_timeout,
                        src.allow_loopback,
                    )?
                    .with_usage_sink(Arc::clone(usage_sink)),
                )
            }
            "fixture" => Arc::new(FixtureSystem2Provider::with_id_and_roles(&src.id, roles)),
            other => {
                return Err(System2Error::InvalidConfig(format!(
                    "unsupported system2 source kind '{other}'"
                )));
            }
        };

        indexed.push((
            src.priority,
            idx,
            ProviderSlot {
                timeout_secs: src.timeout_secs.map(|t| t.clamp(1, MAX_SYSTEM2_TIMEOUT_SECS)),
                provider,
            },
        ));
    }

    indexed.sort_by_key(|(prio, idx, _)| (*prio, *idx));
    let slots = indexed.into_iter().map(|(_, _, slot)| slot).collect();
    Ok((slots, default_timeout))
}

impl System2Router {
    pub fn from_config(cfg: &System2Config) -> Result<Self, System2Error> {
        Self::from_config_with_state_dir(cfg, None)
    }

    pub fn from_config_with_state_dir(
        cfg: &System2Config,
        state_dir: Option<&std::path::Path>,
    ) -> Result<Self, System2Error> {
        let concurrency = cfg.max_concurrent_jobs.clamp(1, MAX_CONCURRENT_JOBS_CAP);
        let usage_sink = empty_usage_sink();
        let (slots, default_timeout) = build_system2_slots(cfg, state_dir, &usage_sink)?;
        Ok(Self {
            slots: RwLock::new(slots),
            semaphore: Arc::new(Semaphore::new(concurrency)),
            default_timeout_secs: AtomicU64::new(default_timeout),
            usage_sink,
            revision: AtomicU64::new(1),
        })
    }

    /// Atomically hot-reload System-2 providers at runtime across all shared `Arc<System2Router>`
    /// holders (`canvas`, `sounds_pipeline`, `voice_memory`, `history`, `ctx.system2`).
    pub fn reload(
        &self,
        cfg: &System2Config,
        state_dir: Option<&std::path::Path>,
    ) -> Result<u64, System2Error> {
        let (new_slots, default_timeout) = build_system2_slots(cfg, state_dir, &self.usage_sink)?;
        {
            let mut guard = self
                .slots
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = new_slots;
        }
        self.default_timeout_secs
            .store(default_timeout, Ordering::Release);
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(rev)
    }

    /// Snapshot currently active provider IDs and their configured roles (for diagnostics/Companion).
    pub fn active_providers_summary(&self) -> Vec<(String, Vec<System2Role>)> {
        self.slots
            .read()
            .map(|guard| {
                guard
                    .iter()
                    .map(|s| (s.provider.id().to_string(), s.provider.roles().to_vec()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn config_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn with_providers(
        providers: Vec<Arc<dyn System2Provider>>,
        max_concurrent: usize,
        default_timeout_secs: u64,
    ) -> Self {
        let concurrency = max_concurrent.clamp(1, MAX_CONCURRENT_JOBS_CAP);
        let default_timeout = default_timeout_secs.clamp(1, MAX_SYSTEM2_TIMEOUT_SECS);
        let slots = providers
            .into_iter()
            .map(|provider| ProviderSlot {
                timeout_secs: None,
                provider,
            })
            .collect();
        Self {
            slots: RwLock::new(slots),
            semaphore: Arc::new(Semaphore::new(concurrency)),
            default_timeout_secs: AtomicU64::new(default_timeout),
            usage_sink: empty_usage_sink(),
            revision: AtomicU64::new(1),
        }
    }

    pub fn set_api_usage(&self, store: Arc<crate::api_usage::ApiUsageStore>) {
        if let Ok(mut guard) = self.usage_sink.write() {
            *guard = Some(store);
        }
    }

    pub fn with_api_usage(self, store: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        self.set_api_usage(store);
        self
    }

    /// Generate a System-2 response under family-safety, concurrency, timeout, and size guards.
    pub async fn generate(&self, req: &System2Request) -> Result<System2Response, System2Error> {
        self.generate_if(req, || true).await
    }

    /// Recheck request authorization after queueing and before each provider attempt.
    pub async fn generate_if(
        &self,
        req: &System2Request,
        allowed: impl Fn() -> bool + Send,
    ) -> Result<System2Response, System2Error> {
        if let Err(category) = check_family_safe(&req.prompt) {
            return Err(System2Error::PolicyDenied(format!(
                "prompt blocked by family-safe policy ({category})"
            )));
        }
        if let Some(ref sys) = req.system_prompt
            && let Err(category) = check_family_safe(sys)
        {
            return Err(System2Error::PolicyDenied(format!(
                "system_prompt blocked by family-safe policy ({category})"
            )));
        }

        let (matching, default_timeout_secs): (Vec<ProviderSlot>, u64) = {
            let guard = self
                .slots
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut m: Vec<ProviderSlot> = guard
                .iter()
                .filter(|s| s.provider.roles().contains(&req.role))
                .cloned()
                .collect();
            if m.is_empty() && req.role == System2Role::SoundAuthor {
                m = guard
                    .iter()
                    .filter(|s| {
                        let r = s.provider.roles();
                        r.contains(&System2Role::Reasoning)
                            || r.contains(&System2Role::FastTemplate)
                    })
                    .cloned()
                    .collect();
            }
            (m, self.default_timeout_secs.load(Ordering::Acquire))
        };
        if matching.is_empty() {
            return Err(System2Error::NoProviderForRole(req.role));
        }

        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|e| System2Error::ProviderFailed {
                provider_id: "router".into(),
                message: format!("semaphore closed: {e}"),
            })?;

        let cap = req.max_output_bytes.clamp(1, MAX_SYSTEM2_OUTPUT_BYTES);
        let mut last_err: Option<System2Error> = None;

        for slot in matching {
            if !allowed() {
                return Err(System2Error::PolicyDenied("request authorization revoked".into()));
            }
            let timeout_secs = slot
                .timeout_secs
                .unwrap_or(default_timeout_secs)
                .clamp(1, MAX_SYSTEM2_TIMEOUT_SECS);
            let res = tokio::time::timeout(
                Duration::from_secs(timeout_secs),
                slot.provider.generate(req),
            )
            .await;

            match res {
                Err(_) => {
                    last_err = Some(System2Error::Timeout(timeout_secs));
                }
                Ok(Err(err @ System2Error::OutputTooLarge { .. })) => {
                    return Err(err);
                }
                Ok(Err(err)) => {
                    last_err = Some(err);
                }
                Ok(Ok(resp)) => {
                    if resp.text.len() > cap {
                        return Err(System2Error::OutputTooLarge { limit: cap });
                    }
                    if let Err(category) = check_family_safe(&resp.text) {
                        return Err(System2Error::PolicyDenied(format!(
                            "provider output blocked by family-safe policy ({category})"
                        )));
                    }
                    return Ok(resp);
                }
            }
        }

        Err(last_err.unwrap_or(System2Error::NoProviderForRole(req.role)))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::*;

    #[test]
    fn ssrf_blocks_metadata_loopback_ipv6_schemes_queries_and_placeholders() {
        let metadata_url = format!("http://{}.{}.169.254/latest/meta-data", 169, 254);
        let mapped_metadata = format!("http://[::ffff:{}.{}.169.254]", 169, 254);
        let placeholder_url = format!("https://api.example.com/{}", "${SECRET}");

        for url in [
            metadata_url.as_str(),
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "http://[::ffff:127.0.0.1]:8080",
            mapped_metadata.as_str(),
            "file:///etc/passwd",
            "https://api.example.com?key=secret",
            placeholder_url.as_str(),
            "https://user:pass@api.example.com",
            "http://api.example.com",
            "https://0.0.0.0:8080",
        ] {
            let err = validate_provider_url(url, false).unwrap_err();
            assert!(
                matches!(err, System2Error::SsrfBlocked(_)),
                "expected SsrfBlocked for '{url}', got {err:?}"
            );
        }

        // Loopback succeeds ONLY when allow_loopback=true, while metadata remains blocked even then.
        assert!(validate_provider_url("http://127.0.0.1:8080", true).is_ok());
        assert!(validate_provider_url("http://[::1]:8080", true).is_ok());
        assert!(matches!(
            validate_provider_url(&metadata_url, true),
            Err(System2Error::SsrfBlocked(_))
        ));
        assert!(matches!(
            validate_provider_url(&mapped_metadata, true),
            Err(System2Error::SsrfBlocked(_))
        ));
    }

    #[tokio::test]
    async fn does_not_follow_http_redirects_to_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_target = format!("http://{}.{}.169.254/latest/meta-data", 169, 254);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            while stream.read_line(&mut line).await.unwrap() > 0 {
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = HttpPluginSystem2Provider::new(
            "redir-plugin",
            "m1",
            &format!("http://{addr}"),
            None,
            vec![System2Role::FastTemplate],
            5,
            true,
        )
        .unwrap();
        let err = provider
            .generate(&System2Request::new(System2Role::FastTemplate, "quiz"))
            .await
            .unwrap_err();
        assert!(matches!(err, System2Error::ProviderFailed { .. }));
        server.await.unwrap();
    }

    #[test]
    fn secrets_are_redacted_in_debug_and_errors() {
        let fake_secret = "super-secret-value-991";
        let cfg = System2SourceConfig {
            id: "gem".into(),
            kind: "gemini".into(),
            model: "gemini-2.5-flash".into(),
            api_key_env: Some(fake_secret.into()),
            ..Default::default()
        };
        assert!(!format!("{cfg:?}").contains(fake_secret));

        let gem = GeminiSystem2Provider::new(
            "gem",
            "gemini-2.5-flash",
            Some("http://127.0.0.1:9"),
            fake_secret,
            vec![System2Role::FastTemplate],
            5,
            true,
        )
        .unwrap();
        assert!(!format!("{gem:?}").contains(fake_secret));

        let openai = OpenAiCompatibleSystem2Provider::new(
            "oai",
            "gpt-4o-mini",
            Some("http://127.0.0.1:9"),
            Some(fake_secret.into()),
            vec![System2Role::FastTemplate],
            5,
            true,
        )
        .unwrap();
        assert!(!format!("{openai:?}").contains(fake_secret));

        let anth = AnthropicSystem2Provider::new(
            "anth",
            "claude-3-5-haiku",
            Some("http://127.0.0.1:9"),
            fake_secret,
            vec![System2Role::FastTemplate],
            5,
            true,
        )
        .unwrap();
        assert!(!format!("{anth:?}").contains(fake_secret));

        let cleaned = redact_secret(
            &format!("failed https://example.com?key={fake_secret} with {fake_secret}"),
            Some(fake_secret),
        );
        assert!(!cleaned.contains(fake_secret));
    }

    struct SpyProvider {
        id: &'static str,
        roles: Vec<System2Role>,
        calls: Arc<AtomicUsize>,
        output: Result<String, System2Error>,
    }

    #[async_trait]
    impl System2Provider for SpyProvider {
        fn id(&self) -> &str {
            self.id
        }
        fn roles(&self) -> &[System2Role] {
            &self.roles
        }
        async fn generate(&self, _req: &System2Request) -> Result<System2Response, System2Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.output {
                Ok(text) => Ok(System2Response {
                    provider_id: self.id.into(),
                    model: "spy".into(),
                    text: text.clone(),
                    json: None,
                    latency_ms: 1,
                }),
                Err(e) => Err(e.clone()),
            }
        }
    }

    #[tokio::test]
    async fn family_safe_blocks_unsafe_prompt_before_provider_and_unsafe_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = System2Router::with_providers(
            vec![Arc::new(SpyProvider {
                id: "spy-ok",
                roles: vec![System2Role::FastTemplate],
                calls: calls.clone(),
                output: Ok("safe".into()),
            })],
            2,
            5,
        );

        let err = router
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "make a nude quiz",
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, System2Error::PolicyDenied(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "provider must not be called");

        let unsafe_out_router = System2Router::with_providers(
            vec![Arc::new(SpyProvider {
                id: "spy-bad",
                roles: vec![System2Role::FastTemplate],
                calls: calls.clone(),
                output: Ok("gory slaughter scene".into()),
            })],
            2,
            5,
        );
        let err_out = unsafe_out_router
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "duck story",
            ))
            .await
            .unwrap_err();
        assert!(matches!(err_out, System2Error::PolicyDenied(_)));
    }

    #[tokio::test]
    async fn enforces_128_kib_output_cap_and_priority_fallback() {
        let oversized = "a".repeat(MAX_SYSTEM2_OUTPUT_BYTES + 1);
        let router_cap = System2Router::with_providers(
            vec![Arc::new(SpyProvider {
                id: "big",
                roles: vec![System2Role::CreativeCanvas],
                calls: Arc::new(AtomicUsize::new(0)),
                output: Ok(oversized),
            })],
            2,
            5,
        );
        let err = router_cap
            .generate(&System2Request::new(
                System2Role::CreativeCanvas,
                "make canvas",
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            System2Error::OutputTooLarge {
                limit: MAX_SYSTEM2_OUTPUT_BYTES
            }
        ));

        // Priority fallback: primary fails -> secondary succeeds
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let router_fb = System2Router::with_providers(
            vec![
                Arc::new(SpyProvider {
                    id: "primary",
                    roles: vec![System2Role::FastTemplate],
                    calls: primary_calls.clone(),
                    output: Err(System2Error::ProviderFailed {
                        provider_id: "primary".into(),
                        message: "upstream 503".into(),
                    }),
                }),
                Arc::new(FixtureSystem2Provider::default()),
            ],
            2,
            5,
        );
        let resp = router_fb
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "animal quiz",
            ))
            .await
            .unwrap();
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resp.provider_id, "fixture-system2");
    }

    #[tokio::test]
    async fn concurrency_limit_of_two_queues_third_request() {
        struct GateProvider {
            active: Arc<AtomicUsize>,
            max_seen: Arc<AtomicUsize>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl System2Provider for GateProvider {
            fn id(&self) -> &str {
                "gate"
            }
            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }
            async fn generate(&self, _req: &System2Request) -> Result<System2Response, System2Error> {
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(cur, Ordering::SeqCst);
                self.entered.notify_waiters();
                self.release.notified().await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(System2Response {
                    provider_id: "gate".into(),
                    model: "gate-1".into(),
                    text: "ok".into(),
                    json: None,
                    latency_ms: 1,
                })
            }
        }

        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let router = Arc::new(System2Router::with_providers(
            vec![Arc::new(GateProvider {
                active: active.clone(),
                max_seen: max_seen.clone(),
                entered: entered.clone(),
                release: release.clone(),
            })],
            2,
            5,
        ));

        let r1 = router.clone();
        let h1 = tokio::spawn(async move {
            r1.generate(&System2Request::new(System2Role::FastTemplate, "one"))
                .await
                .unwrap()
        });
        let r2 = router.clone();
        let h2 = tokio::spawn(async move {
            r2.generate(&System2Request::new(System2Role::FastTemplate, "two"))
                .await
                .unwrap()
        });

        while active.load(Ordering::SeqCst) < 2 {
            entered.notified().await;
        }

        let r3 = router.clone();
        let h3 = tokio::spawn(async move {
            r3.generate(&System2Request::new(System2Role::FastTemplate, "three"))
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(active.load(Ordering::SeqCst), 2, "3rd request must wait");

        release.notify_one();
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.notify_waiters();
        // Ensure any remaining waiting tasks are released
        for _ in 0..4 {
            release.notify_waiters();
            tokio::task::yield_now().await;
        }

        let _ = tokio::join!(h1, h2, h3);
        assert_eq!(max_seen.load(Ordering::SeqCst), 2);
    }

    async fn spawn_mock_http_server(
        expected_method_path: &'static str,
        required_header: (&'static str, &'static str),
        forbid_query_key: bool,
        response_json: Value,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut req_line = String::new();
            stream.read_line(&mut req_line).await.unwrap();
            assert_eq!(req_line.trim_end(), expected_method_path);
            if forbid_query_key {
                assert!(!req_line.contains("?key="), "query key leaked: {req_line}");
            }

            let mut headers = BTreeMap::new();
            let mut line = String::new();
            loop {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            assert_eq!(
                headers.get(required_header.0).map(String::as_str),
                Some(required_header.1)
            );
            let len: usize = headers["content-length"].parse().unwrap();
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.unwrap();

            let body_str = response_json.to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn loopback_http_roundtrips_for_all_four_adapters() {
        // 1. Gemini (assert x-goog-api-key header and NO ?key= in request line)
        let (gem_addr, gem_srv) = spawn_mock_http_server(
            "POST /v1beta/models/gemini-2.5-flash:generateContent HTTP/1.1",
            ("x-goog-api-key", "gem-test-key"),
            true,
            json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "{\"title\":\"Duck Quiz\"}" }] }
                }]
            }),
        )
        .await;
        let gem = GeminiSystem2Provider::new(
            "gem-1",
            "gemini-2.5-flash",
            Some(&format!("http://{gem_addr}")),
            "gem-test-key",
            vec![System2Role::FastTemplate],
            5,
            true,
        )
        .unwrap();
        let mut gem_req = System2Request::new(System2Role::FastTemplate, "duck quiz");
        gem_req.json_schema = Some(json!({ "type": "object" }));
        let gem_res = gem.generate(&gem_req).await.unwrap();
        assert_eq!(gem_res.json.unwrap()["title"], "Duck Quiz");
        gem_srv.await.unwrap();

        // 2. OpenAI-compatible
        let (oai_addr, oai_srv) = spawn_mock_http_server(
            "POST /v1/chat/completions HTTP/1.1",
            ("authorization", "Bearer oai-key-1"),
            true,
            json!({
                "choices": [{
                    "message": { "content": "OpenAI canvas reply" }
                }]
            }),
        )
        .await;
        let oai = OpenAiCompatibleSystem2Provider::new(
            "oai-1",
            "gpt-4o-mini",
            Some(&format!("http://{oai_addr}")),
            Some("oai-key-1".into()),
            vec![System2Role::CreativeCanvas],
            5,
            true,
        )
        .unwrap();
        let oai_res = oai
            .generate(&System2Request::new(System2Role::CreativeCanvas, "make game"))
            .await
            .unwrap();
        assert_eq!(oai_res.text, "OpenAI canvas reply");
        oai_srv.await.unwrap();

        // 3. Anthropic
        let (anth_addr, anth_srv) = spawn_mock_http_server(
            "POST /v1/messages HTTP/1.1",
            ("x-api-key", "anth-key-1"),
            true,
            json!({
                "content": [{ "type": "text", "text": "Anthropic reasoning reply" }]
            }),
        )
        .await;
        let anth = AnthropicSystem2Provider::new(
            "anth-1",
            "claude-3-5-haiku",
            Some(&format!("http://{anth_addr}")),
            "anth-key-1",
            vec![System2Role::Reasoning],
            5,
            true,
        )
        .unwrap();
        let anth_res = anth
            .generate(&System2Request::new(System2Role::Reasoning, "plan"))
            .await
            .unwrap();
        assert_eq!(anth_res.text, "Anthropic reasoning reply");
        anth_srv.await.unwrap();

        // 4. HTTP Plugin
        let (plug_addr, plug_srv) = spawn_mock_http_server(
            "POST /v1/system2/generate HTTP/1.1",
            ("authorization", "Bearer plug-key-1"),
            true,
            json!({
                "text": "Plugin output",
                "json": { "ok": true },
                "model": "custom-1"
            }),
        )
        .await;
        let plug = HttpPluginSystem2Provider::new(
            "plug-1",
            "fallback-model",
            &format!("http://{plug_addr}"),
            Some("plug-key-1".into()),
            vec![System2Role::RigAuthor],
            5,
            true,
        )
        .unwrap();
        let plug_res = plug
            .generate(&System2Request::new(System2Role::RigAuthor, "rig"))
            .await
            .unwrap();
        assert_eq!(plug_res.text, "Plugin output");
        assert_eq!(plug_res.model, "custom-1");
        assert_eq!(plug_res.json.unwrap()["ok"], true);
        plug_srv.await.unwrap();
    }

    #[tokio::test]
    async fn fixture_provider_covers_fast_templates_creative_canvas_and_repair() {
        let fix = FixtureSystem2Provider::default();

        let quiz = fix
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "make a choice_quiz about animals",
            ))
            .await
            .unwrap();
        assert_eq!(quiz.json.as_ref().unwrap()["template"], "choice_quiz");
        assert!(!quiz.json.unwrap()["rounds"].as_array().unwrap().is_empty());

        let mem = fix
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "build a memory_grid game",
            ))
            .await
            .unwrap();
        assert_eq!(mem.json.as_ref().unwrap()["template"], "memory_grid");
        assert!(mem.json.unwrap()["cards"].as_array().unwrap().len() >= 4);

        let story = fix
            .generate(&System2Request::new(
                System2Role::FastTemplate,
                "tell a spotlight_story about a duck",
            ))
            .await
            .unwrap();
        assert_eq!(story.json.as_ref().unwrap()["template"], "spotlight_story");
        assert!(story.json.unwrap()["pages"].as_array().unwrap().len() >= 2);

        let creative = fix
            .generate(&System2Request::new(
                System2Role::CreativeCanvas,
                "interactive solar system explorer",
            ))
            .await
            .unwrap();
        let cjson = creative.json.unwrap();
        let html = cjson["html"].as_str().unwrap();
        assert!(html.contains("window.quack.onCommand"));
        assert!(html.contains("window.quack.emit"));
        assert!(!cjson["commands"].as_array().unwrap().is_empty());

        let mut repair_req = System2Request::new(System2Role::Repair, "fix runtime error");
        repair_req.prior_html = Some("<html><script>bad(</script></html>".into());
        repair_req.error_context = Some("SyntaxError: unexpected token".into());
        let repaired = fix.generate(&repair_req).await.unwrap();
        assert!(repaired.text.contains("<!DOCTYPE html>"));
        assert!(repaired.text.contains("window.quack.onCommand"));
        assert!(repaired.text.contains("SyntaxError: unexpected token"));
    }

    #[tokio::test]
    async fn router_from_config_sorts_priority_skips_disabled_and_handles_missing_role() {
        let cfg = System2Config {
            enabled: true,
            max_concurrent_jobs: 2,
            default_timeout_secs: 10,
            sources: vec![
                System2SourceConfig {
                    id: "disabled-first".into(),
                    kind: "fixture".into(),
                    model: "m0".into(),
                    roles: vec![System2Role::FastTemplate],
                    priority: 1,
                    enabled: false,
                    ..Default::default()
                },
                System2SourceConfig {
                    id: "second-prio".into(),
                    kind: "fixture".into(),
                    model: "m2".into(),
                    roles: vec![System2Role::FastTemplate],
                    priority: 20,
                    enabled: true,
                    ..Default::default()
                },
                System2SourceConfig {
                    id: "first-prio".into(),
                    kind: "fixture".into(),
                    model: "m1".into(),
                    roles: vec![System2Role::FastTemplate],
                    priority: 5,
                    enabled: true,
                    ..Default::default()
                },
            ],
        };
        let router = System2Router::from_config(&cfg).unwrap();
        let res = router
            .generate(&System2Request::new(System2Role::FastTemplate, "duck quiz"))
            .await
            .unwrap();
        assert_eq!(res.provider_id, "first-prio");

        let no_role = router
            .generate(&System2Request::new(System2Role::Reasoning, "reason"))
            .await
            .unwrap_err();
        assert!(matches!(no_role, System2Error::NoProviderForRole(System2Role::Reasoning)));
    }

    #[tokio::test]
    async fn system2_router_hot_reload_and_openai_resilience() {
        // 1. Hot-reload swaps providers across shared Arc<System2Router> without restart.
        let router = Arc::new(System2Router::from_config(&System2Config::default()).unwrap());
        let err = router
            .generate(&System2Request::new(System2Role::FastTemplate, "quiz"))
            .await
            .unwrap_err();
        assert!(matches!(err, System2Error::NoProviderForRole(System2Role::FastTemplate)));

        let reloaded_cfg = System2Config {
            enabled: true,
            max_concurrent_jobs: 2,
            default_timeout_secs: 45,
            sources: vec![System2SourceConfig {
                id: "hot-reloaded-fixture".into(),
                kind: "fixture".into(),
                model: "qwen4-35b-a3b".into(),
                roles: vec![System2Role::FastTemplate, System2Role::Reasoning],
                priority: 10,
                enabled: true,
                ..Default::default()
            }],
        };
        let rev = router.reload(&reloaded_cfg, None).unwrap();
        assert_eq!(rev, 2);
        let res = router
            .generate(&System2Request::new(System2Role::FastTemplate, "quiz"))
            .await
            .unwrap();
        assert_eq!(res.provider_id, "hot-reloaded-fixture");

        // 2. extract_json_value strips <think>, markdown fences, and outer prose.
        let fenced = "<think>checking</think>\n```json\n{\"ok\":true,\"items\":[1,2]}\n```";
        assert_eq!(
            extract_json_value(fenced),
            Some(json!({"ok": true, "items": [1, 2]}))
        );
        assert_eq!(
            extract_json_value("Here is JSON: {\"title\":\"בדיקה\"} done."),
            Some(json!({"title": "בדיקה"}))
        );

        // 3. /v1 normalization avoids /v1/v1 doubling and supports kind = "openai" + LAN HTTP + 400 fallback.
        let base_a = validate_provider_url_with_policy("http://127.0.0.1:8080/v1", true, true, true).unwrap();
        assert_eq!(
            normalize_openai_endpoint(&base_a, "chat/completions"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        let base_b = validate_provider_url_with_policy("http://127.0.0.1:8080", true, true, true).unwrap();
        assert_eq!(
            normalize_openai_endpoint(&base_b, "chat/completions"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );

        // 4. Loopback OpenAI server rejecting json_schema with HTTP 400 retries with json_object & parses fenced JSON.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if attempt == 0 {
                    assert!(req_str.contains("\"json_schema\""));
                    let resp = "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\"error\":\"unsupported schema\"}";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    assert!(req_str.contains("\"json_object\""));
                    let body = json!({
                        "choices": [{
                            "message": {
                                "content": "<think>plan</think>\n```json\n{\"kind\":\"board\",\"title\":\"שלום\"}\n```"
                            }
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let openai_cfg = System2Config {
            enabled: true,
            max_concurrent_jobs: 2,
            default_timeout_secs: 10,
            sources: vec![System2SourceConfig {
                id: "local_server".into(),
                kind: "openai".into(),
                model: "qwen4-35b-a3b".into(),
                base_url: Some(format!("http://{addr}/v1")),
                api_key_env: None,
                roles: vec![System2Role::FastTemplate],
                priority: 1,
                enabled: true,
                allow_loopback: true,
                allow_lan_http: true,
                allow_tailscale: true,
                ..Default::default()
            }],
        };
        router.reload(&openai_cfg, None).unwrap();
        let req = System2Request::new(System2Role::FastTemplate, "make board")
            .with_json_schema(json!({"type": "object"}));
        let out = router.generate(&req).await.unwrap();
        assert_eq!(out.provider_id, "local_server");
        assert_eq!(
            out.json,
            Some(json!({"kind": "board", "title": "שלום"}))
        );
        srv.await.unwrap();
    }
}
