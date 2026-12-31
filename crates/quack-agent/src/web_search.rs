// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Grounded Web Search providers (`web.search`) with automatic failover:
//! 1. Gemini REST `:generateContent` (`tools: [{"google_search": {}}]`)
//! 2. xAI Responses API (`POST /v1/responses`, `tools: [{"type": "web_search"}]`) via `xai_oauth` or `XAI_API_KEY`
//! 3. ChatGPT Codex Responses API (`POST /responses`, `tools: [{"type": "web_search"}]`) via `openai_codex` OAuth
//!
//! A slow provider is hedged with the next one, and the whole chain answers within one budget.
//!
//! Security & runtime guarantees:
//! - Dynamic per-call credential lookup via [`crate::companion::resolve_provider_api_key`],
//!   [`crate::xai_auth`], and [`crate::codex_auth`] with zero restart.
//! - Sensitive HTTP auth headers only (never `?key=` in URLs) and strict credential
//!   redaction across all transport/HTTP error messages.
//! - Shared `reqwest::Client` with `redirect::Policy::none()`, 15s default timeout,
//!   `rustls` ring crypto provider, SSRF validation, and 512 KiB streaming body cap.
//! - Grounding sources are strictly filtered to `https://` URLs without control chars
//!   or embedded credentials, inline markdown citations are stripped from spoken text,
//!   and all output text/titles truncate on UTF-8 boundaries.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::sanitize_text;
use crate::security::{HttpSchemePolicy, SsrfPolicy, validate_ssrf_url};
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_WEB_SEARCH_MODEL: &str = "gemini-3.8-flash";
pub const DEFAULT_XAI_WEB_SEARCH_MODEL: &str = "grok-4-1-fast-non-reasoning";
pub const WEB_SEARCH_MODEL_ENV: &str = "QUACK_WEB_SEARCH_MODEL";
pub const XAI_WEB_SEARCH_MODEL_ENV: &str = "QUACK_XAI_WEB_SEARCH_MODEL";
pub const DEFAULT_WEB_SEARCH_TIMEOUT_SECS: u64 = 15;
pub const MAX_WEB_SEARCH_BODY_BYTES: usize = 512 * 1024;

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const MAX_ANSWER_BYTES: usize = 1_536;
const MAX_TITLE_BYTES: usize = 160;
const MAX_SOURCES: usize = 6;
const MAX_EXHAUSTED_ENTRIES: usize = 8;
const SEARCH_RECHECK_AFTER: Duration = Duration::from_secs(15 * 60);
pub(crate) const SEARCH_DEPLETED: &str =
    "Live search is temporarily unavailable. Do not retry or guess a current fact.";
/// WHY: the appliance closes a silent thinking turn after 15 s (`THINKING_STALL_TIMEOUT` in
/// `crates/quack/src/core.rs`). The whole chain must end well before that, leaving time for the
/// model to call the tool and to start speaking the answer.
const SEARCH_CHAIN_BUDGET: Duration = Duration::from_millis(9_500);
/// How long the newest provider may stay silent before the next one starts alongside it.
const SEARCH_HEDGE_AFTER: Duration = Duration::from_secs(4);
const SEARCH_OUT_OF_TIME: &str =
    "Live search did not answer in time. Say you could not check right now; do not guess.";

const fn default_true() -> bool {
    true
}

fn default_model() -> String {
    DEFAULT_WEB_SEARCH_MODEL.to_string()
}

fn default_api_key_env() -> String {
    "GEMINI_API_KEY".to_string()
}

const fn default_timeout_secs() -> u64 {
    DEFAULT_WEB_SEARCH_TIMEOUT_SECS
}

/// Declarative configuration for Gemini Grounded Web Search (`[quack.web_search]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    pub base_url: Option<String>,
    pub allow_loopback: bool,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: default_model(),
            api_key_env: default_api_key_env(),
            timeout_secs: default_timeout_secs(),
            base_url: None,
            allow_loopback: false,
        }
    }
}

/// One grounded web citation returned by `web.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchSource {
    pub title: String,
    pub url: String,
}

/// Structured output returned by [`WebSearchProvider::search`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchResult {
    pub query: String,
    pub answer: String,
    pub sources: Vec<WebSearchSource>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::api_usage::TurnTokenUsage>,
}

/// Pluggable backend trait for `web.search`.
#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    fn is_configured(&self) -> bool;
    /// Whether this provider has credentials configured but is paused in a `402` cooldown.
    fn is_depleted_cooldown(&self) -> bool {
        false
    }
    async fn search(&self, query: &str, lang: Option<&str>) -> Result<WebSearchResult, String>;
}

/// Unconfigured web search provider (`is_configured() -> false`).
#[derive(Debug, Clone, Default)]
pub struct UnconfiguredWebSearchProvider;

#[async_trait]
impl WebSearchProvider for UnconfiguredWebSearchProvider {
    fn is_configured(&self) -> bool {
        false
    }

    async fn search(&self, _query: &str, _lang: Option<&str>) -> Result<WebSearchResult, String> {
        Err("web search is not configured".to_string())
    }
}

/// Deterministic offline fixture provider for unit tests and evals (`is_configured() -> true`).
#[derive(Debug, Clone)]
pub struct FixtureWebSearchProvider {
    entries: Vec<(String, WebSearchResult)>,
    fallback: Option<WebSearchResult>,
}

impl FixtureWebSearchProvider {
    pub fn new(entries: impl IntoIterator<Item = (String, WebSearchResult)>) -> Self {
        Self {
            entries: entries.into_iter().collect(),
            fallback: None,
        }
    }

    pub fn single(answer: impl Into<String>, sources: Vec<WebSearchSource>) -> Self {
        Self {
            entries: Vec::new(),
            fallback: Some(WebSearchResult {
                query: String::new(),
                answer: answer.into(),
                sources,
                model: "fixture".to_string(),
                usage: None,
            }),
        }
    }
}

#[async_trait]
impl WebSearchProvider for FixtureWebSearchProvider {
    fn is_configured(&self) -> bool {
        true
    }

    async fn search(&self, query: &str, _lang: Option<&str>) -> Result<WebSearchResult, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        let needle = trimmed.to_ascii_lowercase();
        if let Some((_, res)) = self
            .entries
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(trimmed))
            .or_else(|| {
                self.entries.iter().find(|(k, _)| {
                    let key = k.trim().to_ascii_lowercase();
                    !key.is_empty() && needle.contains(&key)
                })
            })
        {
            let mut out = res.clone();
            out.query = trimmed.to_string();
            return Ok(out);
        }
        if let Some(ref fb) = self.fallback {
            let mut out = fb.clone();
            out.query = trimmed.to_string();
            return Ok(out);
        }
        Err("no fixture web search result matched query".to_string())
    }
}

/// Shared service wrapper held by `RuntimeContext`.
#[derive(Clone)]
pub struct WebSearchService {
    provider: Arc<dyn WebSearchProvider>,
}

impl WebSearchService {
    pub fn new(provider: Arc<dyn WebSearchProvider>) -> Self {
        Self { provider }
    }

    pub fn unconfigured() -> Self {
        Self::new(Arc::new(UnconfiguredWebSearchProvider))
    }

    pub fn is_configured(&self) -> bool {
        self.provider.is_configured()
    }

    pub async fn search(
        &self,
        query: &str,
        lang: Option<&str>,
    ) -> Result<WebSearchResult, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        self.provider.search(trimmed, lang).await
    }
}

/// Gemini REST grounded search provider using Google Search grounding (`tools: [{"google_search": {}}]`).
pub struct GeminiGroundedSearchProvider {
    enabled: bool,
    cfg_model: String,
    api_key_env: String,
    data_dir: PathBuf,
    api_key_override: Option<String>,
    base_url: String,
    client: reqwest::Client,
    api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    // In-memory only. A newly configured credential bypasses the old pause.
    exhausted: Mutex<Option<(String, Instant)>>,
}

impl fmt::Debug for GeminiGroundedSearchProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiGroundedSearchProvider")
            .field("enabled", &self.enabled)
            .field("cfg_model", &self.cfg_model)
            .field("api_key_env", &self.api_key_env)
            .field("data_dir", &self.data_dir)
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "<redacted>"),
            )
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl GeminiGroundedSearchProvider {
    pub fn new(cfg: WebSearchConfig, data_dir: impl Into<PathBuf>) -> Result<Self, String> {
        let raw_base = cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_BASE_URL);
        let policy = SsrfPolicy {
            scheme: if cfg.allow_loopback {
                HttpSchemePolicy::HttpsOrLoopbackHttp
            } else {
                HttpSchemePolicy::HttpsOnly
            },
            allow_loopback: cfg.allow_loopback,
            allow_private_lan: false,
            allow_cgnat: false,
            allow_query_or_fragment: false,
            block_local_tld: !cfg.allow_loopback,
            block_internal_tld: true,
            block_env_placeholders: true,
        };
        let parsed = validate_ssrf_url(raw_base, policy)
            .map_err(|e| format!("invalid web_search base_url: {e}"))?;
        let base_url = parsed.as_str().trim_end_matches('/').to_string();

        if !cfg.model.trim().is_empty() {
            let _ = clean_model_segment(&cfg.model)?;
        }

        let client = build_http_client(Duration::from_secs(cfg.timeout_secs.clamp(1, 30)))?;

        Ok(Self {
            enabled: cfg.enabled,
            cfg_model: cfg.model,
            api_key_env: cfg.api_key_env,
            data_dir: data_dir.into(),
            api_key_override: None,
            base_url,
            client,
            api_usage: None,
            exhausted: Mutex::new(None),
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key_override = Some(api_key.into());
        self
    }

    pub fn with_api_usage(mut self, api_usage: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        self.api_usage = Some(api_usage);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_timeout_duration(mut self, timeout: Duration) -> Result<Self, String> {
        self.client = build_http_client(timeout)?;
        Ok(self)
    }

    fn resolve_api_key(&self) -> Option<String> {
        if let Some(ref override_key) = self.api_key_override {
            let trimmed = override_key.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
            return None;
        }
        crate::companion::resolve_provider_api_key(&self.data_dir, "gemini", &self.api_key_env)
    }

    fn resolve_model_with_env(
        &self,
        env_lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<String, String> {
        let env_model = env_lookup(WEB_SEARCH_MODEL_ENV)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let raw = env_model
            .as_deref()
            .or_else(|| {
                let m = self.cfg_model.trim();
                (!m.is_empty()).then_some(m)
            })
            .unwrap_or(DEFAULT_WEB_SEARCH_MODEL);
        clean_model_segment(raw)
    }

    fn cooling_down(&self, key: &str) -> bool {
        self.exhausted.lock().unwrap().as_ref().is_some_and(|(id, until)|
            Instant::now() < *until && id == &crate::security::sha256_hex(key.as_bytes()))
    }

    fn resolve_model(&self) -> Result<String, String> {
        self.resolve_model_with_env(|name| std::env::var(name).ok())
    }
}

#[async_trait]
impl WebSearchProvider for GeminiGroundedSearchProvider {
    fn is_configured(&self) -> bool {
        self.enabled && self.resolve_api_key().is_some_and(|key| !self.cooling_down(&key))
    }

    fn is_depleted_cooldown(&self) -> bool {
        self.enabled && self.resolve_api_key().is_some_and(|key| self.cooling_down(&key))
    }

    async fn search(&self, query: &str, lang: Option<&str>) -> Result<WebSearchResult, String> {
        if !self.enabled {
            return Err("web search is disabled".to_string());
        }
        let clean_query = query.trim();
        if clean_query.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        let api_key = self
            .resolve_api_key()
            .ok_or_else(|| "web search is not configured (missing Gemini API key)".to_string())?;
        if self.cooling_down(&api_key) {
            return Err(SEARCH_DEPLETED.into());
        }
        let clean_model = self.resolve_model()?;

        let endpoint = format!(
            "{}/v1beta/models/{clean_model}:generateContent",
            self.base_url
        );

        let mut key_header = HeaderValue::from_str(&api_key)
            .map_err(|_| "invalid Gemini API key header".to_string())?;
        key_header.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", key_header);

        let system_instruction = build_search_system_instruction(lang);
        let body = json!({
            "systemInstruction": {
                "parts": [{ "text": system_instruction }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": clean_query }]
            }],
            "tools": [{ "google_search": {} }],
            "generationConfig": {
                "thinkingConfig": {
                    "thinkingBudget": 0
                }
            }
        });

        let mut resp = self
            .client
            .post(&endpoint)
            .headers(headers)
            .header(CONTENT_TYPE, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                };
                redact_secret(&format!("web search {kind}: {e}"), Some(&api_key))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            // A provider body can echo the query or credentials. Keep only
            // the status code, and never turn an ordinary 429 into a billing claim.
            if status.as_u16() == 402 {
                *self.exhausted.lock().unwrap() = Some((
                    crate::security::sha256_hex(api_key.as_bytes()), Instant::now() + SEARCH_RECHECK_AFTER
                ));
                log::warn!(
                    event = "web_search_credits_depleted",
                    provider = "gemini",
                    retry_after_secs = SEARCH_RECHECK_AFTER.as_secs();
                    "Paused grounded search after a payment-required response"
                );
                return Err(SEARCH_DEPLETED.into());
            }
            return Err(format!("web search failed: HTTP {status} [REDACTED]"));
        }

        if resp
            .content_length()
            .is_some_and(|len| len > MAX_WEB_SEARCH_BODY_BYTES as u64)
        {
            return Err(format!(
                "web search response exceeded {} bytes",
                MAX_WEB_SEARCH_BODY_BYTES
            ));
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            let kind = if e.is_timeout() {
                "timed out"
            } else {
                "read failed"
            };
            redact_secret(&format!("web search {kind}: {e}"), Some(&api_key))
        })? {
            if bytes.len().saturating_add(chunk.len()) > MAX_WEB_SEARCH_BODY_BYTES {
                return Err(format!(
                    "web search response exceeded {} bytes",
                    MAX_WEB_SEARCH_BODY_BYTES
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("web search response JSON parse failed: {e}"))?;

        let result = parse_gemini_grounded_response(clean_query, &clean_model, &payload)?;
        if let (Some(store), Some(usage)) = (&self.api_usage, result.usage.clone()) {
            store.record(crate::api_usage::ApiUsageEvent::new(
                "gemini",
                &clean_model,
                crate::api_usage::UsageModality::GroundedSearch,
                usage,
                1,
                0,
            ));
        }
        Ok(result)
    }
}

/// Grounded web search provider backed by xAI Responses API (`POST /v1/responses`)
/// with `tools: [{"type": "web_search"}]`, authenticating via `xai_oauth` (with automatic
/// Flock-coordinated refresh on HTTP 401) or `XAI_API_KEY`.
pub struct XaiGroundedSearchProvider {
    enabled: bool,
    cfg_model: String,
    data_dir: PathBuf,
    api_key_override: Option<String>,
    broker_from_owner: Option<crate::xai_auth::XaiFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
    base_url: String,
    client: reqwest::Client,
    api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    exhausted: Mutex<HashMap<String, Instant>>,
}

impl fmt::Debug for XaiGroundedSearchProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XaiGroundedSearchProvider")
            .field("enabled", &self.enabled)
            .field("cfg_model", &self.cfg_model)
            .field("data_dir", &self.data_dir)
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "<redacted>"),
            )
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl XaiGroundedSearchProvider {
    pub fn new(
        enabled: bool,
        timeout_secs: u64,
        base_url: Option<&str>,
        allow_loopback: bool,
        data_dir: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let raw_base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::xai_auth::XAI_API_BASE_URL);
        let parsed = validate_ssrf_url(raw_base, web_search_ssrf_policy(allow_loopback))
            .map_err(|e| format!("invalid xai web_search base_url: {e}"))?;
        let client = build_http_client(Duration::from_secs(timeout_secs.clamp(1, 30)))?;
        Ok(Self {
            enabled,
            cfg_model: DEFAULT_XAI_WEB_SEARCH_MODEL.to_string(),
            data_dir: data_dir.into(),
            api_key_override: None,
            broker_from_owner: None,
            on_rotated_broadcast: None,
            base_url: parsed.as_str().trim_end_matches('/').to_string(),
            client,
            api_usage: None,
            exhausted: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key_override = Some(api_key.into());
        self
    }

    pub fn with_api_usage(mut self, api_usage: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        self.api_usage = Some(api_usage);
        self
    }

    pub fn with_flock_hooks(
        mut self,
        broker_from_owner: Option<crate::xai_auth::XaiFlockRefreshHook>,
        on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        self.broker_from_owner = broker_from_owner;
        self.on_rotated_broadcast = on_rotated_broadcast;
        self
    }

    fn resolve_model(&self) -> Result<String, String> {
        let env_model = std::env::var(XAI_WEB_SEARCH_MODEL_ENV)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let raw = env_model
            .as_deref()
            .or_else(|| {
                let m = self.cfg_model.trim();
                (!m.is_empty()).then_some(m)
            })
            .unwrap_or(DEFAULT_XAI_WEB_SEARCH_MODEL);
        clean_model_segment(raw)
    }

    fn resolve_static_key(&self) -> Option<String> {
        if let Some(ref override_key) = self.api_key_override {
            let trimmed = override_key.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
            return None;
        }
        crate::companion::resolve_provider_api_key(&self.data_dir, "xai", "XAI_API_KEY")
    }

    fn cooling_down(&self, cred_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.exhausted.lock().unwrap();
        guard.retain(|_, until| now < *until);
        guard.contains_key(cred_id)
    }

    fn mark_depleted(&self, cred_id: String) {
        let now = Instant::now();
        let mut guard = self.exhausted.lock().unwrap();
        guard.retain(|_, until| now < *until);
        if guard.len() >= MAX_EXHAUSTED_ENTRIES
            && !guard.contains_key(&cred_id)
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert(cred_id, now + SEARCH_RECHECK_AFTER);
    }

    fn credential_cooldown_id(token: &str) -> String {
        crate::security::sha256_hex(token.as_bytes())
    }

    async fn resolve_bearer(&self) -> Result<(String, bool), String> {
        if let Some(ref override_key) = self.api_key_override {
            let trimmed = override_key.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Ok((trimmed.to_string(), false));
            }
            return Err("xai web search API key override is invalid".to_string());
        }
        if crate::xai_auth::has_xai_oauth_credentials(&self.data_dir) {
            match crate::xai_auth::resolve_xai_access_token_with_flock(
                &self.data_dir,
                None,
                false,
                self.broker_from_owner.clone(),
                self.on_rotated_broadcast.clone(),
            )
            .await
            {
                Ok(tokens) if !tokens.access_token.trim().is_empty() => {
                    let oauth_id = Self::credential_cooldown_id(&tokens.access_token);
                    if !self.cooling_down(&oauth_id) {
                        return Ok((tokens.access_token, true));
                    }
                    if let Some(api_key) = self.resolve_static_key()
                        && !self.cooling_down(&Self::credential_cooldown_id(&api_key))
                    {
                        return Ok((api_key, false));
                    }
                    return Ok((tokens.access_token, true));
                }
                Ok(_) => {}
                Err(err) => {
                    if let Some(api_key) = self.resolve_static_key() {
                        return Ok((api_key, false));
                    }
                    return Err(format_xai_auth_error(&err));
                }
            }
        }
        if let Some(api_key) = self.resolve_static_key() {
            return Ok((api_key, false));
        }
        Err("xai web search is not configured".to_string())
    }

    async fn send_once(
        &self,
        endpoint: &str,
        token: &str,
        body: &Value,
    ) -> Result<reqwest::Response, String> {
        let mut auth_val = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|_| "invalid xai authorization header".to_string())?;
        auth_val.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth_val);
        self.client
            .post(endpoint)
            .headers(headers)
            .header(CONTENT_TYPE, "application/json")
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                };
                redact_secret(&format!("xai web search {kind}: {e}"), Some(token))
            })
    }
}

