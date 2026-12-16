// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Grounded Web Search provider (`web.search`) backed by Gemini REST `:generateContent`
//! with `"tools": [{"google_search": {}}]`.
//!
//! Security & runtime guarantees:
//! - Dynamic per-call API key lookup via [`crate::companion::resolve_provider_api_key`]
//!   (`ai-auth.json` from Phone Companion OR `GEMINI_API_KEY` env var with zero restart).
//! - Sends `x-goog-api-key` as a sensitive HTTP header (never `?key=` in URLs) and
//!   redacts credentials from all transport/HTTP error messages.
//! - Shared `reqwest::Client` with `redirect::Policy::none()`, 15s default timeout,
//!   `rustls` ring crypto provider, SSRF validation, and 512 KiB streaming body cap.
//! - Grounding sources are strictly filtered to `https://` URLs without control chars
//!   or embedded credentials, and all output text/titles truncate on UTF-8 boundaries.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::sanitize_text;
use crate::security::{HttpSchemePolicy, SsrfPolicy, validate_ssrf_url};
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_WEB_SEARCH_MODEL: &str = "gemini-3.8-flash";
pub const WEB_SEARCH_MODEL_ENV: &str = "QUACK_WEB_SEARCH_MODEL";
pub const DEFAULT_WEB_SEARCH_TIMEOUT_SECS: u64 = 15;
pub const MAX_WEB_SEARCH_BODY_BYTES: usize = 512 * 1024;

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const MAX_ANSWER_BYTES: usize = 1_536;
const MAX_TITLE_BYTES: usize = 160;
const MAX_SOURCES: usize = 6;
const SEARCH_RECHECK_AFTER: Duration = Duration::from_secs(15 * 60);
pub(crate) const SEARCH_DEPLETED: &str =
    "Live search is temporarily unavailable. Do not retry or guess a current fact.";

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
        "You answer questions for a family-safe household smart display using Google Search grounding. \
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
    for prefix in ["?key=", "&key=", "x-goog-api-key: ", "x-goog-api-key="] {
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
}