#[async_trait]
impl WebSearchProvider for XaiGroundedSearchProvider {
    fn is_configured(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(ref override_key) = self.api_key_override {
            let trimmed = override_key.trim();
            return !trimmed.is_empty()
                && !trimmed.chars().any(char::is_control)
                && !self.cooling_down(&Self::credential_cooldown_id(trimmed));
        }
        if crate::xai_auth::has_xai_oauth_credentials(&self.data_dir) {
            let oauth_cooled = crate::xai_auth::load_xai_tokens_readonly(&self.data_dir)
                .map(|t| Self::credential_cooldown_id(&t.access_token))
                .is_some_and(|id| self.cooling_down(&id));
            if !oauth_cooled {
                return true;
            }
        }
        self.resolve_static_key()
            .is_some_and(|k| !self.cooling_down(&Self::credential_cooldown_id(&k)))
    }

    fn is_depleted_cooldown(&self) -> bool {
        if !self.enabled || self.is_configured() {
            return false;
        }
        if let Some(ref override_key) = self.api_key_override {
            let trimmed = override_key.trim();
            return !trimmed.is_empty()
                && !trimmed.chars().any(char::is_control)
                && self.cooling_down(&Self::credential_cooldown_id(trimmed));
        }
        let oauth_cooled = crate::xai_auth::has_xai_oauth_credentials(&self.data_dir)
            && crate::xai_auth::load_xai_tokens_readonly(&self.data_dir)
                .map(|t| Self::credential_cooldown_id(&t.access_token))
                .is_some_and(|id| self.cooling_down(&id));
        let static_cooled = self
            .resolve_static_key()
            .is_some_and(|k| self.cooling_down(&Self::credential_cooldown_id(&k)));
        oauth_cooled || static_cooled
    }

    async fn search(&self, query: &str, lang: Option<&str>) -> Result<WebSearchResult, String> {
        if !self.enabled {
            return Err("web search is disabled".to_string());
        }
        let clean_query = query.trim();
        if clean_query.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        let (mut token, is_oauth) = self.resolve_bearer().await?;
        let cred_id = Self::credential_cooldown_id(&token);
        if self.cooling_down(&cred_id) {
            return Err(SEARCH_DEPLETED.into());
        }
        let clean_model = self.resolve_model()?;
        let endpoint = format!("{}/responses", self.base_url);
        let mut body = json!({
            "model": clean_model,
            "instructions": build_search_system_instruction(lang),
            "input": [{ "role": "user", "content": clean_query }],
            "tools": [{ "type": "web_search" }],
            "tool_choice": "required",
        });

        let mut resp = self.send_once(&endpoint, &token, &body).await?;
        if resp.status().as_u16() == 401 && is_oauth {
            let refreshed = crate::xai_auth::resolve_xai_access_token_after_unauthorized(
                &self.data_dir,
                None,
                &token,
                self.broker_from_owner.clone(),
                self.on_rotated_broadcast.clone(),
            )
            .await
            .map_err(|err| format_xai_auth_error(&err))?;
            token = refreshed.access_token;
            if token.trim().is_empty() {
                return Err("xai oauth refresh returned an empty token".to_string());
            }
            if self.cooling_down(&Self::credential_cooldown_id(&token)) {
                return Err(SEARCH_DEPLETED.into());
            }
            resp = self.send_once(&endpoint, &token, &body).await?;
        }
        if resp.status().as_u16() == 400 {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("tool_choice");
            }
            resp = self.send_once(&endpoint, &token, &body).await?;
        }

        if !resp.status().is_success() {
            let status = resp.status();
            if status.as_u16() == 402 {
                self.mark_depleted(Self::credential_cooldown_id(&token));
                log::warn!(
                    event = "web_search_credits_depleted",
                    provider = "xai",
                    retry_after_secs = SEARCH_RECHECK_AFTER.as_secs();
                    "Paused grounded search after a payment-required response"
                );
                return Err(SEARCH_DEPLETED.into());
            }
            return Err(format!("xai web search failed: HTTP {status} [REDACTED]"));
        }

        let bytes = read_bounded_search_bytes(resp, Some(&token)).await?;
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("xai web search response JSON parse failed: {e}"))?;
        let result = parse_responses_grounded_json(clean_query, &clean_model, &payload)?;
        if let (Some(store), Some(usage)) = (&self.api_usage, result.usage.clone()) {
            store.record(crate::api_usage::ApiUsageEvent::new(
                "xai",
                &result.model,
                crate::api_usage::UsageModality::GroundedSearch,
                usage,
                1,
                0,
            ));
        }
        Ok(result)
    }
}

/// Grounded web search provider backed by ChatGPT Codex OAuth Responses API
/// (`POST /responses` with `tools: [{"type": "web_search"}]` and SSE streaming).
pub struct CodexGroundedSearchProvider {
    enabled: bool,
    cfg_model: String,
    data_dir: PathBuf,
    token_override: Option<String>,
    broker_from_owner: Option<crate::codex_auth::CodexFlockRefreshHook>,
    on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
    base_url: String,
    client: reqwest::Client,
    api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    exhausted: Mutex<HashMap<String, Instant>>,
    relogin_cooldown: Mutex<HashMap<String, Instant>>,
    #[cfg(test)]
    issuer_override: Option<String>,
}

impl fmt::Debug for CodexGroundedSearchProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexGroundedSearchProvider")
            .field("enabled", &self.enabled)
            .field("cfg_model", &self.cfg_model)
            .field("data_dir", &self.data_dir)
            .field(
                "token_override",
                &self.token_override.as_ref().map(|_| "<redacted>"),
            )
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl CodexGroundedSearchProvider {
    pub fn new(
        enabled: bool,
        timeout_secs: u64,
        base_url: Option<&str>,
        allow_loopback: bool,
        data_dir: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let raw_base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::codex_auth::CODEX_BACKEND_BASE_URL);
        let parsed = validate_ssrf_url(raw_base, web_search_ssrf_policy(allow_loopback))
            .map_err(|e| format!("invalid codex web_search base_url: {e}"))?;
        let client = build_http_client(Duration::from_secs(timeout_secs.clamp(1, 30)))?;
        Ok(Self {
            enabled,
            cfg_model: crate::voice_openai_codex::DEFAULT_CODEX_BRAIN_MODEL.to_string(),
            data_dir: data_dir.into(),
            token_override: None,
            broker_from_owner: None,
            on_rotated_broadcast: None,
            base_url: parsed.as_str().trim_end_matches('/').to_string(),
            client,
            api_usage: None,
            exhausted: Mutex::new(HashMap::new()),
            relogin_cooldown: Mutex::new(HashMap::new()),
            #[cfg(test)]
            issuer_override: None,
        })
    }

    pub fn with_access_token(mut self, token: impl Into<String>) -> Self {
        self.token_override = Some(token.into());
        self
    }

    #[cfg(test)]
    fn with_issuer_override(mut self, issuer: impl Into<String>) -> Self {
        self.issuer_override = Some(issuer.into());
        self
    }

    fn issuer_override_str(&self) -> Option<&str> {
        #[cfg(test)]
        {
            self.issuer_override.as_deref()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    pub fn with_api_usage(mut self, api_usage: Arc<crate::api_usage::ApiUsageStore>) -> Self {
        self.api_usage = Some(api_usage);
        self
    }

    pub fn with_flock_hooks(
        mut self,
        broker_from_owner: Option<crate::codex_auth::CodexFlockRefreshHook>,
        on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        self.broker_from_owner = broker_from_owner;
        self.on_rotated_broadcast = on_rotated_broadcast;
        self
    }

    fn cooling_down(&self, cred_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.exhausted.lock().unwrap();
        guard.retain(|_, until| now < *until);
        guard.contains_key(cred_id)
    }

    fn mark_depleted(&self, cred_id: String) {
        let now = Instant::now();
        let mut guard = self.exhausted.lock().unwrap();
        guard.retain(|_, until| now < *until);
        if guard.len() >= MAX_EXHAUSTED_ENTRIES
            && !guard.contains_key(&cred_id)
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert(cred_id, now + SEARCH_RECHECK_AFTER);
    }

    fn relogin_cooling_down(&self, cred_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.relogin_cooldown.lock().unwrap();
        guard.retain(|_, until| now < *until);
        guard.contains_key(cred_id)
    }

    fn mark_relogin_required(&self, cred_id: String) {
        let now = Instant::now();
        let mut guard = self.relogin_cooldown.lock().unwrap();
        guard.retain(|_, until| now < *until);
        let already_cooling = guard.contains_key(&cred_id);
        if guard.len() >= MAX_EXHAUSTED_ENTRIES
            && !already_cooling
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert(cred_id, now + SEARCH_RECHECK_AFTER);
        drop(guard);
        if !already_cooling {
            log::warn!(
                event = "web_search_auth_relogin_required",
                provider = "openai_codex",
                retry_after_secs = SEARCH_RECHECK_AFTER.as_secs();
                "Paused grounded search after OAuth relogin-required response"
            );
        }
    }

    fn classify_and_record_codex_auth_error(
        &self,
        err: crate::codex_auth::CodexAuthError,
        pre_refresh_id: &str,
    ) -> String {
        match err {
            crate::codex_auth::CodexAuthError::ReloginRequired(_) => {
                self.mark_relogin_required(pre_refresh_id.to_string());
                "codex oauth relogin required [REDACTED]".to_string()
            }
            crate::codex_auth::CodexAuthError::RateLimited { .. } => {
                "codex oauth rate limited: HTTP 429 [REDACTED]".to_string()
            }
            crate::codex_auth::CodexAuthError::Http { status, .. } => {
                format!("codex oauth refresh failed: HTTP {status} [REDACTED]")
            }
            crate::codex_auth::CodexAuthError::Transport(msg) => {
                if msg.to_ascii_lowercase().contains("timed out") {
                    "codex oauth refresh timed out [REDACTED]".to_string()
                } else {
                    "codex oauth transport failed [REDACTED]".to_string()
                }
            }
            crate::codex_auth::CodexAuthError::OwnerUnavailable(_)
            | crate::codex_auth::CodexAuthError::Missing
            | crate::codex_auth::CodexAuthError::Storage(_) => {
                "codex oauth refresh failed [REDACTED]".to_string()
            }
        }
    }

    fn credential_cooldown_id(token: &str) -> String {
        crate::security::sha256_hex(token.as_bytes())
    }

    async fn resolve_token(&self) -> Result<(String, Option<String>, bool), String> {
        if let Some(ref override_tok) = self.token_override {
            let trimmed = override_tok.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Ok((trimmed.to_string(), None, false));
            }
            return Err("codex web search token override is invalid".to_string());
        }
        let Some(stored) = crate::codex_auth::load_codex_tokens_readonly(&self.data_dir) else {
            return Err("codex web search is not configured".to_string());
        };
        let pre_refresh_id = Self::credential_cooldown_id(&stored.access_token);
        if self.relogin_cooling_down(&pre_refresh_id) {
            return Err("codex oauth relogin required [REDACTED]".to_string());
        }
        let tokens = crate::codex_auth::resolve_codex_access_token_with_flock(
            &self.data_dir,
            self.issuer_override_str(),
            self.broker_from_owner.clone(),
            self.on_rotated_broadcast.clone(),
        )
        .await
        .map_err(|err| self.classify_and_record_codex_auth_error(err, &pre_refresh_id))?;
        if tokens.access_token.trim().is_empty() {
            return Err("codex oauth token is empty".to_string());
        }
        Ok((tokens.access_token, tokens.account_id, true))
    }

    async fn send_once(
        &self,
        endpoint: &str,
        token: &str,
        account_id: Option<&str>,
        body: &Value,
    ) -> Result<reqwest::Response, String> {
        let mut headers = crate::codex_auth::codex_request_headers(token, &self.base_url)
            .map_err(|e| format!("codex headers build failed: {e}"))?;
        if let Some(auth) = headers.get_mut(AUTHORIZATION) {
            auth.set_sensitive(true);
        }
        if !headers.contains_key("chatgpt-account-id")
            && let Some(acct) = account_id.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(val) = HeaderValue::from_str(acct)
        {
            headers.insert(
                reqwest::header::HeaderName::from_static("chatgpt-account-id"),
                val,
            );
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        self.client
            .post(endpoint)
            .headers(headers)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                };
                redact_secret(&format!("codex web search {kind}: {e}"), Some(token))
            })
    }
}

#[async_trait]
impl WebSearchProvider for CodexGroundedSearchProvider {
    fn is_configured(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(ref override_tok) = self.token_override {
            let trimmed = override_tok.trim();
            return !trimmed.is_empty()
                && !trimmed.chars().any(char::is_control)
                && !self.cooling_down(&Self::credential_cooldown_id(trimmed));
        }
        let Some(tokens) = crate::codex_auth::load_codex_tokens_readonly(&self.data_dir) else {
            return false;
        };
        let cred_id = Self::credential_cooldown_id(&tokens.access_token);
        !self.cooling_down(&cred_id) && !self.relogin_cooling_down(&cred_id)
    }

    fn is_depleted_cooldown(&self) -> bool {
        if !self.enabled || self.is_configured() {
            return false;
        }
        if let Some(ref override_tok) = self.token_override {
            let trimmed = override_tok.trim();
            return !trimmed.is_empty()
                && !trimmed.chars().any(char::is_control)
                && self.cooling_down(&Self::credential_cooldown_id(trimmed));
        }
        crate::codex_auth::load_codex_tokens_readonly(&self.data_dir)
            .map(|t| Self::credential_cooldown_id(&t.access_token))
            .is_some_and(|id| self.cooling_down(&id))
    }

    async fn search(&self, query: &str, lang: Option<&str>) -> Result<WebSearchResult, String> {
        if !self.enabled {
            return Err("web search is disabled".to_string());
        }
        let clean_query = query.trim();
        if clean_query.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        let (mut token, mut account_id, is_oauth) = self.resolve_token().await?;
        if self.cooling_down(&Self::credential_cooldown_id(&token)) {
            return Err(SEARCH_DEPLETED.into());
        }
        let clean_model = clean_model_segment(&self.cfg_model)?;
        let endpoint = format!("{}/responses", self.base_url);
        let body = json!({
            "model": clean_model,
            "instructions": build_search_system_instruction(lang),
            "input": [{
                "role": "user",
                "content": [{ "type": "input_text", "text": clean_query }]
            }],
            "tools": [{ "type": "web_search" }],
            "reasoning": { "effort": "low" },
            "store": false,
            "stream": true,
        });

        let mut resp = self
            .send_once(&endpoint, &token, account_id.as_deref(), &body)
            .await?;
        if resp.status().as_u16() == 401 && is_oauth {
            let pre_refresh_id = Self::credential_cooldown_id(&token);
            let refreshed = crate::codex_auth::resolve_codex_access_token_after_unauthorized(
                &self.data_dir,
                self.issuer_override_str(),
                &token,
                self.broker_from_owner.clone(),
                self.on_rotated_broadcast.clone(),
            )
            .await
            .map_err(|err| self.classify_and_record_codex_auth_error(err, &pre_refresh_id))?;
            token = refreshed.access_token;
            account_id = refreshed.account_id;
            if token.trim().is_empty() {
                return Err("codex oauth refresh returned an empty token".to_string());
            }
            if self.cooling_down(&Self::credential_cooldown_id(&token)) {
                return Err(SEARCH_DEPLETED.into());
            }
            resp = self
                .send_once(&endpoint, &token, account_id.as_deref(), &body)
                .await?;
        }

        if !resp.status().is_success() {
            let status = resp.status();
            if status.as_u16() == 402 {
                self.mark_depleted(Self::credential_cooldown_id(&token));
                log::warn!(
                    event = "web_search_credits_depleted",
                    provider = "openai_codex",
                    retry_after_secs = SEARCH_RECHECK_AFTER.as_secs();
                    "Paused grounded search after a payment-required response"
                );
                return Err(SEARCH_DEPLETED.into());
            }
            return Err(format!("codex web search failed: HTTP {status} [REDACTED]"));
        }

        let bytes = read_bounded_search_bytes(resp, Some(&token)).await?;
        let raw_sse = std::str::from_utf8(&bytes)
            .map_err(|_| "codex web search response was not valid UTF-8".to_string())?;
        let result = parse_codex_grounded_sse(clean_query, &clean_model, raw_sse)?;
        if let (Some(store), Some(usage)) = (&self.api_usage, result.usage.clone()) {
            store.record(crate::api_usage::ApiUsageEvent::new(
                "openai_codex",
                &result.model,
                crate::api_usage::UsageModality::GroundedSearch,
                usage,
                1,
                0,
            ));
        }
        Ok(result)
    }
}

/// Ordered failover wrapper chaining multiple [`WebSearchProvider`] backends.
///
/// Starts each currently configured backend in priority order (`Gemini -> xAI -> Codex`),
/// advancing at once when a provider hits depleted credits (`402`) or fails, and after
/// `SEARCH_HEDGE_AFTER` when it is merely slow. The first success wins.
pub struct FallbackWebSearchProvider {
    providers: Vec<(&'static str, Arc<dyn WebSearchProvider>)>,
    budget: Duration,
    hedge_after: Duration,
}

impl fmt::Debug for FallbackWebSearchProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.providers.iter().map(|(n, _)| *n).collect();
        f.debug_struct("FallbackWebSearchProvider")
            .field("providers", &names)
            .finish()
    }
}

impl FallbackWebSearchProvider {
    pub fn new(providers: Vec<(&'static str, Arc<dyn WebSearchProvider>)>) -> Self {
        Self {
            providers,
            budget: SEARCH_CHAIN_BUDGET,
            hedge_after: SEARCH_HEDGE_AFTER,
        }
    }

    /// Build the default grounded web search chain: Gemini -> xAI (`xai_oauth`/`XAI_API_KEY`) -> ChatGPT Codex OAuth.
    pub fn default_chain(
        cfg: WebSearchConfig,
        data_dir: impl Into<PathBuf>,
        api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
        family_link: Option<Arc<crate::family_link::FamilyLinkService>>,
        settings: Option<Arc<crate::state::SettingsStore>>,
    ) -> Result<Self, String> {
        let dir = data_dir.into();
        let enabled = cfg.enabled;
        let timeout_secs = cfg.timeout_secs;
        let mut gemini = GeminiGroundedSearchProvider::new(cfg, &dir)?;
        let mut xai = XaiGroundedSearchProvider::new(enabled, timeout_secs, None, false, &dir)?;
        let mut codex =
            CodexGroundedSearchProvider::new(enabled, timeout_secs, None, false, &dir)?;
        if let Some(store) = api_usage {
            gemini = gemini.with_api_usage(Arc::clone(&store));
            xai = xai.with_api_usage(Arc::clone(&store));
            codex = codex.with_api_usage(store);
        }
        if let Some(fl) = family_link {
            let broadcast: Option<Arc<dyn Fn() + Send + Sync>> = settings.map(|st| {
                let state_dir = dir.clone();
                let fl_cb = Arc::clone(&fl);
                Arc::new(move || {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let state_dir = state_dir.clone();
                        let fl_task = Arc::clone(&fl_cb);
                        let st_task = Arc::clone(&st);
                        handle.spawn(async move {
                            crate::push_local_ai_auth_to_flock(&state_dir, &fl_task, &st_task)
                                .await;
                        });
                    }
                }) as Arc<dyn Fn() + Send + Sync>
            });
            xai = xai.with_flock_hooks(Some(fl.build_xai_flock_refresh_hook()), broadcast.clone());
            codex = codex.with_flock_hooks(Some(fl.build_codex_flock_refresh_hook()), broadcast);
        }
        Ok(Self::new(vec![
            ("gemini", Arc::new(gemini)),
            ("xai", Arc::new(xai)),
            ("openai_codex", Arc::new(codex)),
        ]))
    }
}

#[async_trait]
impl WebSearchProvider for FallbackWebSearchProvider {
    fn is_configured(&self) -> bool {
        self.providers.iter().any(|(_, p)| p.is_configured())
    }

    fn is_depleted_cooldown(&self) -> bool {
        !self.is_configured() && self.providers.iter().any(|(_, p)| p.is_depleted_cooldown())
    }

    async fn search(&self, query: &str, lang: Option<&str>) -> Result<WebSearchResult, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("web.search requires a non-empty query".to_string());
        }
        let mut attempted = 0usize;
        let mut depleted_count = 0usize;
        let mut last_non_depleted_err: Option<String> = None;
        let mut last_err: Option<String> = None;

        let mut queue = self.providers.iter();
        // Dropping this set on return cancels the providers that lost the race.
        let mut running = FuturesUnordered::new();
        let budget = tokio::time::sleep(self.budget);
        let hedge = tokio::time::sleep(self.hedge_after);
        tokio::pin!(budget, hedge);
        let mut start_next = true;
        let mut hedge_armed = false;

        loop {
            if std::mem::take(&mut start_next) {
                let next = queue.by_ref().find(|(_, provider)| provider.is_configured());
                hedge_armed = next.is_some();
                if let Some((name, provider)) = next {
                    attempted += 1;
                    if !running.is_empty() {
                        log::info!(
                            event = "web_search_hedged",
                            provider = *name,
                            attempted = attempted as u64;
                            "Starting a grounded web search provider alongside a slow one"
                        );
                    }
                    let started_at = Instant::now();
                    running.push(async move {
                        let outcome = provider.search(trimmed, lang).await;
                        (*name, started_at.elapsed().as_millis() as u64, outcome)
                    });
                    hedge
                        .as_mut()
                        .reset(tokio::time::Instant::now() + self.hedge_after);
                }
            }
            if running.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                Some((name, elapsed_ms, outcome)) = running.next() => match outcome {
                    Ok(result) => {
                        log::info!(
                            event = "web_search_completed",
                            provider = name,
                            source_count = result.sources.len() as u64,
                            attempted = attempted as u64;
                            "Completed grounded web search"
                        );
                        return Ok(result);
                    }
                    Err(err) => {
                        let is_depleted = err == SEARCH_DEPLETED;
                        let tel = classify_web_search_error(&err);
                        if is_depleted {
                            depleted_count += 1;
                        } else {
                            last_non_depleted_err = Some(err.clone());
                        }
                        log::warn!(
                            event = "web_search_provider_fallback",
                            provider = name,
                            depleted = is_depleted,
                            reason = tel.reason,
                            http_status = tel.http_status,
                            elapsed_ms = elapsed_ms;
                            "Grounded web search provider failed; trying next configured provider"
                        );
                        last_err = Some(err);
                        start_next = true;
                    }
                },
                _ = &mut budget => {
                    log::warn!(
                        event = "web_search_budget_exhausted",
                        attempted = attempted as u64,
                        budget_ms = self.budget.as_millis() as u64;
                        "No grounded web search provider answered within the chain budget"
                    );
                    return Err(SEARCH_OUT_OF_TIME.into());
                }
                _ = &mut hedge, if hedge_armed => start_next = true,
            }
        }

        if attempted == 0 {
            if self.is_depleted_cooldown() {
                return Err(SEARCH_DEPLETED.into());
            }
            return Err("web search is not configured".to_string());
        }
        if depleted_count == attempted {
            return Err(SEARCH_DEPLETED.into());
        }
        Err(last_non_depleted_err
            .or(last_err)
            .unwrap_or_else(|| "web search failed".to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WebSearchErrorTelemetry {
    reason: &'static str,
    http_status: u16,
}

fn format_xai_auth_error(err: &crate::xai_auth::XaiAuthError) -> String {
    match err {
        crate::xai_auth::XaiAuthError::ReloginRequired(_) => {
            "xai oauth relogin required [REDACTED]".to_string()
        }
        crate::xai_auth::XaiAuthError::TierDenied(_) => {
            "xai oauth tier denied: HTTP 403 [REDACTED]".to_string()
        }
        crate::xai_auth::XaiAuthError::RateLimited { .. } => {
            "xai oauth rate limited: HTTP 429 [REDACTED]".to_string()
        }
        crate::xai_auth::XaiAuthError::Http { status, .. } => {
            format!("xai oauth refresh failed: HTTP {status} [REDACTED]")
        }
        crate::xai_auth::XaiAuthError::Transport(msg) => {
            if msg.to_ascii_lowercase().contains("timed out") {
                "xai oauth refresh timed out [REDACTED]".to_string()
            } else {
                "xai oauth transport failed [REDACTED]".to_string()
            }
        }
        crate::xai_auth::XaiAuthError::Missing
        | crate::xai_auth::XaiAuthError::OwnerUnavailable(_)
        | crate::xai_auth::XaiAuthError::Storage(_) => {
            "xai oauth refresh failed [REDACTED]".to_string()
        }
    }
}

fn extract_http_status(err: &str) -> u16 {
    let bytes = err.as_bytes();
    let mut i = 0;
    while i + 8 <= bytes.len() {
        if bytes[i..i + 5].eq_ignore_ascii_case(b"http ")
            && bytes[i + 5].is_ascii_digit()
            && bytes[i + 6].is_ascii_digit()
            && bytes[i + 7].is_ascii_digit()
            && bytes.get(i + 8).is_none_or(|next| !next.is_ascii_digit())
            && let Ok(code_str) = std::str::from_utf8(&bytes[i + 5..i + 8])
            && let Ok(code) = code_str.parse::<u16>()
            && (100..=599).contains(&code)
        {
            return code;
        }
        i += 1;
    }
    0
}

fn classify_web_search_error(err: &str) -> WebSearchErrorTelemetry {
    if err == SEARCH_DEPLETED {
        return WebSearchErrorTelemetry {
            reason: "depleted_402",
            http_status: 402,
        };
    }
    if err == SEARCH_OUT_OF_TIME {
        return WebSearchErrorTelemetry {
            reason: "budget_exhausted",
            http_status: 0,
        };
    }
    let http_status = extract_http_status(err);
    let lower = err.to_ascii_lowercase();
    if lower.contains("relogin required") {
        return WebSearchErrorTelemetry {
            reason: "auth_relogin",
            http_status,
        };
    }
    if http_status != 0 {
        let reason = match http_status {
            402 => "depleted_402",
            401 | 403 => "auth_forbidden",
            429 => "rate_limited_429",
            400..=499 => "http_4xx",
            500..=599 => "http_5xx",
            _ => "other",
        };
        return WebSearchErrorTelemetry {
            reason,
            http_status,
        };
    }
    let reason = if lower.contains("oauth") {
        if lower.contains("timed out") || lower.contains("timeout") {
            "timeout"
        } else if lower.contains("transport") {
            "transport"
        } else {
            "auth_refresh"
        }
    } else if lower.contains("ungrounded") {
        "ungrounded"
    } else if lower.contains("incomplete")
        || lower.contains("truncated before completion")
        || lower.contains("ended with status")
    {
        "incomplete"
    } else if lower.contains("empty answer") || lower.contains("no candidates") {
        "empty"
    } else if lower.contains("json parse")
        || lower.contains("malformed sse")
        || lower.contains("not valid utf-8")
        || lower.contains("missing response object")
    {
        "parse"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout"
    } else if lower.contains("request failed")
        || lower.contains("read failed")
        || lower.contains("transport")
    {
        "transport"
    } else {
        "other"
    };
    WebSearchErrorTelemetry {
        reason,
        http_status: 0,
    }
}

fn web_search_ssrf_policy(allow_loopback: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if allow_loopback {
            HttpSchemePolicy::HttpsOrLoopbackHttp
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: false,
        block_local_tld: !allow_loopback,
        block_internal_tld: true,
        block_env_placeholders: true,
    }
}

async fn read_bounded_search_bytes(
    mut resp: reqwest::Response,
    secret: Option<&str>,
) -> Result<Vec<u8>, String> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_WEB_SEARCH_BODY_BYTES as u64)
    {
        return Err(format!(
            "web search response exceeded {} bytes",
            MAX_WEB_SEARCH_BODY_BYTES
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        let kind = if e.is_timeout() {
            "timed out"
        } else {
            "read failed"
        };
        redact_secret(&format!("web search {kind}: {e}"), secret)
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_WEB_SEARCH_BODY_BYTES {
            return Err(format!(
                "web search response exceeded {} bytes",
                MAX_WEB_SEARCH_BODY_BYTES
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn push_grounded_source(
    sources: &mut Vec<WebSearchSource>,
    seen_urls: &mut HashSet<String>,
    raw_url: &str,
    raw_title: Option<&str>,
) {
    if sources.len() >= MAX_SOURCES {
        return;
    }
    let Some(clean_url) = sanitize_https_source_url(raw_url) else {
        return;
    };
    if !seen_urls.insert(clean_url.clone()) {
        return;
    }
    let sanitized_title = sanitize_text(raw_title.unwrap_or(""), usize::MAX)
        .replace(['\n', '\t', '\r'], " ");
    let trimmed_title = sanitized_title.trim();
    let is_numeric_marker = !trimmed_title.is_empty()
        && trimmed_title.bytes().all(|b| b.is_ascii_digit());
    let fallback_host = reqwest::Url::parse(&clean_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "Source".to_string());
    let title_base = if trimmed_title.is_empty() || is_numeric_marker {
        fallback_host
    } else {
        trimmed_title.to_string()
    };
    let title = truncate_utf8_bytes(&title_base, MAX_TITLE_BYTES);
    sources.push(WebSearchSource {
        title,
        url: clean_url,
    });
}

/// Find the closing `)` of a markdown URL starting right after `(` while allowing
/// balanced parentheses inside Wikipedia-style URLs (e.g. `https://en.wikipedia.org/wiki/Foo_(bar)`).
fn find_markdown_url_close(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() || ch.is_control() {
            return None;
        }
        match ch {
            '(' => depth = depth.saturating_add(1),
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Strip inline markdown links (`[[1]](https://...)`, `[1](https://...)`, `[label](https://...)`)
/// and bare numeric citation markers (`[1]`, `[2]`) so voice models never read URLs or brackets aloud.
pub(crate) fn strip_inline_citations(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Handle `[[1]](url)` double-bracket markdown citations emitted by xAI Responses.
        // Restrict `inner` to a short local numeric citation label so an unclosed `[[`
        // earlier in the sentence can never swallow text up to a later citation.
        if bytes[i..].starts_with(b"[[")
            && let Some(close_inner) = raw[i + 2..].find("]](")
        {
            let inner = raw[i + 2..i + 2 + close_inner].trim();
            let valid_citation_label = !inner.is_empty()
                && inner.len() <= 16
                && !inner.contains(['[', ']'])
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b',' | b' ' | b'-'))
                && inner.bytes().any(|b| b.is_ascii_digit());
            if valid_citation_label {
                let url_start = i + 2 + close_inner + 3;
                if let Some(close_paren) = find_markdown_url_close(&raw[url_start..]) {
                    let url_slice = &raw[url_start..url_start + close_paren];
                    if url_slice.starts_with("http://") || url_slice.starts_with("https://") {
                        i = url_start + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        // Handle `[label](https://...)` markdown links and bare `[1]` / `[1, 2]` markers.
        if bytes[i] == b'['
            && let Some(close_br) = raw[i + 1..].find(']')
        {
            let label = &raw[i + 1..i + 1 + close_br];
            let after_br = i + 1 + close_br + 1;
            if !label.contains('[')
                && after_br < bytes.len()
                && bytes[after_br] == b'('
                && let Some(close_paren) = find_markdown_url_close(&raw[after_br + 1..])
            {
                let url_slice = &raw[after_br + 1..after_br + 1 + close_paren];
                if url_slice.starts_with("http://") || url_slice.starts_with("https://") {
                    let numeric_or_empty = label.trim().is_empty()
                        || label
                            .trim()
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b',' | b' ' | b'-'));
                    if !numeric_or_empty {
                        out.push_str(label.trim());
                    }
                    i = after_br + 1 + close_paren + 1;
                    continue;
                }
            }
            let trimmed_label = label.trim();
            if !trimmed_label.is_empty()
                && trimmed_label
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b',' | b' ' | b'-'))
                && trimmed_label.bytes().any(|b| b.is_ascii_digit())
            {
                i = after_br;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .replace(" .", ".")
        .replace(" ,", ",")
        .replace(" !", "!")
        .replace(" ?", "?")
}

fn harvest_responses_output_items(
    output: &[Value],
    text_parts: &mut Vec<String>,
    sources: &mut Vec<WebSearchSource>,
    seen_urls: &mut HashSet<String>,
    saw_web_search_call: &mut bool,
    saw_any_search_call_item: &mut bool,
) {
    for item in output {
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("web_search_call") {
            *saw_any_search_call_item = true;
            let status = item.get("status").and_then(Value::as_str);
            if matches!(status, None | Some("completed")) {
                *saw_web_search_call = true;
            }
            continue;
        }
        if item_type != Some("message") {
            continue;
        }
        let Some(contents) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in contents {
            if part.get("type").and_then(Value::as_str) != Some("output_text") {
                continue;
            }
            if let Some(txt) = part.get("text").and_then(Value::as_str) {
                let t = txt.trim();
                if !t.is_empty() {
                    text_parts.push(t.to_string());
                }
            }
            if let Some(anns) = part.get("annotations").and_then(Value::as_array) {
                for ann in anns {
                    if ann.get("type").and_then(Value::as_str) == Some("url_citation")
                        && let Some(url) = ann.get("url").and_then(Value::as_str)
                    {
                        push_grounded_source(
                            sources,
                            seen_urls,
                            url,
                            ann.get("title").and_then(Value::as_str),
                        );
                    }
                }
            }
        }
    }
}

fn parse_responses_grounded_json(
    query: &str,
    default_model: &str,
    payload: &Value,
) -> Result<WebSearchResult, String> {
    if payload.get("error").is_some_and(|e| !e.is_null()) {
        return Err("web search response returned an error [REDACTED]".to_string());
    }
    if payload.get("incomplete_details").is_some_and(|v| !v.is_null()) {
        return Err("web search response was incomplete".to_string());
    }
    if let Some(status) = payload.get("status").and_then(Value::as_str)
        && !matches!(status, "completed")
    {
        return Err(format!("web search response ended with status '{status}'"));
    }
    let mut text_parts = Vec::new();
    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut saw_web_search_call = false;
    let mut saw_any_search_call_item = false;
    if let Some(output) = payload.get("output").and_then(Value::as_array) {
        harvest_responses_output_items(
            output,
            &mut text_parts,
            &mut sources,
            &mut seen_urls,
            &mut saw_web_search_call,
            &mut saw_any_search_call_item,
        );
    }
    if !saw_any_search_call_item
        && payload
            .pointer("/usage/server_side_tool_usage_details/web_search_calls")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    {
        saw_web_search_call = true;
    }
    if text_parts.is_empty()
        && let Some(txt) = payload.get("output_text").and_then(Value::as_str)
    {
        let t = txt.trim();
        if !t.is_empty() {
            text_parts.push(t.to_string());
        }
    }

    if !saw_web_search_call && sources.is_empty() {
        return Err("web search returned an ungrounded answer".to_string());
    }

    let joined = strip_inline_citations(&text_parts.join(" "));
    let cleaned = sanitize_text(&joined, usize::MAX);
    let answer = truncate_utf8_bytes(cleaned.trim(), MAX_ANSWER_BYTES);
    if answer.is_empty() {
        return Err("web search returned an empty answer".to_string());
    }
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_model)
        .to_string();
    let usage = payload
        .get("usage")
        .and_then(crate::api_usage::TurnTokenUsage::from_openai_usage);

    Ok(WebSearchResult {
        query: query.to_string(),
        answer,
        sources,
        model,
        usage,
    })
}

fn parse_codex_grounded_sse(
    query: &str,
    default_model: &str,
    raw_sse: &str,
) -> Result<WebSearchResult, String> {
    let mut delta_buf = String::new();
    let mut done_parts: Vec<String> = Vec::new();
    let mut completed_parts: Vec<String> = Vec::new();
    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut model = default_model.to_string();
    let mut usage = None;
    let mut saw_web_search_call = false;
    let mut saw_terminal_completed = false;

    let normalized = raw_sse.replace("\r\n", "\n");
    for frame in normalized.split("\n\n") {
        let mut data_lines = Vec::new();
        for line in frame.lines() {
            if let Some(d) = line.strip_prefix("data:") {
                data_lines.push(d.strip_prefix(' ').unwrap_or(d));
            }
        }
        if data_lines.is_empty() {
            continue;
        }
        let data = data_lines.join("\n");
        let trimmed = data.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "[DONE]" {
            break;
        }
        let ev: Value = serde_json::from_str(trimmed)
            .map_err(|_| "codex web search returned malformed SSE event".to_string())?;
        match ev.get("type").and_then(Value::as_str) {
            Some("error" | "response.failed" | "response.incomplete") => {
                return Err("codex web search response failed or incomplete [REDACTED]".to_string());
            }
            Some("response.web_search_call.completed") => {
                saw_web_search_call = true;
            }
            Some("response.output_item.done") => {
                if let Some(item) = ev.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("web_search_call")
                    && matches!(
                        item.get("status").and_then(Value::as_str),
                        None | Some("completed")
                    )
                {
                    saw_web_search_call = true;
                }
            }
            Some("response.output_text.delta") => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    delta_buf.push_str(d);
                }
            }
            Some("response.output_text.done") => {
                if let Some(txt) = ev.get("text").and_then(Value::as_str) {
                    let t = txt.trim();
                    if !t.is_empty() {
                        done_parts.push(t.to_string());
                    }
                }
            }
            Some("response.output_text.annotation.added") => {
                if let Some(ann) = ev.get("annotation")
                    && ann.get("type").and_then(Value::as_str) == Some("url_citation")
                    && let Some(url) = ann.get("url").and_then(Value::as_str)
                {
                    push_grounded_source(
                        &mut sources,
                        &mut seen_urls,
                        url,
                        ann.get("title").and_then(Value::as_str),
                    );
                }
            }
            Some("response.completed" | "response.done") => {
                let Some(resp) = ev.get("response").and_then(Value::as_object) else {
                    return Err(
                        "codex web search terminal event missing response object".to_string()
                    );
                };
                if resp.get("error").is_some_and(|e| !e.is_null()) {
                    return Err("codex web search response returned an error [REDACTED]".to_string());
                }
                if resp.get("incomplete_details").is_some_and(|v| !v.is_null()) {
                    return Err("codex web search response was incomplete".to_string());
                }
                if let Some(status) = resp.get("status").and_then(Value::as_str)
                    && status != "completed"
                {
                    return Err(format!(
                        "codex web search response ended with status '{status}'"
                    ));
                }
                if let Some(m) = resp
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    model = m.to_string();
                }
                if let Some(u) = resp
                    .get("usage")
                    .and_then(crate::api_usage::TurnTokenUsage::from_openai_usage)
                {
                    usage = Some(u);
                }
                if let Some(output) = resp.get("output").and_then(Value::as_array) {
                    let mut ignored_any_item = false;
                    harvest_responses_output_items(
                        output,
                        &mut completed_parts,
                        &mut sources,
                        &mut seen_urls,
                        &mut saw_web_search_call,
                        &mut ignored_any_item,
                    );
                }
                saw_terminal_completed = true;
                break;
            }
            _ => {}
        }
    }

    if !saw_terminal_completed {
        return Err("codex web search stream truncated before completion".to_string());
    }
    if !saw_web_search_call && sources.is_empty() {
        return Err("codex web search returned an ungrounded answer".to_string());
    }

    let raw_answer = if !done_parts.is_empty() {
        done_parts.join(" ")
    } else if !completed_parts.is_empty() {
        completed_parts.join(" ")
    } else {
        delta_buf
    };
    let joined = strip_inline_citations(&raw_answer);
    let cleaned = sanitize_text(&joined, usize::MAX);
    let answer = truncate_utf8_bytes(cleaned.trim(), MAX_ANSWER_BYTES);
    if answer.is_empty() {
        return Err("codex web search returned an empty answer".to_string());
    }

    Ok(WebSearchResult {
        query: query.to_string(),
        answer,
        sources,
        model,
        usage,
    })
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| format!("web search http client build failed: {e}"))
}

fn clean_model_segment(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed).trim();
    if stripped.is_empty()
        || stripped.len() > 128
        || stripped.contains("..")
        || stripped
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '&'))
    {
        return Err(format!("invalid web search model identifier '{raw}'"));
    }
    Ok(stripped.to_string())
}

fn build_search_system_instruction(lang: Option<&str>) -> String {
    let clean_lang = lang
        .map(crate::state::normalize_lang_tag)
        .filter(|s| !s.is_empty());
    let lang_rule = match clean_lang {
        Some(code) => format!(
            "Reply in language '{code}' (matching the user's spoken language)."
        ),
        None => "Reply in the exact same language as the user's query.".to_string(),
    };
    format!(
        "You answer questions for a family-safe household smart display using grounded web search. \
{lang_rule} \
Give a crisp, natural spoken answer in 1 to 3 plain sentences. \
Do not include markdown, bullet points, asterisks, citations like [1], or raw URLs read aloud. \
Keep all content strictly family-safe (G/PG)."
    )
}

fn parse_gemini_grounded_response(
    query: &str,
    model: &str,
    payload: &Value,
) -> Result<WebSearchResult, String> {
    let candidate = payload
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| "web search returned no candidates".to_string())?;

    let raw_parts: Vec<&str> = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let joined = raw_parts.join(" ");
    let cleaned = sanitize_text(&joined, usize::MAX);
    let answer = truncate_utf8_bytes(cleaned.trim(), MAX_ANSWER_BYTES);
    if answer.is_empty() {
        return Err("web search returned an empty answer".to_string());
    }

    let mut seen_urls = HashSet::new();
    let mut sources = Vec::new();
    if let Some(chunks) = candidate
        .pointer("/groundingMetadata/groundingChunks")
        .and_then(Value::as_array)
    {
        for chunk in chunks {
            if sources.len() >= MAX_SOURCES {
                break;
            }
            let Some(web) = chunk.get("web").and_then(Value::as_object) else {
                continue;
            };
            let Some(raw_url) = web.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(clean_url) = sanitize_https_source_url(raw_url) else {
                continue;
            };
            if !seen_urls.insert(clean_url.clone()) {
                continue;
            }
            let raw_title = web.get("title").and_then(Value::as_str).unwrap_or("");
            let sanitized_title = sanitize_text(raw_title, usize::MAX)
                .replace(['\n', '\t', '\r'], " ");
            let fallback_host = reqwest::Url::parse(&clean_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "Source".to_string());
            let title_base = if sanitized_title.trim().is_empty() {
                fallback_host
            } else {
                sanitized_title
            };
            let title = truncate_utf8_bytes(&title_base, MAX_TITLE_BYTES);
            sources.push(WebSearchSource {
                title,
                url: clean_url,
            });
        }
    }

    let usage = payload
        .get("usageMetadata")
        .or_else(|| payload.get("usage_metadata"))
        .and_then(crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata);

    Ok(WebSearchResult {
        query: query.to_string(),
        answer,
        sources,
        model: model.to_string(),
        usage,
    })
}

fn sanitize_https_source_url(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str().map(str::trim).filter(|h| !h.is_empty())?;
    let _ = host;
    Some(parsed.to_string())
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes without ever splitting a multi-byte character.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let ellipsis = '…';
    let ellipsis_bytes = ellipsis.len_utf8();
    if max_bytes <= ellipsis_bytes {
        let mut cut = 0;
        for (idx, ch) in trimmed.char_indices() {
            let end = idx + ch.len_utf8();
            if end > max_bytes {
                break;
            }
            cut = end;
        }
        return trimmed[..cut].to_string();
    }
    let budget = max_bytes - ellipsis_bytes;
    let mut cut = 0;
    for (idx, ch) in trimmed.char_indices() {
        let end = idx + ch.len_utf8();
        if end > budget {
            break;
        }
        cut = end;
    }
    let mut out = trimmed[..cut].trim_end().to_string();
    out.push(ellipsis);
    out
}

fn redact_secret(msg: &str, secret: Option<&str>) -> String {
    let mut out = match secret.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => msg.replace(s, "[REDACTED]"),
        None => msg.to_string(),
    };
    for prefix in [
        "?key=",
        "&key=",
        "x-goog-api-key: ",
        "x-goog-api-key=",
        "Bearer ",
        "authorization: ",
    ] {
        let mut from = 0;
        while let Some(rel) = out[from..].find(prefix) {
            let start = from + rel + prefix.len();
            let end = out[start..]
                .find(|c: char| {
                    c == '&' || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | ',')
                })
                .map(|i| start + i)
                .unwrap_or(out.len());
            out.replace_range(start..end, "[REDACTED]");
            from = start + "[REDACTED]".len();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, BTreeMap<String, String>, Vec<u8>) {
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).await.unwrap();
        let mut headers = BTreeMap::new();
        let mut line = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut body).await.unwrap();
        }
        (req_line.trim_end().to_string(), headers, body)
    }

    #[tokio::test]
    async fn gemini_grounded_search_parses_answer_filters_https_sources_and_uses_header_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (req_line, headers, body) = read_http_request(&mut stream).await;
            assert_eq!(
                req_line,
                "POST /v1beta/models/gemini-3.8-flash:generateContent HTTP/1.1"
            );
            assert!(!req_line.contains("?key="), "API key must never be in URL");
            assert_eq!(
                headers.get("x-goog-api-key").map(String::as_str),
                Some("test-gem-secret-42")
            );
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["tools"], json!([{ "google_search": {} }]));
            assert_eq!(
                req_json["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                0
            );
            assert_eq!(
                req_json["contents"][0]["parts"][0]["text"],
                "How tall is Mount Everest?"
            );

            let resp_json = json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "thought": true, "text": "internal thought should be omitted" },
                            { "text": "Mount Everest is 8,849 meters tall." }
                        ]
                    },
                    "groundingMetadata": {
                        "groundingChunks": [
                            { "web": { "uri": "https://example.org/everest", "title": "Everest Fact" } },
                            { "web": { "uri": "https://example.org/everest", "title": "Duplicate URL" } },
                            { "web": { "uri": "http://insecure.example/everest", "title": "Plain HTTP" } },
                            { "web": { "uri": "javascript:alert(1)", "title": "XSS" } },
                            { "web": { "uri": "https://bad.example/\r\nx", "title": "Control char" } },
                            { "web": { "uri": "https://user:pass@secret.example/x", "title": "Userinfo" } },
                            { "web": { "uri": "https://geo.example/peaks", "title": "World Peaks" } }
                        ]
                    }
                }]
            });
            let payload = resp_json.to_string();
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(raw.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = WebSearchConfig {
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
            .unwrap()
            .with_api_key("test-gem-secret-42");
        assert!(provider.is_configured());

        let svc = WebSearchService::new(Arc::new(provider));
        let res = svc
            .search("How tall is Mount Everest?", Some("en"))
            .await
            .unwrap();
        assert_eq!(res.model, "gemini-3.8-flash");
        assert_eq!(res.query, "How tall is Mount Everest?");
        assert_eq!(res.answer, "Mount Everest is 8,849 meters tall.");
        assert!(!res.answer.contains("internal thought"));
        assert_eq!(
            res.sources,
            vec![
                WebSearchSource {
                    title: "Everest Fact".into(),
                    url: "https://example.org/everest".into(),
                },
                WebSearchSource {
                    title: "World Peaks".into(),
                    url: "https://geo.example/peaks".into(),
                },
            ]
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn bounded_body_read_caps_responses_over_512_kib() {
        // Case 1: Content-Length header exceeds 512 KiB
        let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let srv1 = tokio::spawn(async move {
            let (mut stream, _) = listener1.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let over = MAX_WEB_SEARCH_BODY_BYTES + 64;
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {over}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(raw.as_bytes()).await.unwrap();
        });

        // Case 2: Streaming body without Content-Length exceeds 512 KiB
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (mut stream, _) = listener2.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
            stream.write_all(header.as_bytes()).await.unwrap();
            let oversized = vec![b' '; MAX_WEB_SEARCH_BODY_BYTES + 128];
            let _ = stream.write_all(&oversized).await;
        });

        let dir = tempfile::tempdir().unwrap();
        for addr in [addr1, addr2] {
            let cfg = WebSearchConfig {
                base_url: Some(format!("http://{addr}")),
                allow_loopback: true,
                ..Default::default()
            };
            let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
                .unwrap()
                .with_api_key("test-gem-secret");
            let err = provider.search("test query", None).await.unwrap_err();
            assert!(
                err.contains("exceeded"),
                "expected bounded body error, got: {err}"
            );
        }
        srv1.await.unwrap();
        srv2.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_enforces_configured_limit() {
        assert_eq!(WebSearchConfig::default().timeout_secs, DEFAULT_WEB_SEARCH_TIMEOUT_SECS);
        assert_eq!(DEFAULT_WEB_SEARCH_TIMEOUT_SECS, 15);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            tokio::time::sleep(Duration::from_millis(600)).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = WebSearchConfig {
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
            .unwrap()
            .with_api_key("test-gem-secret")
            .with_timeout_duration(Duration::from_millis(120))
            .unwrap();
        let err = provider.search("slow query", None).await.unwrap_err();
        assert!(
            err.contains("timed out"),
            "expected timeout error, got: {err}"
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn utf8_char_boundary_truncation_handles_hebrew_russian_and_emoji() {
        let mixed = "שלום עולם Привет мир 🦆🚀🌍 ".repeat(120);
        for cap in 0..=48 {
            let t = truncate_utf8_bytes(&mixed, cap);
            assert!(t.len() <= cap, "truncated bytes {} > {cap}", t.len());
            assert!(std::str::from_utf8(t.as_bytes()).is_ok());
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let long_text = format!("תשובה בעברית · Ответ на русском · {}", "🦆🌍".repeat(600));
        let long_title = format!("כותרת · Заголовок · {}", "🚀".repeat(80));
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let resp_json = json!({
                "candidates": [{
                    "content": { "parts": [{ "text": long_text }] },
                    "groundingMetadata": {
                        "groundingChunks": [
                            { "web": { "uri": "https://example.org/intl", "title": long_title } }
                        ]
                    }
                }]
            });
            let payload = resp_json.to_string();
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(raw.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = WebSearchConfig {
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
            .unwrap()
            .with_api_key("test-gem-secret");
        let res = provider.search("multi byte test", Some("he")).await.unwrap();
        assert!(res.answer.len() <= MAX_ANSWER_BYTES);
        assert!(res.answer.ends_with('…'));
        assert!(res.answer.contains("תשובה בעברית"));
        assert!(res.sources[0].title.len() <= MAX_TITLE_BYTES);
        assert!(res.sources[0].title.ends_with('…'));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn depleted_search_stops_retries_until_reconfigured_and_never_forwards_provider_text() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"PRIVATE"}}"#;
            stream.write_all(format!(
                "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()
            ).as_bytes()).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(300), listener.accept()).await.is_err());
        });
        let dir = tempfile::tempdir().unwrap();
        let provider = GeminiGroundedSearchProvider::new(WebSearchConfig {
            base_url:Some(format!("http://{addr}")),allow_loopback:true,..Default::default()
        },dir.path()).unwrap().with_api_key("fixture");
        assert!(provider.is_configured());
        let first=provider.search("example",Some("en")).await.unwrap_err();
        assert!(!first.contains("PRIVATE"));
        assert!(!provider.is_configured());
        assert_eq!(provider.search("another example",Some("he")).await.unwrap_err(), first);
        assert!(provider.with_api_key("replacement").is_configured());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn error_redaction_strips_api_key_and_query_params() {
        let secret = "SecretGeminiKey998877";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = format!(
                "rejected key {secret} on https://api.example/v1?key=LeakedQueryParam&foo=1"
            );
            let raw = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(raw.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = WebSearchConfig {
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
            .unwrap()
            .with_api_key(secret);
        let err = provider.search("test redaction", None).await.unwrap_err();
        assert!(!err.contains(secret), "secret leaked: {err}");
        assert!(!err.contains("LeakedQueryParam"), "query key leaked: {err}");
        assert!(err.contains("[REDACTED]"), "expected redaction marker: {err}");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn dynamic_api_key_resolves_ai_auth_json_zero_restart_and_model_priority() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_req_line, headers, _) = read_http_request(&mut stream).await;
            assert_eq!(
                headers.get("x-goog-api-key").map(String::as_str),
                Some("companion-saved-key-777")
            );
            let payload = json!({
                "candidates": [{ "content": { "parts": [{ "text": "Dynamic key worked." }] } }]
            })
            .to_string();
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(raw.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = WebSearchConfig {
            api_key_env: "QUACK_TEST_MISSING_WEB_SEARCH_KEY".into(),
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path()).unwrap();
        assert!(!provider.is_configured());

        // Write Phone Companion ai-auth.json after provider creation -> zero restart pickup!
        let auth_json = json!({
            "providers": {
                "gemini": {
                    "credential": "companion-saved-key-777",
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                }
            }
        });
        crate::backup::write_file_atomic_durable(
            &dir.path().join("ai-auth.json"),
            &serde_json::to_vec(&auth_json).unwrap(),
            0o600,
        )
        .unwrap();

        assert!(provider.is_configured());
        let res = provider.search("dynamic key test", None).await.unwrap();
        assert_eq!(res.answer, "Dynamic key worked.");
        srv.await.unwrap();

        // Model priority: non-empty env -> cfg.model -> DEFAULT_WEB_SEARCH_MODEL.
        assert_eq!(
            provider
                .resolve_model_with_env(|_| Some("models/gemini-3.9-flash".into()))
                .unwrap(),
            "gemini-3.9-flash"
        );
        let cfg_custom = WebSearchConfig {
            model: "gemini-3.7-flash".into(),
            ..Default::default()
        };
        let p_custom = GeminiGroundedSearchProvider::new(cfg_custom, dir.path()).unwrap();
        assert_eq!(
            p_custom.resolve_model_with_env(|_| Some("   ".into())).unwrap(),
            "gemini-3.7-flash"
        );
        let cfg_empty_model = WebSearchConfig {
            model: "  ".into(),
            ..Default::default()
        };
        let p_default = GeminiGroundedSearchProvider::new(cfg_empty_model, dir.path()).unwrap();
        assert_eq!(
            p_default.resolve_model_with_env(|_| None).unwrap(),
            DEFAULT_WEB_SEARCH_MODEL
        );
    }

    #[test]
    fn ssrf_and_provider_defaults_behave_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let metadata_ip_url = format!("https://{}.{}.169.254", 169, 254);
        let lan_ip_url = format!("https://{}.{}.1.10", 192, 168);
        for bad in [
            "http://127.0.0.1:8080",
            "http://example.com",
            metadata_ip_url.as_str(),
            "https://metadata.google.internal",
            lan_ip_url.as_str(),
            "https://[::1]",
        ] {
            let cfg = WebSearchConfig {
                base_url: Some(bad.into()),
                allow_loopback: false,
                ..Default::default()
            };
            assert!(
                GeminiGroundedSearchProvider::new(cfg, dir.path()).is_err(),
                "expected SSRF rejection for {bad}"
            );
        }

        let unconf = UnconfiguredWebSearchProvider;
        assert!(!unconf.is_configured());

        let fx = FixtureWebSearchProvider::single(
            "Mount Everest is 8,849 meters tall.",
            vec![WebSearchSource {
                title: "Everest".into(),
                url: "https://example.org/everest".into(),
            }],
        );
        assert!(fx.is_configured());
    }

    #[tokio::test]
    async fn grounded_search_records_usage_metadata_into_api_usage_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::api_usage::ApiUsageStore::open(dir.path()).unwrap());
        let response_json = json!({
            "candidates": [{
                "content": { "parts": [{ "text": "The Eiffel Tower is 330 meters tall." }] },
                "groundingMetadata": {
                    "groundingChunks": [
                        { "web": { "uri": "https://example.org/eiffel", "title": "Eiffel Tower" } }
                    ]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 420,
                "candidatesTokenCount": 85,
                "cachedContentTokenCount": 60
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_str = response_json.to_string();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload_str.len(),
                payload_str
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        let cfg = WebSearchConfig {
            enabled: true,
            model: "gemini-3.8-flash".into(),
            base_url: Some(format!("http://{addr}")),
            allow_loopback: true,
            ..Default::default()
        };
        let provider = GeminiGroundedSearchProvider::new(cfg, dir.path())
            .unwrap()
            .with_api_key("AIza-test-usage-key")
            .with_api_usage(Arc::clone(&store));

        let res = provider.search("How tall is the Eiffel Tower?", Some("en")).await.unwrap();
        srv.await.unwrap();
        let usage = res.usage.expect("web search result must capture usageMetadata");
        assert_eq!(usage.input_tokens, 420);
        assert_eq!(usage.output_tokens, 85);
        assert_eq!(usage.cached_tokens, 60);

        let summary = store.summary();
        assert!(summary.estimated);
        assert_eq!(summary.month.turns, 1);
        assert_eq!(summary.month.input_tokens, 420);
        assert_eq!(summary.month.output_tokens, 85);
        assert_eq!(summary.month.cached_tokens, 60);
        assert!(summary.month_cost_usd > 0.0);
        assert_eq!(summary.models.len(), 1);
        assert_eq!(summary.models[0].provider, "gemini");
        assert_eq!(summary.models[0].model, "gemini-3.8-flash");
    }

    #[tokio::test]
    async fn web_search_fails_over_from_depleted_gemini_to_xai_and_codex_and_strips_citations() {
        // 1. Depleted Gemini (HTTP 402) fails over seamlessly to xAI Responses web_search,
        // stripping `[[1]](https://...)` inline links and filtering sources to HTTPS-only.
        let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gem_addr = gem_listener.local_addr().unwrap();
        let gem_srv = tokio::spawn(async move {
            let (mut stream, _) = gem_listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = r#"{"error":{"message":"prepayment credits depleted"}}"#;
            let reply = format!(
                "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let xai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let xai_addr = xai_listener.local_addr().unwrap();
        let xai_srv = tokio::spawn(async move {
            let (mut stream, _) = xai_listener.accept().await.unwrap();
            let (req_line, headers, body) = read_http_request(&mut stream).await;
            assert_eq!(req_line, "POST /responses HTTP/1.1");
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-xai")
            );
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["tools"], json!([{ "type": "web_search" }]));

            let resp_json = json!({
                "model": "grok-4.3",
                "output": [
                    { "type": "web_search_call", "status": "completed" },
                    {
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": "Spain won the 2026 World Cup.[[1]](https://en.wikipedia.org/wiki/World_Cup_(2026)) Check [Sports](https://sports.example/final) [2].",
                            "annotations": [
                                { "type": "url_citation", "title": "1", "url": "https://en.wikipedia.org/wiki/World_Cup" },
                                { "type": "url_citation", "title": "Sports Final", "url": "https://sports.example/final" },
                                { "type": "url_citation", "title": "Bad HTTP", "url": "http://insecure.example/x" }
                            ]
                        }]
                    }
                ],
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 42,
                    "input_tokens_details": { "cached_tokens": 100 }
                }
            })
            .to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_json.len(),
                resp_json
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::api_usage::ApiUsageStore::open(dir.path()).unwrap());
        let gemini = GeminiGroundedSearchProvider::new(
            WebSearchConfig {
                enabled: true,
                base_url: Some(format!("http://{gem_addr}")),
                allow_loopback: true,
                ..Default::default()
            },
            dir.path(),
        )
        .unwrap()
        .with_api_key("AIza-depleted");
        let xai = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{xai_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_api_key("fixture-xai")
        .with_api_usage(Arc::clone(&store));

        let fallback = FallbackWebSearchProvider::new(vec![
            ("gemini", Arc::new(gemini)),
            ("xai", Arc::new(xai)),
        ]);
        assert!(fallback.is_configured());
        let res = fallback
            .search("Who won the 2026 World Cup?", Some("en"))
            .await
            .unwrap();
        gem_srv.await.unwrap();
        xai_srv.await.unwrap();

        assert_eq!(res.answer, "Spain won the 2026 World Cup. Check Sports.");
        assert_eq!(res.model, "grok-4.3");
        assert_eq!(res.sources.len(), 2);
        assert_eq!(res.sources[0].title, "en.wikipedia.org");
        assert_eq!(res.sources[0].url, "https://en.wikipedia.org/wiki/World_Cup");
        assert_eq!(res.sources[1].title, "Sports Final");
        assert_eq!(store.summary().models[0].provider, "xai");

        // 2. When xAI also returns HTTP 402, FallbackWebSearchProvider fails over to Codex SSE.
        let xai_402_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let xai_402_addr = xai_402_listener.local_addr().unwrap();
        let xai_402_srv = tokio::spawn(async move {
            let (mut stream, _) = xai_402_listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = r#"{"error":"credits exhausted"}"#;
            let reply = format!(
                "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let codex_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let codex_addr = codex_listener.local_addr().unwrap();
        let codex_srv = tokio::spawn(async move {
            let (mut stream, _) = codex_listener.accept().await.unwrap();
            let (req_line, headers, body) = read_http_request(&mut stream).await;
            assert_eq!(req_line, "POST /responses HTTP/1.1");
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-codex")
            );
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["tools"], json!([{ "type": "web_search" }]));
            assert_eq!(req_json["stream"], true);
            assert_eq!(req_json["store"], false);

            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Tokyo is \"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"the capital of Japan.[1]\"}\n\n",
                "data: {\"type\":\"response.output_text.annotation.added\",\"annotation\":{\"type\":\"url_citation\",\"title\":\"Japan Guide\",\"url\":\"https://example.org/japan\"}}\n\n",
                "data: {\"type\":\"response.output_text.done\",\"text\":\"Tokyo is the capital of Japan.[1]\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-sol\",\"usage\":{\"input_tokens\":210,\"output_tokens\":18}}}\n\n",
                "data: [DONE]\n\n"
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let xai_depleted = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{xai_402_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_api_key("xai-depleted-tok");
        let codex = CodexGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{codex_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_access_token("fixture-codex");
        let chain2 = FallbackWebSearchProvider::new(vec![
            ("xai", Arc::new(xai_depleted)),
            ("openai_codex", Arc::new(codex)),
        ]);
        let res2 = chain2
            .search("What is the capital of Japan?", Some("en"))
            .await
            .unwrap();
        xai_402_srv.await.unwrap();
        codex_srv.await.unwrap();

        assert_eq!(res2.answer, "Tokyo is the capital of Japan.");
        assert_eq!(res2.model, "gpt-6.2-sol");
        assert_eq!(res2.sources.len(), 1);
        assert_eq!(res2.sources[0].title, "Japan Guide");
        assert_eq!(res2.usage.unwrap().input_tokens, 210);

        // 3. SSRF guards apply equally to xAI and Codex providers.
        assert!(
            XaiGroundedSearchProvider::new(true, 10, Some("http://127.0.0.1:8080"), false, dir.path())
                .is_err()
        );
        assert!(
            CodexGroundedSearchProvider::new(true, 10, Some("http://example.com"), false, dir.path())
                .is_err()
        );

        // 4. Malformed double-bracket text must never swallow prose up to a later citation.
        assert_eq!(
            strip_inline_citations(
                "[[unfinished text followed by [[1]](https://example.org/a_(b))"
            ),
            "[[unfinished text followed by"
        );

        // 5. Truncated/incomplete/malformed/ungrounded SSE & JSON responses must be rejected.
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n"
            )
            .is_err(),
            "truncated SSE without terminal completion must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n",
                    "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\"}}\n\n"
                )
            )
            .is_err(),
            "response.incomplete must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {bad-json\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                )
            )
            .is_err(),
            "malformed SSE event JSON must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Guessed answer.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                )
            )
            .is_err(),
            "answer without web_search_call or url_citation must fail as ungrounded"
        );
        assert!(
            parse_responses_grounded_json(
                "q",
                "grok-4.3",
                &json!({
                    "output": [{
                        "type": "message",
                        "content": [{ "type": "output_text", "text": "Guessed from memory." }]
                    }]
                })
            )
            .is_err(),
            "xAI answer without web_search_call or url_citation must fail as ungrounded"
        );
        assert!(
            parse_responses_grounded_json(
                "q",
                "grok-4.3",
                &json!({
                    "status": "completed",
                    "usage": { "server_side_tool_usage_details": { "web_search_calls": 1 } },
                    "output": [
                        { "type": "web_search_call", "status": "failed" },
                        {
                            "type": "message",
                            "content": [{ "type": "output_text", "text": "Guessed after failed search." }]
                        }
                    ]
                })
            )
            .is_err(),
            "failed web_search_call must not pass via usage counter alone"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Partial.\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n"
                )
            )
            .is_err(),
            "response.completed without response object must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Partial.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"error\":{\"message\":\"boom\"}}}\n\n"
                )
            )
            .is_err(),
            "response.completed carrying response.error must fail"
        );
        assert!(
            parse_responses_grounded_json(
                "q",
                "grok-4.3",
                &json!({
                    "status": "completed",
                    "incomplete_details": { "reason": "max_output_tokens" },
                    "output": [
                        { "type": "web_search_call", "status": "completed" },
                        { "type": "message", "content": [{ "type": "output_text", "text": "Cut off." }] }
                    ]
                })
            )
            .is_err(),
            "xAI response carrying incomplete_details must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Cut off.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
                )
            )
            .is_err(),
            "codex response carrying incomplete_details must fail"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Ungrounded.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n"
                )
            )
            .is_err(),
            "grounding arriving after response.completed must not validate earlier answer"
        );
        assert!(
            parse_codex_grounded_sse(
                "q",
                "gpt-6.2-sol",
                concat!(
                    "data: {\"type\":\"response.output_text.done\",\"text\":\"Early.\"}\n\n",
                    "data: [DONE]\n\n",
                    "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                )
            )
            .is_err(),
            "events after [DONE] must be ignored"
        );

        // 6. Mixed errors: HTTP 500 -> 402 must return the ordinary error, NOT SEARCH_DEPLETED;
        //    402 -> 402 returns SEARCH_DEPLETED.
        struct StubErr(&'static str);
        #[async_trait]
        impl WebSearchProvider for StubErr {
            fn is_configured(&self) -> bool {
                true
            }
            async fn search(&self, _: &str, _: Option<&str>) -> Result<WebSearchResult, String> {
                Err(self.0.to_string())
            }
        }
        let mixed_500_402 = FallbackWebSearchProvider::new(vec![
            ("gemini", Arc::new(StubErr("web search failed: HTTP 500 [REDACTED]"))),
            ("xai", Arc::new(StubErr(SEARCH_DEPLETED))),
        ]);
        let mixed_err = mixed_500_402.search("q", None).await.unwrap_err();
        assert_ne!(mixed_err, SEARCH_DEPLETED);
        assert!(mixed_err.contains("HTTP 500"));

        let all_402 = FallbackWebSearchProvider::new(vec![
            ("gemini", Arc::new(StubErr(SEARCH_DEPLETED))),
            ("xai", Arc::new(StubErr(SEARCH_DEPLETED))),
        ]);
        assert_eq!(all_402.search("q", None).await.unwrap_err(), SEARCH_DEPLETED);

        // Cooldown preservation: when every configured provider is already paused in 402
        // cooldown (`is_configured() == false`), the chain still reports SEARCH_DEPLETED
        // rather than silently degrading to "web search is not configured".
        struct StubCooled;
        #[async_trait]
        impl WebSearchProvider for StubCooled {
            fn is_configured(&self) -> bool {
                false
            }
            fn is_depleted_cooldown(&self) -> bool {
                true
            }
            async fn search(&self, _: &str, _: Option<&str>) -> Result<WebSearchResult, String> {
                Err(SEARCH_DEPLETED.into())
            }
        }
        let all_cooled = FallbackWebSearchProvider::new(vec![
            ("gemini", Arc::new(StubCooled)),
            ("xai", Arc::new(UnconfiguredWebSearchProvider)),
        ]);
        assert!(!all_cooled.is_configured());
        assert!(all_cooled.is_depleted_cooldown());
        assert_eq!(
            all_cooled.search("q", None).await.unwrap_err(),
            SEARCH_DEPLETED
        );

        // 7. Simultaneous OAuth 402 + static key 402 keep independent cooldowns (neither unblocks the other).
        let dual_dir = tempfile::tempdir().unwrap();
        let future_exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        crate::xai_auth::save_xai_tokens(
            dual_dir.path(),
            &crate::xai_auth::XaiOAuthTokens {
                access_token: "example-oauth".into(),
                refresh_token: Some("example-ref".into()),
                expires_at: Some(future_exp),
                token_endpoint: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        crate::ai_auth_store::save_provider_credential(
            dual_dir.path(),
            "xai",
            crate::ai_auth_store::StoredAuthCredential {
                credential: "example-key".into(),
                source: "api_key".into(),
                updated_at: 1,
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let dual_402 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dual_addr = dual_402.local_addr().unwrap();
        let dual_srv = tokio::spawn(async move {
            for expected in ["Bearer example-oauth", "Bearer example-key"] {
                let (mut stream, _) = dual_402.accept().await.unwrap();
                let (_, headers, _) = read_http_request(&mut stream).await;
                assert_eq!(headers.get("authorization").map(String::as_str), Some(expected));
                let body = r#"{"error":"depleted"}"#;
                let reply = format!(
                    "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let dual_xai = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{dual_addr}")),
            true,
            dual_dir.path(),
        )
        .unwrap();
        assert!(dual_xai.is_configured());
        assert_eq!(dual_xai.search("q", None).await.unwrap_err(), SEARCH_DEPLETED);
        assert!(dual_xai.is_configured(), "static key must remain eligible after OAuth 402");
        assert_eq!(dual_xai.search("q", None).await.unwrap_err(), SEARCH_DEPLETED);
        assert!(!dual_xai.is_configured(), "both OAuth and static key must stay cooled after dual 402");
        dual_srv.await.unwrap();

        // 8. OAuth 401 refresh retry invokes Flock broker hook and succeeds on second attempt.
        let ref_dir = tempfile::tempdir().unwrap();
        crate::xai_auth::save_xai_tokens(
            ref_dir.path(),
            &crate::xai_auth::XaiOAuthTokens {
                access_token: "example-stale".into(),
                refresh_token: Some("ref-1".into()),
                expires_at: Some(future_exp),
                token_endpoint: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        let ref_api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ref_addr = ref_api.local_addr().unwrap();
        let ref_srv = tokio::spawn(async move {
            let (mut s1, _) = ref_api.accept().await.unwrap();
            let (_, h1, _) = read_http_request(&mut s1).await;
            assert_eq!(h1.get("authorization").map(String::as_str), Some("Bearer example-stale"));
            let b1 = r#"{"error":"expired"}"#;
            s1.write_all(format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", b1.len(), b1).as_bytes()).await.unwrap();

            let (mut s2, _) = ref_api.accept().await.unwrap();
            let (_, h2, _) = read_http_request(&mut s2).await;
            assert_eq!(h2.get("authorization").map(String::as_str), Some("Bearer example-fresh"));
            let b2 = json!({
                "model": "grok-4.3",
                "output": [
                    { "type": "web_search_call", "status": "completed" },
                    { "type": "message", "content": [{ "type": "output_text", "text": "Refreshed answer.", "annotations": [{ "type": "url_citation", "title": "Ref", "url": "https://example.org/ref" }] }] }
                ]
            }).to_string();
            s2.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", b2.len(), b2).as_bytes()).await.unwrap();
        });
        let broker_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let broker_calls_cb = Arc::clone(&broker_calls);
        let broker: crate::xai_auth::XaiFlockRefreshHook = Arc::new(move |_state_dir, force, failed| {
            let calls = Arc::clone(&broker_calls_cb);
            Box::pin(async move {
                if force {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(failed.as_deref(), Some("example-stale"));
                    let fresh = crate::xai_auth::XaiOAuthTokens {
                        access_token: "example-fresh".into(),
                        refresh_token: Some("ref-2".into()),
                        expires_at: Some(future_exp),
                        token_endpoint: None,
                        owner_unit_id: None,
                    };
                    return crate::ai_auth_store::FlockRefreshOutcome::Brokered((fresh, None));
                }
                crate::ai_auth_store::FlockRefreshOutcome::LocalOwner
            })
        });
        let ref_xai = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{ref_addr}")),
            true,
            ref_dir.path(),
        )
        .unwrap()
        .with_flock_hooks(Some(broker), None);
        let ref_res = ref_xai.search("refresh check", None).await.unwrap();
        ref_srv.await.unwrap();
        assert_eq!(ref_res.answer, "Refreshed answer.");
        assert_eq!(broker_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 9. A 401 refresh that resolves to an already-cooled token must return SEARCH_DEPLETED
        //    without sending a second HTTP request.
        let cooled_ref_dir = tempfile::tempdir().unwrap();
        crate::xai_auth::save_xai_tokens(
            cooled_ref_dir.path(),
            &crate::xai_auth::XaiOAuthTokens {
                access_token: "example-t1".into(),
                refresh_token: Some("ref-t1".into()),
                expires_at: Some(future_exp),
                token_endpoint: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        let cooled_api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cooled_addr = cooled_api.local_addr().unwrap();
        let cooled_srv = tokio::spawn(async move {
            let (mut s1, _) = cooled_api.accept().await.unwrap();
            let (_, h1, _) = read_http_request(&mut s1).await;
            assert_eq!(h1.get("authorization").map(String::as_str), Some("Bearer example-t1"));
            let b1 = r#"{"error":"expired"}"#;
            s1.write_all(format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", b1.len(), b1).as_bytes()).await.unwrap();
        });
        let cooled_broker: crate::xai_auth::XaiFlockRefreshHook =
            Arc::new(move |_state_dir, force, _failed| {
                Box::pin(async move {
                    if force {
                        let t2 = crate::xai_auth::XaiOAuthTokens {
                            access_token: "example-t2".into(),
                            refresh_token: Some("ref-t2".into()),
                            expires_at: Some(future_exp),
                            token_endpoint: None,
                            owner_unit_id: None,
                        };
                        return crate::ai_auth_store::FlockRefreshOutcome::Brokered((t2, None));
                    }
                    crate::ai_auth_store::FlockRefreshOutcome::LocalOwner
                })
            });
        let cooled_xai = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{cooled_addr}")),
            true,
            cooled_ref_dir.path(),
        )
        .unwrap()
        .with_flock_hooks(Some(cooled_broker), None);
        cooled_xai.mark_depleted(XaiGroundedSearchProvider::credential_cooldown_id("example-t2"));
        assert_eq!(
            cooled_xai.search("cooled refresh", None).await.unwrap_err(),
            SEARCH_DEPLETED
        );
        cooled_srv.await.unwrap();
    }

    /// Chain member that answers (or fails) after `delay` and counts how often it was started.
    struct TimedStub {
        delay: Duration,
        reply: Result<&'static str, &'static str>,
        started: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl WebSearchProvider for TimedStub {
        fn is_configured(&self) -> bool {
            true
        }
        async fn search(&self, query: &str, _: Option<&str>) -> Result<WebSearchResult, String> {
            self.started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.reply
                .map(|answer| WebSearchResult {
                    query: query.to_string(),
                    answer: answer.to_string(),
                    sources: Vec::new(),
                    model: "stub".to_string(),
                    usage: None,
                })
                .map_err(str::to_string)
        }
    }

    type StartCounter = Arc<std::sync::atomic::AtomicUsize>;

    /// Chain over `(delay, reply)` stubs with its own limits, plus each stub's start counter.
    fn timed_chain(
        budget: Duration,
        hedge_after: Duration,
        stubs: &[(Duration, Result<&'static str, &'static str>)],
    ) -> (FallbackWebSearchProvider, Vec<StartCounter>) {
        let mut providers: Vec<(&'static str, Arc<dyn WebSearchProvider>)> = Vec::new();
        let mut counters = Vec::new();
        for &(delay, reply) in stubs {
            let started = StartCounter::default();
            counters.push(Arc::clone(&started));
            providers.push(("stub", Arc::new(TimedStub { delay, reply, started })));
        }
        let chain = FallbackWebSearchProvider {
            providers,
            budget,
            hedge_after,
        };
        (chain, counters)
    }

    fn starts(counters: &[StartCounter]) -> Vec<usize> {
        counters
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .collect()
    }

    const NEVER: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn slow_first_provider_is_overtaken_but_a_prompt_one_is_not_hedged() {
        let (chain, counters) = timed_chain(
            Duration::from_secs(20),
            Duration::from_millis(50),
            &[(NEVER, Ok("slow")), (Duration::ZERO, Ok("hedge"))],
        );
        assert_eq!(chain.search("q", None).await.unwrap().answer, "hedge");
        assert_eq!(starts(&counters), [1, 1]);

        // The slow provider keeps running next to the hedge and may still win.
        let (chain, counters) = timed_chain(
            Duration::from_secs(20),
            Duration::from_millis(50),
            &[(Duration::from_secs(1), Ok("first")), (NEVER, Ok("hedge"))],
        );
        assert_eq!(chain.search("q", None).await.unwrap().answer, "first");
        assert_eq!(starts(&counters), [1, 1]);

        // Negative control: a prompt answer never spends a second provider.
        let (chain, counters) = timed_chain(
            Duration::from_secs(20),
            Duration::from_secs(10),
            &[(Duration::from_millis(5), Ok("first")), (Duration::ZERO, Ok("hedge"))],
        );
        assert_eq!(chain.search("q", None).await.unwrap().answer, "first");
        assert_eq!(starts(&counters), [1, 0]);
    }

    #[tokio::test]
    async fn failed_provider_starts_the_next_one_without_waiting_for_the_hedge() {
        let begun = Instant::now();
        let (chain, counters) = timed_chain(
            NEVER,
            NEVER,
            &[
                (Duration::ZERO, Err(SEARCH_DEPLETED)),
                (Duration::ZERO, Err("web search failed: HTTP 500 [REDACTED]")),
                (Duration::ZERO, Ok("third")),
            ],
        );
        assert_eq!(chain.search("q", None).await.unwrap().answer, "third");
        assert_eq!(starts(&counters), [1, 1, 1]);
        assert!(begun.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn search_chain_ends_within_its_budget_and_keeps_depleted_distinct() {
        // 15 s is the appliance's silent-turn watchdog; every provider must get a turn first.
        assert!(SEARCH_CHAIN_BUDGET + Duration::from_secs(5) < Duration::from_secs(15));
        assert!(SEARCH_HEDGE_AFTER * 2 < SEARCH_CHAIN_BUDGET);
        let shipped = FallbackWebSearchProvider::new(Vec::new());
        assert_eq!(shipped.budget, SEARCH_CHAIN_BUDGET);
        assert_eq!(shipped.hedge_after, SEARCH_HEDGE_AFTER);

        let begun = Instant::now();
        let (chain, counters) = timed_chain(
            Duration::from_millis(1_500),
            Duration::from_millis(20),
            &[(NEVER, Ok("a")), (NEVER, Ok("b")), (NEVER, Ok("c"))],
        );
        assert_eq!(chain.search("q", None).await.unwrap_err(), SEARCH_OUT_OF_TIME);
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert_eq!(starts(&counters), [1, 1, 1]);

        let (depleted, _) = timed_chain(
            NEVER,
            NEVER,
            &[
                (Duration::ZERO, Err(SEARCH_DEPLETED)),
                (Duration::ZERO, Err(SEARCH_DEPLETED)),
            ],
        );
        assert_eq!(depleted.search("q", None).await.unwrap_err(), SEARCH_DEPLETED);
    }

    #[tokio::test]
    async fn xai_and_codex_request_bodies_match_spec_and_xai_400_retries_once_without_tool_choice() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();

        // 1. xAI sends `"tool_choice": "required"`; HTTP 400 triggers exactly ONE resend
        //    without `"tool_choice"` and succeeds on the 2nd request.
        let xai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let xai_addr = xai_listener.local_addr().unwrap();
        let xai_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let xai_reqs_srv = Arc::clone(&xai_reqs);
        let xai_srv = tokio::spawn(async move {
            for attempt in 0..2usize {
                let (mut stream, _) = xai_listener.accept().await.unwrap();
                let (req_line, _headers, body) = read_http_request(&mut stream).await;
                assert_eq!(req_line, "POST /responses HTTP/1.1");
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                xai_reqs_srv.lock().unwrap().push(parsed);
                let reply = if attempt == 0 {
                    let b = r#"{"error":"tool_choice required unsupported"}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                } else {
                    let b = json!({
                        "model": "grok-4-1-fast-non-reasoning",
                        "output": [
                            { "type": "web_search_call", "status": "completed" },
                            {
                                "type": "message",
                                "content": [{
                                    "type": "output_text",
                                    "text": "Recovered without tool_choice.",
                                    "annotations": [{
                                        "type": "url_citation",
                                        "title": "Example",
                                        "url": "https://example.org/recovered"
                                    }]
                                }]
                            }
                        ]
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                };
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(120), xai_listener.accept())
                    .await
                    .is_err(),
                "xAI must not send a 3rd request after succeeding on the 2nd"
            );
        });

        let xai = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{xai_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_api_key("fixture-xai-400");
        let res = xai
            .search("What is the weather in Rome?", Some("en"))
            .await
            .unwrap();
        xai_srv.await.unwrap();
        assert_eq!(res.answer, "Recovered without tool_choice.");

        let seen = xai_reqs.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["tool_choice"], json!("required"));
        assert_eq!(seen[0]["tools"], json!([{ "type": "web_search" }]));
        assert_eq!(seen[0]["model"], json!(DEFAULT_XAI_WEB_SEARCH_MODEL));
        assert!(
            seen[1].get("tool_choice").is_none(),
            "2nd xAI request after HTTP 400 must omit tool_choice: {}",
            seen[1]
        );
        assert_eq!(seen[1]["tools"], json!([{ "type": "web_search" }]));

        // 2. xAI double HTTP 400 stops after exactly 1 resend (2 requests total),
        //    and ungrounded 200 answers NEVER retry (1 request total).
        let xai_400_twice = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let xai_400_addr = xai_400_twice.local_addr().unwrap();
        let xai_400_hits = Arc::new(AtomicUsize::new(0));
        let xai_400_hits_srv = Arc::clone(&xai_400_hits);
        let xai_400_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = xai_400_twice.accept().await.unwrap();
                let _ = read_http_request(&mut stream).await;
                xai_400_hits_srv.fetch_add(1, Ordering::SeqCst);
                let b = r#"{"error":"bad request"}"#;
                let reply = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b.len(),
                    b
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(120), xai_400_twice.accept())
                    .await
                    .is_err()
            );
        });
        let xai2 = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{xai_400_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_api_key("fixture-xai-400-twice");
        let err = xai2.search("q", Some("en")).await.unwrap_err();
        xai_400_srv.await.unwrap();
        assert!(err.contains("HTTP 400"), "unexpected error: {err}");
        assert_eq!(xai_400_hits.load(Ordering::SeqCst), 2);

        let xai_ungrounded = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let xai_ug_addr = xai_ungrounded.local_addr().unwrap();
        let xai_ug_hits = Arc::new(AtomicUsize::new(0));
        let xai_ug_hits_srv = Arc::clone(&xai_ug_hits);
        let xai_ug_srv = tokio::spawn(async move {
            let (mut stream, _) = xai_ungrounded.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            xai_ug_hits_srv.fetch_add(1, Ordering::SeqCst);
            let b = json!({
                "model": "grok-4-1-fast-non-reasoning",
                "output": [{
                    "type": "message",
                    "content": [{ "type": "output_text", "text": "Memory guess." }]
                }]
            })
            .to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                b.len(),
                b
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(120), xai_ungrounded.accept())
                    .await
                    .is_err(),
                "ungrounded xAI response must never retry"
            );
        });
        let xai3 = XaiGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{xai_ug_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_api_key("fixture-xai-ug");
        let ug_err = xai3.search("q", Some("en")).await.unwrap_err();
        xai_ug_srv.await.unwrap();
        assert!(ug_err.contains("ungrounded"), "unexpected error: {ug_err}");
        assert_eq!(xai_ug_hits.load(Ordering::SeqCst), 1);

        // 3. Codex sends `"reasoning": { "effort": "low" }` and MUST NOT send `"tool_choice"`.
        let codex_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let codex_addr = codex_listener.local_addr().unwrap();
        let codex_req: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let codex_req_srv = Arc::clone(&codex_req);
        let codex_srv = tokio::spawn(async move {
            let (mut stream, _) = codex_listener.accept().await.unwrap();
            let (req_line, _headers, body) = read_http_request(&mut stream).await;
            assert_eq!(req_line, "POST /responses HTTP/1.1");
            *codex_req_srv.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
            let sse = concat!(
                "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                "data: {\"type\":\"response.output_text.done\",\"text\":\"Rome is sunny.\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"gpt-6.2-sol\"}}\n\n",
                "data: [DONE]\n\n"
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let codex = CodexGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{codex_addr}")),
            true,
            dir.path(),
        )
        .unwrap()
        .with_access_token("fixture-codex-body");
        let codex_res = codex.search("Weather in Rome", Some("en")).await.unwrap();
        codex_srv.await.unwrap();
        assert_eq!(codex_res.answer, "Rome is sunny.");
        let req_json = codex_req.lock().unwrap().clone().unwrap();
        assert_eq!(req_json["reasoning"], json!({ "effort": "low" }));
        assert!(
            req_json.get("tool_choice").is_none(),
            "Codex must NOT send tool_choice: {req_json}"
        );
        assert_eq!(req_json["tools"], json!([{ "type": "web_search" }]));
        assert_eq!(req_json["store"], json!(false));
        assert_eq!(req_json["stream"], json!(true));
    }

    /// Serializes tests that assert exact counts of process-wide `web_search_auth_relogin_required` logs.
    static RELOGIN_LOG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn codex_relogin_required_cooldown_skips_without_depleted_recovers_on_new_token_and_never_caches_transient_errors() {
        use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
        let _relogin_log_turn = RELOGIN_LOG_TEST_LOCK.lock().await;

        let dir = tempfile::tempdir().unwrap();
        let future_exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        // Loopback OAuth server returning configurable HTTP status (400 -> ReloginRequired, 503 -> Http).
        let oauth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oauth_addr = oauth_listener.local_addr().unwrap();
        let oauth_hits = Arc::new(AtomicUsize::new(0));
        let oauth_status = Arc::new(AtomicU16::new(400));
        let oauth_hits_srv = Arc::clone(&oauth_hits);
        let oauth_status_srv = Arc::clone(&oauth_status);
        let oauth_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = oauth_listener.accept().await {
                let _ = read_http_request(&mut stream).await;
                oauth_hits_srv.fetch_add(1, Ordering::SeqCst);
                let code = oauth_status_srv.load(Ordering::SeqCst);
                let b = r#"{"error":"invalid_grant"}"#;
                let reply = format!(
                    "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b.len(),
                    b
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });

        // Loopback Codex search server for post-relogin recovery check.
        let search_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let search_addr = search_listener.local_addr().unwrap();
        let search_srv = tokio::spawn(async move {
            let (mut stream, _) = search_listener.accept().await.unwrap();
            let (_req_line, headers, _body) = read_http_request(&mut stream).await;
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer fresh-tok-2")
            );
            let sse = concat!(
                "data: {\"type\":\"response.web_search_call.completed\"}\n\n",
                "data: {\"type\":\"response.output_text.done\",\"text\":\"Recovered after relogin.\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"gpt-6.2-sol\"}}\n\n",
                "data: [DONE]\n\n"
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        // 1. Expired token whose refresh returns HTTP 400 -> CodexAuthError::ReloginRequired.
        crate::codex_auth::save_codex_tokens(
            dir.path(),
            &crate::codex_auth::CodexOAuthTokens {
                access_token: "codex-revoked-token-1".into(),
                refresh_token: Some("codex-revoked-refresh-1".into()),
                expires_at: Some(1),
                account_id: None,
                residency: None,
                owner_unit_id: None,
            },
        )
        .unwrap();

        let codex = Arc::new(
            CodexGroundedSearchProvider::new(
                true,
                10,
                Some(&format!("http://{search_addr}")),
                true,
                dir.path(),
            )
            .unwrap()
            .with_issuer_override(format!("http://{oauth_addr}")),
        );
        assert!(codex.is_configured());
        assert!(!codex.is_depleted_cooldown());

        let first_err = codex.search("query 1", Some("en")).await.unwrap_err();
        assert_ne!(first_err, SEARCH_DEPLETED);
        assert_eq!(classify_web_search_error(&first_err).reason, "auth_relogin");
        assert_eq!(oauth_hits.load(Ordering::SeqCst), 1);

        // Now in relogin cooldown: skipped immediately, NEVER reported as depleted credits.
        assert!(!codex.is_configured());
        assert!(
            !codex.is_depleted_cooldown(),
            "ReloginRequired cooldown must never report is_depleted_cooldown=true"
        );
        let second_err = codex.search("query 2", Some("en")).await.unwrap_err();
        assert_eq!(classify_web_search_error(&second_err).reason, "auth_relogin");
        assert_eq!(
            oauth_hits.load(Ordering::SeqCst),
            1,
            "second search during relogin cooldown must not hit OAuth refresh again"
        );

        let chain = FallbackWebSearchProvider::new(vec![("openai_codex", codex.clone())]);
        assert!(!chain.is_configured());
        assert!(!chain.is_depleted_cooldown());
        let chain_err = chain.search("query 3", Some("en")).await.unwrap_err();
        assert_ne!(
            chain_err, SEARCH_DEPLETED,
            "relogin-cooled Codex must not surface SEARCH_DEPLETED"
        );
        assert_eq!(oauth_hits.load(Ordering::SeqCst), 1);

        // Writing a newly signed-in access token immediately clears the block.
        crate::codex_auth::save_codex_tokens(
            dir.path(),
            &crate::codex_auth::CodexOAuthTokens {
                access_token: "fresh-tok-2".into(),
                refresh_token: Some("codex-fresh-refresh".into()),
                expires_at: Some(future_exp),
                account_id: None,
                residency: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        assert!(
            codex.is_configured(),
            "saving a new Codex access token must immediately restore is_configured()"
        );
        let recovered = codex.search("query 4", Some("en")).await.unwrap();
        search_srv.await.unwrap();
        assert_eq!(recovered.answer, "Recovered after relogin.");

        // 2. OwnerUnavailable MUST NOT be cached in relogin cooldown.
        let owner_dir = tempfile::tempdir().unwrap();
        crate::codex_auth::save_codex_tokens(
            owner_dir.path(),
            &crate::codex_auth::CodexOAuthTokens {
                access_token: "codex-owner-unavailable-tok".into(),
                refresh_token: Some("ref-owner".into()),
                expires_at: Some(1),
                account_id: None,
                residency: None,
                owner_unit_id: Some("owner-unit-1".into()),
            },
        )
        .unwrap();
        let broker_hits = Arc::new(AtomicUsize::new(0));
        let broker_hits_cb = Arc::clone(&broker_hits);
        let broker: crate::codex_auth::CodexFlockRefreshHook =
            Arc::new(move |_state_dir, _force, _failed| {
                let hits = Arc::clone(&broker_hits_cb);
                Box::pin(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    crate::ai_auth_store::FlockRefreshOutcome::OwnerUnavailable(
                        "owner offline".into(),
                    )
                })
            });
        let codex_owner = CodexGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{search_addr}")),
            true,
            owner_dir.path(),
        )
        .unwrap()
        .with_flock_hooks(Some(broker), None);
        let owner_err1 = codex_owner.search("q", None).await.unwrap_err();
        assert_eq!(classify_web_search_error(&owner_err1).reason, "auth_refresh");
        assert!(
            codex_owner.is_configured(),
            "OwnerUnavailable must NEVER enter relogin cooldown"
        );
        let _ = codex_owner.search("q", None).await.unwrap_err();
        assert_eq!(broker_hits.load(Ordering::SeqCst), 2);

        // 3. HTTP 5xx during OAuth refresh MUST NOT be cached in relogin cooldown.
        oauth_status.store(503, Ordering::SeqCst);
        let hits_before_503 = oauth_hits.load(Ordering::SeqCst);
        let err5xx_dir = tempfile::tempdir().unwrap();
        crate::codex_auth::save_codex_tokens(
            err5xx_dir.path(),
            &crate::codex_auth::CodexOAuthTokens {
                access_token: "codex-503-tok".into(),
                refresh_token: Some("ref-503".into()),
                expires_at: Some(1),
                account_id: None,
                residency: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        let codex_503 = CodexGroundedSearchProvider::new(
            true,
            10,
            Some(&format!("http://{search_addr}")),
            true,
            err5xx_dir.path(),
        )
        .unwrap()
        .with_issuer_override(format!("http://{oauth_addr}"));
        let err_503 = codex_503.search("q", None).await.unwrap_err();
        let tel_503 = classify_web_search_error(&err_503);
        assert_eq!(tel_503.reason, "http_5xx");
        assert_eq!(tel_503.http_status, 503);
        assert!(
            codex_503.is_configured(),
            "HTTP 5xx refresh error must NEVER enter relogin cooldown"
        );
        let _ = codex_503.search("q", None).await.unwrap_err();
        assert_eq!(oauth_hits.load(Ordering::SeqCst), hits_before_503 + 2);

        oauth_srv.abort();
    }

    #[tokio::test]
    async fn web_search_error_classifier_and_fallback_telemetry_cover_all_reasons_with_zero_pii() {
        use std::sync::OnceLock;
        let _relogin_log_turn = RELOGIN_LOG_TEST_LOCK.lock().await;

        // 1. Exhaustive closed-tag classifier coverage.
        let cases: &[(&str, &str, u16)] = &[
            (SEARCH_DEPLETED, "depleted_402", 402),
            ("codex oauth relogin required [REDACTED]", "auth_relogin", 0),
            ("xai oauth refresh failed [REDACTED]", "auth_refresh", 0),
            (
                "web search failed: HTTP 401 Unauthorized [REDACTED]",
                "auth_forbidden",
                401,
            ),
            (
                "web search failed: HTTP 403 Forbidden [REDACTED]",
                "auth_forbidden",
                403,
            ),
            (
                "web search failed: HTTP 429 Too Many Requests [REDACTED]",
                "rate_limited_429",
                429,
            ),
            (
                "xai web search failed: HTTP 400 Bad Request [REDACTED]",
                "http_4xx",
                400,
            ),
            (
                "web search failed: HTTP 502 Bad Gateway [REDACTED]",
                "http_5xx",
                502,
            ),
            ("web search returned an ungrounded answer", "ungrounded", 0),
            (
                "codex web search stream truncated before completion",
                "incomplete",
                0,
            ),
            ("web search returned an empty answer", "empty", 0),
            (
                "web search response JSON parse failed: unexpected eof",
                "parse",
                0,
            ),
            ("web search timed out: deadline elapsed", "timeout", 0),
            ("web search request failed: connection reset", "transport", 0),
            (SEARCH_OUT_OF_TIME, "budget_exhausted", 0),
            ("web search is disabled", "other", 0),
        ];
        for &(msg, expected_reason, expected_status) in cases {
            let tel = classify_web_search_error(msg);
            assert_eq!(
                (tel.reason, tel.http_status),
                (expected_reason, expected_status),
                "classifier mismatch for {msg:?}"
            );
        }

        // 2. Capture live `web_search_provider_fallback` log::kv records and verify exact
        //    structured fields plus strict zero-PII (no query string or secret token).
        #[derive(Clone)]
        struct CapturedLog {
            msg: String,
            kvs: Vec<(String, String)>,
        }
        struct KvCollect(Vec<(String, String)>);
        impl<'kvs> log::kv::VisitSource<'kvs> for KvCollect {
            fn visit_pair(
                &mut self,
                key: log::kv::Key<'kvs>,
                value: log::kv::Value<'kvs>,
            ) -> Result<(), log::kv::Error> {
                self.0.push((key.as_str().to_string(), value.to_string()));
                Ok(())
            }
        }
        struct WebSearchTestLogger;
        static CAPTURED: OnceLock<Mutex<Vec<CapturedLog>>> = OnceLock::new();
        static LOGGER: WebSearchTestLogger = WebSearchTestLogger;
        impl log::Log for WebSearchTestLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() <= log::Level::Info
            }
            fn log(&self, record: &log::Record<'_>) {
                if !self.enabled(record.metadata()) {
                    return;
                }
                let mut kv = KvCollect(Vec::new());
                let _ = record.key_values().visit(&mut kv);
                if let Ok(mut g) = CAPTURED.get_or_init(|| Mutex::new(Vec::new())).lock() {
                    g.push(CapturedLog {
                        msg: record.args().to_string(),
                        kvs: kv.0,
                    });
                }
            }
            fn flush(&self) {}
        }

        let logger_installed = log::set_logger(&LOGGER).is_ok();
        if logger_installed {
            log::set_max_level(log::LevelFilter::Info);
        }
        let store = CAPTURED.get_or_init(|| Mutex::new(Vec::new()));
        let start_idx = store.lock().unwrap().len();

        let secret_query = "private-household-query-9911";
        let secret_token = "TopSecretTokenValue887766";

        struct TaggedFailStub(&'static str);
        #[async_trait]
        impl WebSearchProvider for TaggedFailStub {
            fn is_configured(&self) -> bool {
                true
            }
            async fn search(&self, _q: &str, _: Option<&str>) -> Result<WebSearchResult, String> {
                Err(self.0.to_string())
            }
        }

        let chain = FallbackWebSearchProvider::new(vec![
            ("test_prov_402", Arc::new(TaggedFailStub(SEARCH_DEPLETED))),
            (
                "test_prov_relogin",
                Arc::new(TaggedFailStub("codex oauth relogin required [REDACTED]")),
            ),
            (
                "test_prov_502",
                Arc::new(TaggedFailStub(
                    "web search failed: HTTP 502 Bad Gateway [REDACTED]",
                )),
            ),
            (
                "test_prov_ug",
                Arc::new(TaggedFailStub(
                    "web search returned an ungrounded answer",
                )),
            ),
            (
                "test_prov_ok",
                Arc::new(FixtureWebSearchProvider::single("Answer.", vec![])),
            ),
        ]);
        let res = chain.search(secret_query, Some("en")).await.unwrap();
        assert_eq!(res.answer, "Answer.");

        // Also check that `web_search_auth_relogin_required` fires once per credential hash.
        let dir = tempfile::tempdir().unwrap();
        let codex = CodexGroundedSearchProvider::new(
            true,
            10,
            Some("http://127.0.0.1:9"),
            true,
            dir.path(),
        )
        .unwrap();
        let cred_id = CodexGroundedSearchProvider::credential_cooldown_id(secret_token);
        codex.mark_relogin_required(cred_id.clone());
        codex.mark_relogin_required(cred_id);

        if logger_installed {
            let captured: Vec<CapturedLog> = store.lock().unwrap()[start_idx..].to_vec();
            let kv_of = |rec: &CapturedLog, key: &str| -> Option<String> {
                rec.kvs
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            };
            let fallbacks: Vec<&CapturedLog> = captured
                .iter()
                .filter(|r| kv_of(r, "event").as_deref() == Some("web_search_provider_fallback"))
                .filter(|r| {
                    kv_of(r, "provider")
                        .as_deref()
                        .is_some_and(|p| p.starts_with("test_prov_"))
                })
                .collect();
            assert_eq!(fallbacks.len(), 4, "expected 4 fallback log events");

            let expected = [
                ("test_prov_402", "true", "depleted_402", "402"),
                ("test_prov_relogin", "false", "auth_relogin", "0"),
                ("test_prov_502", "false", "http_5xx", "502"),
                ("test_prov_ug", "false", "ungrounded", "0"),
            ];
            for (prov, dep, reason, status) in expected {
                let rec = fallbacks
                    .iter()
                    .find(|r| kv_of(r, "provider").as_deref() == Some(prov))
                    .unwrap_or_else(|| panic!("missing fallback log for {prov}"));
                assert_eq!(kv_of(rec, "depleted").as_deref(), Some(dep));
                assert_eq!(kv_of(rec, "reason").as_deref(), Some(reason));
                assert_eq!(kv_of(rec, "http_status").as_deref(), Some(status));
                assert!(
                    kv_of(rec, "elapsed_ms")
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_some(),
                    "elapsed_ms must be numeric u64"
                );
            }

            let relogin_logs: Vec<&CapturedLog> = captured
                .iter()
                .filter(|r| {
                    kv_of(r, "event").as_deref() == Some("web_search_auth_relogin_required")
                })
                .collect();
            assert_eq!(
                relogin_logs.len(),
                1,
                "web_search_auth_relogin_required must log once when entering cooldown"
            );
            assert_eq!(
                kv_of(relogin_logs[0], "provider").as_deref(),
                Some("openai_codex")
            );
            assert_eq!(
                kv_of(relogin_logs[0], "retry_after_secs").as_deref(),
                Some("900")
            );

            for rec in &captured {
                assert!(!rec.msg.contains(secret_query), "query leaked in log message");
                assert!(!rec.msg.contains(secret_token), "secret leaked in log message");
                for (k, v) in &rec.kvs {
                    assert!(!v.contains(secret_query), "query leaked in kv {k}");
                    assert!(!v.contains(secret_token), "secret leaked in kv {k}");
                }
            }
        }
    }
}
