// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bounded advisory decisions. The caller owns the available choices, fallback and execution.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};

use crate::voice::ensure_rustls_crypto_provider;

const HTTP_VERSION: u32 = 1;
const MAX_CHOICES: usize = 16;
const MAX_CONTEXT_FIELDS: usize = 16;
const MAX_FIELD_BYTES: usize = 256;
const MAX_HTTP_BYTES: usize = 32 * 1024;
const MAX_TIMEOUT_MS: u64 = 5_000;
const OPENAI_TOP_LOGPROBS: u8 = 20;
const OPENAI_LOGPROBS_SYSTEM_PROMPT: &str = "You are a bounded single-token classifier. Given context, options labeled A through P plus 'none', and a goal, reply with ONLY the single option letter (A-P) or 'none'.";

fn default_calibration_temperature() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionChoice {
    pub id: String,
    pub description: String,
}

impl DecisionChoice {
    pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
        }
    }
}

/// Supply only task metadata that may be sent to the configured decision sources.
#[derive(Debug, Clone, Serialize)]
pub struct DecisionRequest {
    pub goal: String,
    pub context: BTreeMap<String, String>,
    pub choices: Vec<DecisionChoice>,
}

impl DecisionRequest {
    /// Build a bounded `DecisionRequest` over non-`Never` [`crate::screen_context::ScreenAffordance`]s.
    /// Returns `None` when fewer than 2 eligible affordances exist or validation fails.
    pub fn from_affordances(
        goal: impl Into<String>,
        context: BTreeMap<String, String>,
        screen_gen: u64,
        affordances: &[crate::screen_context::ScreenAffordance],
    ) -> Option<Self> {
        let mut safe_context = BTreeMap::new();
        for (k, v) in context {
            safe_context.insert(k, crate::policy::sanitize_text_bytes(&v, MAX_FIELD_BYTES));
        }
        safe_context
            .entry("screen_gen".into())
            .or_insert_with(|| screen_gen.to_string());
        let choices: Vec<DecisionChoice> = affordances
            .iter()
            .filter(|a| a.risk != crate::screen_context::RiskTier::Never)
            .take(MAX_CHOICES)
            .map(|a| {
                let desc = if a.state.is_empty() {
                    format!("{}: {}", a.role.as_str(), a.label)
                } else {
                    format!("{}: {} ({})", a.role.as_str(), a.label, a.state)
                };
                DecisionChoice::new(
                    a.id.clone(),
                    crate::policy::sanitize_text_bytes(&desc, MAX_FIELD_BYTES),
                )
            })
            .collect();
        let req = Self {
            goal: crate::policy::sanitize_text_bytes(&goal.into(), MAX_FIELD_BYTES),
            context: safe_context,
            choices,
        };
        req.valid().then_some(req)
    }

    fn valid(&self) -> bool {
        nonempty_bounded(&self.goal)
            && self.context.len() <= MAX_CONTEXT_FIELDS
            && self
                .context
                .iter()
                .all(|(k, v)| valid_id(k) && v.len() <= MAX_FIELD_BYTES)
            && (2..=MAX_CHOICES).contains(&self.choices.len())
            && self.choices.iter().enumerate().all(|(index, choice)| {
                valid_id(&choice.id)
                    && nonempty_bounded(&choice.description)
                    && self.choices[..index]
                        .iter()
                        .all(|prior| prior.id != choice.id)
            })
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn nonempty_bounded(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_FIELD_BYTES
}

#[derive(Debug, Deserialize)]
pub struct DecisionAnswer {
    pub choice: String,
    /// Estimated probability of the chosen option. Adapters normalize provider-specific scores.
    pub confidence: f64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecisionError {
    Unavailable,
    InvalidResponse,
}

#[async_trait]
pub trait DecisionProvider: Send + Sync {
    async fn decide(&self, request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError>;

    /// Stable zero-PII wire adapter identifier for telemetry.
    fn wire_name(&self) -> &'static str {
        "custom"
    }

    /// Optional shuffled-choice permutation invariance check:
    /// - `None`: disabled
    /// - `Some(None)`: verify every candidate clearing `min_confidence`
    /// - `Some(Some(band))`: verify candidates in `[min_confidence, min_confidence + band]`
    fn verify_shuffled_band(&self) -> Option<Option<f64>> {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionsConfig {
    /// Overall selection budget. The selector divides the remaining time among untried sources.
    pub timeout_ms: u64,
    pub min_confidence: f64,
    /// Sources are tried in declaration order. Empty disables selection.
    pub sources: Vec<DecisionSourceConfig>,
}

impl Default for DecisionsConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 750,
            min_confidence: 0.7,
            sources: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSourceKind {
    Http,
    Gemini,
    Typesafe,
    #[serde(rename = "openai_logprobs", alias = "open_ai_logprobs")]
    OpenAiLogprobs,
}

impl DecisionSourceKind {
    fn as_wire_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Gemini => "gemini",
            Self::Typesafe => "typesafe",
            Self::OpenAiLogprobs => "openai_logprobs",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionSourceConfig {
    pub kind: DecisionSourceKind,
    pub endpoint: String,
    #[serde(default)]
    pub model: Option<String>,
    /// An environment reference such as `${DECISIONS_API_KEY}`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Allow loopback HTTP (`127.0.0.1` / `localhost` / `[::1]`) for local `openai_logprobs` servers.
    #[serde(default)]
    pub allow_loopback: bool,
    /// Allow private RFC 1918 / `.local` LAN HTTP for `openai_logprobs` servers.
    #[serde(default)]
    pub allow_lan_http: bool,
    /// Allow Tailscale CGNAT (`100.64.0.0/10` / `*.ts.net`) for `openai_logprobs` servers.
    #[serde(default)]
    pub allow_tailscale: bool,
    /// Softmax temperature divisor (`(0.0, 10.0]`, default `1.0`) for first-token logprob calibration.
    #[serde(default = "default_calibration_temperature")]
    pub calibration_temperature: f64,
    /// Re-score a deterministically permuted option order; disagreement abstains (`None`).
    #[serde(default)]
    pub verify_shuffled: bool,
    /// Optional confidence band above `min_confidence` in which `verify_shuffled` runs.
    /// `None` verifies every above-threshold candidate when `verify_shuffled` is enabled.
    #[serde(default)]
    pub shuffle_margin_band: Option<f64>,
}

impl std::fmt::Debug for DecisionSourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionSourceConfig")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Deterministic derangement of `request.choices` (no choice stays at its original index for `2..=16`).
fn derange_request(request: &DecisionRequest) -> DecisionRequest {
    let n = request.choices.len();
    let mut choices = request.choices.clone();
    if n >= 2 {
        if n % 2 == 0 {
            choices.reverse();
        } else {
            choices.rotate_left((n / 2) + 1);
        }
    }
    DecisionRequest {
        goal: request.goal.clone(),
        context: request.context.clone(),
        choices,
    }
}

pub struct DecisionSelector {
    providers: Vec<Arc<dyn DecisionProvider>>,
    budget: Duration,
    min_confidence: f64,
}

impl DecisionSelector {
    pub fn new(
        providers: Vec<Arc<dyn DecisionProvider>>,
        budget: Duration,
        min_confidence: f64,
    ) -> Option<Self> {
        if providers.is_empty() || budget.is_zero() || !(0.0..=1.0).contains(&min_confidence) {
            return None;
        }
        Some(Self {
            providers,
            budget: budget.min(Duration::from_millis(MAX_TIMEOUT_MS)),
            min_confidence,
        })
    }

    pub fn from_config(config: &DecisionsConfig) -> Option<Self> {
        let providers = config.sources.iter().enumerate().filter_map(|(index, source)| {
            match HttpDecisionProvider::from_source(source) {
                Ok(provider) => Some(Arc::new(provider) as Arc<dyn DecisionProvider>),
                Err(()) => {
                    tracing::warn!(index, kind = ?source.kind, "decision source unavailable or invalid");
                    None
                }
            }
        }).collect();
        Self::new(
            providers,
            Duration::from_millis(config.timeout_ms),
            config.min_confidence,
        )
    }

    /// Return a caller-supplied ID only when an eligible answer clears the confidence threshold
    /// (and agrees under deterministic choice permutation when `verify_shuffled` is enabled).
    pub async fn select<'a>(&self, request: &'a DecisionRequest) -> Option<&'a str> {
        if !request.valid() {
            return None;
        }
        let deadline = Instant::now() + self.budget;
        for (index, provider) in self.providers.iter().enumerate() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slots = (self.providers.len() - index).min(u32::MAX as usize) as u32;
            let slot_budget = remaining / slots;
            let started = Instant::now();
            let wire = provider.wire_name();
            let first = timeout(slot_budget, provider.decide(request)).await;
            let candidate = match first {
                Ok(Ok(answer))
                    if (self.min_confidence..=1.0).contains(&answer.confidence) =>
                {
                    request
                        .choices
                        .iter()
                        .find(|c| c.id == answer.choice)
                        .map(|c| (c.id.as_str(), answer.confidence))
                }
                _ => None,
            };
            let Some((choice_id, confidence)) = candidate else {
                log::info!(
                    event = "quack_decision_scored",
                    wire = wire,
                    latency_ms = started.elapsed().as_millis() as u64,
                    abstained = true,
                    shuffle_agreed = "skipped";
                    "Decision provider abstained or failed"
                );
                continue;
            };

            if let Some(margin_band) = provider.verify_shuffled_band()
                && margin_band.is_none_or(|band| confidence <= self.min_confidence + band)
            {
                let remaining_after_first = deadline.saturating_duration_since(Instant::now());
                let shuffle_budget = slot_budget
                    .saturating_sub(started.elapsed())
                    .min(remaining_after_first);
                let agreed = if shuffle_budget.is_zero() {
                    false
                } else {
                    let shuffled = derange_request(request);
                    matches!(
                        timeout(shuffle_budget, provider.decide(&shuffled)).await,
                        Ok(Ok(second))
                            if (self.min_confidence..=1.0).contains(&second.confidence)
                                && second.choice == choice_id
                    )
                };
                log::info!(
                    event = "quack_decision_scored",
                    wire = wire,
                    latency_ms = started.elapsed().as_millis() as u64,
                    abstained = !agreed,
                    shuffle_agreed = if agreed { "true" } else { "false" };
                    "Decision provider scored with shuffled verification"
                );
                if agreed {
                    return Some(choice_id);
                }
                continue;
            }

            log::info!(
                event = "quack_decision_scored",
                wire = wire,
                latency_ms = started.elapsed().as_millis() as u64,
                abstained = false,
                shuffle_agreed = "skipped";
                "Decision provider selected choice"
            );
            return Some(choice_id);
        }
        None
    }
}

/// Version 1 HTTP plugin: POST JSON `{version: 1, goal, context, choices: [{id, description}]}`
/// and return `{version: 1, choice, confidence}`. `context` maps strings to strings, `choice`
/// is a supplied ID, and `confidence` is its estimated probability from zero to one.
///
/// Also supports `gemini`, `typesafe`, and single-pass `openai_logprobs` (`/v1/chat/completions`
/// with `max_tokens: 1`, `temperature: 0.0`, `logprobs: true`, `top_logprobs: 20`).
struct HttpDecisionProvider {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    wire: DecisionSourceKind,
    model: Option<String>,
    credential: Option<HeaderValue>,
    ssrf_policy: Option<crate::security::SsrfPolicy>,
    calibration_temperature: f64,
    verify_shuffled: bool,
    shuffle_margin_band: Option<f64>,
}

fn log_sum_exp(a: f64, b: f64) -> f64 {
    let m = a.max(b);
    m + ((a - m).exp() + (b - m).exp()).ln()
}

/// Format a KV-prefix-stable prompt: static context + bounded choice list (`A..P` + `none`)
/// precede the varying `Goal:` suffix so consecutive queries over the same screen share KV cache.
fn format_openai_logprobs_user_prompt(request: &DecisionRequest) -> String {
    let mut out = String::new();
    if !request.context.is_empty() {
        out.push_str("Context:\n");
        for (k, v) in &request.context {
            out.push_str(k);
            out.push_str(": ");
            out.push_str(v);
            out.push('\n');
        }
    }
    out.push_str("Options:\n");
    for (idx, choice) in request.choices.iter().enumerate() {
        let letter = (b'A' + idx as u8) as char;
        out.push(letter);
        out.push_str(": ");
        out.push_str(&choice.id);
        out.push_str(" — ");
        out.push_str(&choice.description);
        out.push('\n');
    }
    out.push_str("none: None of the options fit or insufficient confidence.\n");
    out.push_str("Goal: ");
    out.push_str(&request.goal);
    out
}

/// Score `choices[0].logprobs.content[0].top_logprobs` across `A..P` + `none` with temperature
/// calibration. Returns empty `choice` (explicit abstention) when `none` wins or top-2 tie.
fn parse_openai_logprobs_answer(
    value: &Value,
    request: &DecisionRequest,
    calibration_temperature: f64,
) -> Result<DecisionAnswer, DecisionError> {
    use DecisionError::InvalidResponse;
    if !calibration_temperature.is_finite() || calibration_temperature <= 0.0 {
        return Err(InvalidResponse);
    }
    let top_logprobs = value
        .pointer("/choices/0/logprobs/content/0/top_logprobs")
        .and_then(Value::as_array)
        .ok_or(InvalidResponse)?;
    if top_logprobs.is_empty() {
        return Err(InvalidResponse);
    }

    let n = request.choices.len();
    let none_bucket = n;
    let mut buckets: BTreeMap<usize, f64> = BTreeMap::new();
    let mut other_lp: Option<f64> = None;
    let mut sum_top_probs = 0.0f64;
    for entry in top_logprobs {
        let token = entry
            .get("token")
            .and_then(Value::as_str)
            .ok_or(InvalidResponse)?;
        let lp = entry
            .get("logprob")
            .and_then(Value::as_f64)
            .ok_or(InvalidResponse)?;
        if !lp.is_finite() || lp > 1e-6 {
            return Err(InvalidResponse);
        }
        let prob = lp.exp();
        if !prob.is_finite() {
            return Err(InvalidResponse);
        }
        sum_top_probs += prob;
        let trimmed = token.trim();
        let bucket = if trimmed.eq_ignore_ascii_case("none") {
            Some(none_bucket)
        } else if trimmed.len() == 1 {
            let upper = trimmed.as_bytes()[0].to_ascii_uppercase();
            if upper >= b'A' && usize::from(upper - b'A') < n {
                Some(usize::from(upper - b'A'))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(idx) = bucket {
            buckets
                .entry(idx)
                .and_modify(|cur| *cur = log_sum_exp(*cur, lp))
                .or_insert(lp);
        } else {
            other_lp = Some(match other_lp {
                Some(cur) => log_sum_exp(cur, lp),
                None => lp,
            });
        }
    }
    if buckets.is_empty() {
        return Err(InvalidResponse);
    }

    // Fold unmatched `top_logprobs` mass and uncaptured tail probability (`1 - sum_top_probs`)
    // into `none_bucket` so off-format / reasoning-prefix outputs (e.g. `<think>` at -0.01 with
    // `A` at -18.0) cannot normalize into false 100% confidence.
    let residual = (1.0 - sum_top_probs).max(0.0);
    if residual > 1e-12 {
        let res_lp = residual.ln();
        other_lp = Some(match other_lp {
            Some(cur) => log_sum_exp(cur, res_lp),
            None => res_lp,
        });
    }
    if let Some(olp) = other_lp {
        buckets
            .entry(none_bucket)
            .and_modify(|cur| *cur = log_sum_exp(*cur, olp))
            .or_insert(olp);
    }

    let inv_t = 1.0 / calibration_temperature;
    let max_scaled = buckets
        .values()
        .map(|&lp| lp * inv_t)
        .fold(f64::NEG_INFINITY, f64::max);
    if !max_scaled.is_finite() {
        return Err(InvalidResponse);
    }
    let mut probs: Vec<(usize, f64)> = Vec::with_capacity(buckets.len());
    let mut denom = 0.0f64;
    for (&idx, &lp) in &buckets {
        let w = (lp * inv_t - max_scaled).exp();
        if !w.is_finite() {
            return Err(InvalidResponse);
        }
        denom += w;
        probs.push((idx, w));
    }
    if !denom.is_finite() || denom <= 0.0 {
        return Err(InvalidResponse);
    }
    for (_, w) in &mut probs {
        *w /= denom;
    }

    // Sort descending by probability; `none` wins ties to fail closed.
    probs.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| usize::from(b.0 == none_bucket).cmp(&usize::from(a.0 == none_bucket)))
    });
    let (best_idx, best_prob) = probs[0];
    if !best_prob.is_finite() || best_idx == none_bucket {
        return Ok(DecisionAnswer {
            choice: String::new(),
            confidence: 0.0,
        });
    }
    // Fail closed on an exact probability tie between two choices.
    if probs.get(1).is_some_and(|(_, p2)| (best_prob - *p2).abs() <= 1e-12) {
        return Ok(DecisionAnswer {
            choice: String::new(),
            confidence: 0.0,
        });
    }
    Ok(DecisionAnswer {
        choice: request.choices[best_idx].id.clone(),
        confidence: best_prob,
    })
}

impl HttpDecisionProvider {
    fn from_source(source: &DecisionSourceConfig) -> Result<Self, ()> {
        if !source.calibration_temperature.is_finite()
            || source.calibration_temperature <= 0.0
            || source.calibration_temperature > 10.0
        {
            return Err(());
        }
        if let Some(band) = source.shuffle_margin_band
            && (!band.is_finite() || !(0.0..=1.0).contains(&band))
        {
            return Err(());
        }

        let endpoint = match source.kind {
            DecisionSourceKind::OpenAiLogprobs => {
                if !source.model.as_deref().is_some_and(nonempty_bounded) {
                    return Err(());
                }
                let validated = crate::system2::validate_provider_url_with_policy(
                    &source.endpoint,
                    source.allow_loopback,
                    source.allow_lan_http,
                    source.allow_tailscale,
                )
                .map_err(|_| ())?;
                if validated
                    .path()
                    .trim_end_matches('/')
                    .ends_with("/chat/completions")
                {
                    validated
                } else {
                    reqwest::Url::parse(&crate::system2::normalize_openai_endpoint(
                        &validated,
                        "chat/completions",
                    ))
                    .map_err(|_| ())?
                }
            }
            DecisionSourceKind::Http | DecisionSourceKind::Gemini | DecisionSourceKind::Typesafe => {
                let endpoint = reqwest::Url::parse(&source.endpoint).map_err(|_| ())?;
                let loopback = matches!(
                    endpoint.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]")
                );
                if !matches!(endpoint.scheme(), "http" | "https")
                    || endpoint.host_str().is_none()
                    || !endpoint.username().is_empty()
                    || endpoint.password().is_some()
                    || endpoint.query().is_some()
                    || endpoint.fragment().is_some()
                    || (source.api_key.is_some() && endpoint.scheme() != "https" && !loopback)
                {
                    return Err(());
                }
                if !matches!(source.kind, DecisionSourceKind::Http)
                    && (source.api_key.is_none()
                        || !source.model.as_deref().is_some_and(nonempty_bounded))
                {
                    return Err(());
                }
                endpoint
            }
        };

        let credential = source
            .api_key
            .as_deref()
            .map(|reference| {
                let name = reference
                    .strip_prefix("${")
                    .and_then(|s| s.strip_suffix('}'))
                    .ok_or(())?;
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(());
                }
                let secret = std::env::var(name).map_err(|_| ())?;
                if secret.trim().is_empty() {
                    return Err(());
                }
                let value = match source.kind {
                    DecisionSourceKind::Gemini => secret,
                    _ => format!("Bearer {secret}"),
                };
                let mut header = HeaderValue::from_str(&value).map_err(|_| ())?;
                header.set_sensitive(true);
                Ok(header)
            })
            .transpose()?;
        let ssrf_policy = matches!(source.kind, DecisionSourceKind::OpenAiLogprobs).then(|| {
            crate::system2::provider_ssrf_policy(
                source.allow_loopback,
                source.allow_lan_http,
                source.allow_tailscale,
            )
        });
        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(MAX_TIMEOUT_MS))
            .build()
            .map_err(|_| ())?;
        Ok(Self {
            client,
            endpoint,
            wire: source.kind,
            model: source.model.clone(),
            credential,
            ssrf_policy,
            calibration_temperature: source.calibration_temperature,
            verify_shuffled: source.verify_shuffled,
            shuffle_margin_band: source.shuffle_margin_band,
        })
    }

    fn payload(&self, request: &DecisionRequest) -> Value {
        match self.wire {
            DecisionSourceKind::Http => json!({
                "version": HTTP_VERSION,
                "goal": request.goal,
                "context": request.context,
                "choices": request.choices,
            }),
            DecisionSourceKind::OpenAiLogprobs => json!({
                "model": self.model,
                "messages": [
                    { "role": "system", "content": OPENAI_LOGPROBS_SYSTEM_PROMPT },
                    { "role": "user", "content": format_openai_logprobs_user_prompt(request) },
                ],
                "max_tokens": 1,
                "temperature": 0.0,
                "logprobs": true,
                "top_logprobs": OPENAI_TOP_LOGPROBS,
            }),
            DecisionSourceKind::Gemini | DecisionSourceKind::Typesafe => {
                let criteria = request
                    .choices
                    .iter()
                    .map(|choice| (choice.id.as_str(), choice.description.as_str()))
                    .collect::<BTreeMap<_, _>>();
                let state = json!({"goal": request.goal, "context": request.context}).to_string();
                let input_field = match self.wire {
                    DecisionSourceKind::Gemini => "input",
                    _ => "state",
                };
                json!({"model": self.model, (input_field): state, "questions": {"next": {
                    "type": "choice", "instructions": request.goal, "criteria": criteria,
                }}})
            }
        }
    }
}

#[async_trait]
impl DecisionProvider for HttpDecisionProvider {
    fn wire_name(&self) -> &'static str {
        self.wire.as_wire_str()
    }

    fn verify_shuffled_band(&self) -> Option<Option<f64>> {
        self.verify_shuffled.then_some(self.shuffle_margin_band)
    }

    async fn decide(&self, request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
        use DecisionError::{InvalidResponse, Unavailable};
        let body = serde_json::to_vec(&self.payload(request)).map_err(|_| Unavailable)?;
        if body.len() > MAX_HTTP_BYTES {
            return Err(Unavailable);
        }
        let client = if let Some(policy) = self.ssrf_policy {
            let (parsed, addrs) =
                crate::security::resolve_and_validate_ssrf_url(self.endpoint.as_str(), policy)
                    .await
                    .map_err(|_| Unavailable)?;
            let host = parsed.host_str().unwrap_or_default();
            if crate::security::parse_url_host_ip(host).is_some() {
                self.client.clone()
            } else {
                ensure_rustls_crypto_provider();
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_millis(MAX_TIMEOUT_MS))
                    .resolve_to_addrs(host, &addrs)
                    .build()
                    .map_err(|_| Unavailable)?
            }
        } else {
            self.client.clone()
        };
        let mut post = client
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(credential) = &self.credential {
            post = match self.wire {
                DecisionSourceKind::Gemini => post.header("x-goog-api-key", credential),
                _ => post.header(AUTHORIZATION, credential),
            };
        }
        let mut response = post.send().await.map_err(|_| Unavailable)?;
        if !response.status().is_success() {
            return Err(Unavailable);
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_HTTP_BYTES as u64)
        {
            return Err(InvalidResponse);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Unavailable)? {
            if chunk.len() > MAX_HTTP_BYTES - bytes.len() {
                return Err(InvalidResponse);
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| InvalidResponse)?;
        match self.wire {
            DecisionSourceKind::Http
                if value["version"].as_u64() == Some(u64::from(HTTP_VERSION)) =>
            {
                DecisionAnswer::deserialize(&value).map_err(|_| InvalidResponse)
            }
            DecisionSourceKind::Http => Err(InvalidResponse),
            DecisionSourceKind::OpenAiLogprobs => {
                parse_openai_logprobs_answer(&value, request, self.calibration_temperature)
            }
            DecisionSourceKind::Gemini | DecisionSourceKind::Typesafe => {
                let answer = &value["answers"]["next"];
                let choice = answer["choice"].as_str().ok_or(InvalidResponse)?;
                // Native APIs use different definitions of "confidence". Both expose
                // the per-choice probability, which has the same meaning across sources.
                let confidence = answer["probabilities"][choice]
                    .as_f64()
                    .ok_or(InvalidResponse)?;
                Ok(DecisionAnswer {
                    choice: choice.into(),
                    confidence,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn request() -> DecisionRequest {
        DecisionRequest {
            goal: "Pick the next fixture".into(),
            context: BTreeMap::from([("available".into(), "true".into())]),
            choices: vec![
                DecisionChoice::new("first", "First fixture"),
                DecisionChoice::new("second", "Second fixture"),
            ],
        }
    }

    struct Fixed(&'static str, f64);

    #[async_trait]
    impl DecisionProvider for Fixed {
        async fn decide(&self, _: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
            Ok(DecisionAnswer {
                choice: self.0.into(),
                confidence: self.1,
            })
        }
    }

    struct Slow;

    #[async_trait]
    impl DecisionProvider for Slow {
        async fn decide(&self, _: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn skips_timed_out_and_invalid_providers_then_accepts_only_a_named_choice() {
        let selector = DecisionSelector::new(
            vec![
                Arc::new(Slow),
                Arc::new(Fixed("unsupported", 0.99)),
                Arc::new(Fixed("first", 0.2)),
                Arc::new(Fixed("first", f64::NAN)),
                Arc::new(Fixed("first", 1.1)),
                Arc::new(Fixed("second", 0.8)),
            ],
            Duration::from_millis(200),
            0.7,
        )
        .unwrap();
        assert_eq!(selector.select(&request()).await, Some("second"));

        let selector = DecisionSelector::new(
            vec![Arc::new(Fixed("unsupported", 0.99))],
            Duration::from_millis(200),
            0.7,
        )
        .unwrap();
        assert_eq!(selector.select(&request()).await, None);
        let mut invalid = request();
        invalid.choices[1] = invalid.choices[0].clone();
        assert_eq!(selector.select(&invalid).await, None);
        assert!(DecisionSelector::from_config(&DecisionsConfig::default()).is_none());
    }

    #[tokio::test]
    async fn http_wire_adapters_accept_versioned_plugins_and_native_choice_answers() {
        for wire in [
            DecisionSourceKind::Http,
            DecisionSourceKind::Gemini,
            DecisionSourceKind::Typesafe,
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /decision HTTP/1.1\r\n");
                let mut headers = BTreeMap::new();
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    headers.insert(key.to_lowercase(), value.trim().to_string());
                }
                let mut body = vec![0; headers["content-length"].parse().unwrap()];
                stream.read_exact(&mut body).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                let answer = json!({
                    "choice": "second",
                    "confidence": 0.49,
                    "probabilities": {"first": 0.09, "second": 0.91},
                });
                let response = match wire {
                    DecisionSourceKind::Http => {
                        assert_eq!(body["version"], 1);
                        assert_eq!(body["context"]["available"], "true");
                        assert_eq!(body["choices"][1]["id"], "second");
                        json!({"version": 1, "choice": "second", "confidence": 0.91})
                    }
                        DecisionSourceKind::Gemini | DecisionSourceKind::Typesafe => {
                            let (field, header, credential) =
                                if matches!(wire, DecisionSourceKind::Gemini) {
                                    ("input", "x-goog-api-key", "test-credential")
                                } else {
                                    ("state", "authorization", "Bearer test-credential")
                                };
                            assert_eq!(headers[header], credential);
                            assert_eq!(body["model"], "test-model");
                            assert_eq!(body["questions"]["next"]["type"], "choice");
                            assert_eq!(
                                body["questions"]["next"]["criteria"]["second"],
                                "Second fixture"
                            );
                            let context: Value =
                                serde_json::from_str(body[field].as_str().unwrap()).unwrap();
                            assert_eq!(context["context"]["available"], "true");
                            json!({"answers": {"next": answer}})
                        }
                        DecisionSourceKind::OpenAiLogprobs => unreachable!(),
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            ensure_rustls_crypto_provider();
            let provider = HttpDecisionProvider {
                client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap(),
                endpoint: format!("http://{address}/decision").parse().unwrap(),
                wire,
                model: Some("test-model".into()),
                credential: match wire {
                    DecisionSourceKind::Http | DecisionSourceKind::OpenAiLogprobs => None,
                    DecisionSourceKind::Gemini => Some(HeaderValue::from_static("test-credential")),
                    DecisionSourceKind::Typesafe => {
                        Some(HeaderValue::from_static("Bearer test-credential"))
                    }
                },
                ssrf_policy: None,
                calibration_temperature: 1.0,
                verify_shuffled: false,
                shuffle_margin_band: None,
            };
            let answer = provider.decide(&request()).await.unwrap();
            assert_eq!(answer.choice, "second");
            assert_eq!(answer.confidence, 0.91);
            server.await.unwrap();
        }
    }

    #[test]
    fn configuration_rejects_inline_credentials_and_preserves_sources() {
        let cfg: DecisionsConfig = toml::from_str(
            r#"
            [[sources]]
            kind = "gemini"
            endpoint = "https://test.example/decision"
            model = "test-model"
            api_key = "invalid-inline-credential"
            [[sources]]
            kind = "http"
            endpoint = "http://127.0.0.1:1/decision"
        "#,
        )
        .unwrap();
        assert_eq!(cfg.timeout_ms, 750);
        assert!(!format!("{cfg:?}").contains("invalid-inline-credential"));
        assert!(HttpDecisionProvider::from_source(&cfg.sources[0]).is_err());
        assert_eq!(
            DecisionSelector::from_config(&cfg).unwrap().providers.len(),
            1
        );
    }

    async fn spawn_mock_openai_server(
        responses: Vec<(&'static str, String)>,
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<Vec<Value>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for (status, resp_body) in responses {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut req_line = String::new();
                stream.read_line(&mut req_line).await.unwrap();
                assert!(
                    req_line.starts_with("POST /v1/chat/completions HTTP/1.1"),
                    "unexpected request line: {req_line}"
                );
                let mut headers = BTreeMap::new();
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.to_lowercase(), v.trim().to_string());
                    }
                }
                let mut body = vec![0; headers["content-length"].parse().unwrap()];
                stream.read_exact(&mut body).await.unwrap();
                captured.push(serde_json::from_slice::<Value>(&body).unwrap());
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(raw.as_bytes()).await.unwrap();
            }
            captured
        });
        (addr, handle)
    }

    fn logprob_response(top_logprobs: Value) -> String {
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "A" },
                "logprobs": {
                    "content": [{
                        "token": "A",
                        "logprob": -0.1,
                        "top_logprobs": top_logprobs
                    }]
                }
            }]
        })
        .to_string()
    }

    #[test]
    fn derange_request_has_zero_fixed_points_for_all_valid_sizes_and_prefix_stays_stable() {
        for n in 2..=MAX_CHOICES {
            let req = DecisionRequest {
                goal: "Pick one".into(),
                context: BTreeMap::from([("screen".into(), "board".into())]),
                choices: (0..n)
                    .map(|i| DecisionChoice::new(format!("e{}", i + 1), format!("Item {i}")))
                    .collect(),
            };
            let shuffled = derange_request(&req);
            assert_eq!(shuffled.choices.len(), n);
            for (orig, perm) in req.choices.iter().zip(shuffled.choices.iter()) {
                assert_ne!(orig.id, perm.id, "fixed point at n={n}");
            }
        }
        let r1 = request();
        let mut r2 = request();
        r2.goal = "Different question at the end".into();
        let p1 = format_openai_logprobs_user_prompt(&r1);
        let p2 = format_openai_logprobs_user_prompt(&r2);
        let prefix = p1.split("Goal: ").next().unwrap();
        assert_eq!(prefix, p2.split("Goal: ").next().unwrap());
    }

    #[tokio::test]
    async fn openai_logprobs_scores_up_to_16_choices_calibrates_temperature_and_abstains_on_none() {
        // 16 choices: option P (index 15) wins with split whitespace variants ("P" and " P").
        let choices_16: Vec<DecisionChoice> = (0..16)
            .map(|i| DecisionChoice::new(format!("e{}", i + 1), format!("Affordance {}", i + 1)))
            .collect();
        let req16 = DecisionRequest {
            goal: "Choose last".into(),
            context: BTreeMap::from([("foreground".into(), "canvas".into())]),
            choices: choices_16,
        };
        let (addr, server) = spawn_mock_openai_server(vec![
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "P", "logprob": -0.25},
                    {"token": " P", "logprob": -2.5},
                    {"token": "A", "logprob": -2.2},
                    {"token": "none", "logprob": -3.1}
                ])),
            ),
            // Same logits at high calibration_temperature=4.0 flatten below min_confidence=0.7.
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "P", "logprob": -0.25},
                    {"token": "A", "logprob": -1.4},
                    {"token": "none", "logprob": -2.0}
                ])),
            ),
            // `none` highest -> explicit abstention.
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "none", "logprob": -0.1},
                    {"token": "A", "logprob": -2.5},
                    {"token": "P", "logprob": -2.9}
                ])),
            ),
        ])
        .await;

        let make_cfg = |temp: f64| DecisionsConfig {
            timeout_ms: 2_000,
            min_confidence: 0.7,
            sources: vec![DecisionSourceConfig {
                kind: DecisionSourceKind::OpenAiLogprobs,
                endpoint: format!("http://{addr}"),
                model: Some("gemma-4-e2b".into()),
                api_key: None,
                allow_loopback: true,
                allow_lan_http: false,
                allow_tailscale: false,
                calibration_temperature: temp,
                verify_shuffled: false,
                shuffle_margin_band: None,
            }],
        };

        let sel_default = DecisionSelector::from_config(&make_cfg(1.0)).unwrap();
        assert_eq!(sel_default.select(&req16).await, Some("e16"));

        let sel_flat = DecisionSelector::from_config(&make_cfg(4.0)).unwrap();
        assert_eq!(sel_flat.select(&req16).await, None);

        assert_eq!(sel_default.select(&req16).await, None);

        let captured = server.await.unwrap();
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0]["max_tokens"], 1);
        assert_eq!(captured[0]["temperature"], 0.0);
        assert_eq!(captured[0]["logprobs"], true);
        assert_eq!(captured[0]["top_logprobs"], 20);
        assert_eq!(captured[0]["messages"][0]["content"], OPENAI_LOGPROBS_SYSTEM_PROMPT);
    }

    #[tokio::test]
    async fn openai_logprobs_verify_shuffled_accepts_agreement_and_abstains_on_position_bias() {
        // Original order: A=first, B=second. Deranged order (n=2): A=second, B=first.
        // Case 1 (agree): pass 1 picks B ("second"), pass 2 picks A ("second") -> accepts "second".
        // Case 2 (position bias): pass 1 picks A ("first"), pass 2 STILL picks A ("second") -> abstains.
        let (addr, server) = spawn_mock_openai_server(vec![
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "B", "logprob": -0.1},
                    {"token": "A", "logprob": -3.0}
                ])),
            ),
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "A", "logprob": -0.15},
                    {"token": "B", "logprob": -2.8}
                ])),
            ),
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "A", "logprob": -0.1},
                    {"token": "B", "logprob": -3.0}
                ])),
            ),
            (
                "200 OK",
                logprob_response(json!([
                    {"token": "A", "logprob": -0.1},
                    {"token": "B", "logprob": -3.0}
                ])),
            ),
        ])
        .await;

        let cfg = DecisionsConfig {
            timeout_ms: 2_000,
            min_confidence: 0.7,
            sources: vec![DecisionSourceConfig {
                kind: DecisionSourceKind::OpenAiLogprobs,
                endpoint: format!("http://{addr}/v1"),
                model: Some("gemma-4-e2b".into()),
                api_key: None,
                allow_loopback: true,
                allow_lan_http: false,
                allow_tailscale: false,
                calibration_temperature: 1.0,
                verify_shuffled: true,
                shuffle_margin_band: None,
            }],
        };
        let selector = DecisionSelector::from_config(&cfg).unwrap();
        assert_eq!(selector.select(&request()).await, Some("second"));
        assert_eq!(selector.select(&request()).await, None);
        let captured = server.await.unwrap();
        assert_eq!(captured.len(), 4);
    }

    #[tokio::test]
    async fn openai_logprobs_missing_or_malformed_logprobs_falls_through_to_next_provider() {
        let (addr, server) = spawn_mock_openai_server(vec![
            // Server omits `logprobs` completely -> InvalidResponse -> fall through to backup.
            (
                "200 OK",
                json!({"choices": [{"message": {"content": "A"}}]}).to_string(),
            ),
            // Positive bogus logprob -> InvalidResponse -> fall through.
            (
                "200 OK",
                logprob_response(json!([{"token": "A", "logprob": 2.5}])),
            ),
            // Redirect -> blocked by Policy::none() -> Unavailable -> fall through.
            ("302 Found", String::new()),
        ])
        .await;

        let primary = HttpDecisionProvider::from_source(&DecisionSourceConfig {
            kind: DecisionSourceKind::OpenAiLogprobs,
            endpoint: format!("http://{addr}/v1/chat/completions"),
            model: Some("gemma-4-e2b".into()),
            api_key: None,
            allow_loopback: true,
            allow_lan_http: false,
            allow_tailscale: false,
            calibration_temperature: 1.0,
            verify_shuffled: false,
            shuffle_margin_band: None,
        })
        .unwrap();
        let selector = DecisionSelector::new(
            vec![Arc::new(primary), Arc::new(Fixed("second", 0.85))],
            Duration::from_secs(2),
            0.7,
        )
        .unwrap();

        for _ in 0..3 {
            assert_eq!(selector.select(&request()).await, Some("second"));
        }
        let _ = server.await.unwrap();
    }

    #[test]
    fn openai_logprobs_enforces_provider_ssrf_policy_and_rejects_inline_secrets() {
        use std::net::Ipv4Addr;
        let base = |endpoint: &str, loopback: bool, lan: bool, ts: bool, api_key: Option<&str>| {
            DecisionSourceConfig {
                kind: DecisionSourceKind::OpenAiLogprobs,
                endpoint: endpoint.into(),
                model: Some("gemma-4-e2b".into()),
                api_key: api_key.map(str::to_string),
                allow_loopback: loopback,
                allow_lan_http: lan,
                allow_tailscale: ts,
                calibration_temperature: 1.0,
                verify_shuffled: false,
                shuffle_margin_band: None,
            }
        };
        let imds_url = format!("http://{}/latest", Ipv4Addr::new(169, 254, 169, 254));
        let lan_url = format!("http://{}:8080/v1", Ipv4Addr::new(192, 168, 1, 50));
        let ts_url = format!("http://{}:8080/v1", Ipv4Addr::new(100, 64, 10, 20));
        // Public cleartext HTTP always blocked, even with allow_lan_http=true.
        assert!(HttpDecisionProvider::from_source(&base("http://api.example.com/v1", true, true, true, None)).is_err());
        // IMDS link-local blocked.
        assert!(HttpDecisionProvider::from_source(&base(&imds_url, true, true, true, None)).is_err());
        // Loopback blocked when allow_loopback=false, allowed when allow_loopback=true.
        assert!(HttpDecisionProvider::from_source(&base("http://127.0.0.1:8080/v1", false, false, false, None)).is_err());
        assert!(HttpDecisionProvider::from_source(&base("http://127.0.0.1:8080/v1", true, false, false, None)).is_ok());
        // Private LAN HTTP blocked without allow_lan_http, allowed with allow_lan_http=true.
        assert!(HttpDecisionProvider::from_source(&base(&lan_url, false, false, false, None)).is_err());
        assert!(HttpDecisionProvider::from_source(&base(&lan_url, false, true, false, None)).is_ok());
        // Tailscale CGNAT blocked without allow_tailscale, allowed with allow_tailscale=true.
        assert!(HttpDecisionProvider::from_source(&base(&ts_url, false, true, false, None)).is_err());
        assert!(HttpDecisionProvider::from_source(&base(&ts_url, false, true, true, None)).is_ok());
        // Inline secret rejected; missing model rejected; invalid temperature rejected.
        assert!(HttpDecisionProvider::from_source(&base("https://api.example.com/v1", false, false, false, Some("sk-inline"))).is_err());
        let mut no_model = base("http://127.0.0.1:8080/v1", true, false, false, None);
        no_model.model = None;
        assert!(HttpDecisionProvider::from_source(&no_model).is_err());
        let mut bad_temp = base("http://127.0.0.1:8080/v1", true, false, false, None);
        bad_temp.calibration_temperature = 0.0;
        assert!(HttpDecisionProvider::from_source(&bad_temp).is_err());
    }

    #[test]
    fn openai_logprobs_unmatched_and_residual_mass_prevents_fake_high_confidence() {
        let req = request();
        let think_val: Value = serde_json::from_str(&logprob_response(json!([
            {"token": "<think>", "logprob": -0.01},
            {"token": "A", "logprob": -18.0}
        ])))
        .unwrap();
        let think_ans = parse_openai_logprobs_answer(&think_val, &req, 1.0).unwrap();
        assert_eq!(think_ans.choice, "");
        assert_eq!(think_ans.confidence, 0.0);

        let sorry_val: Value = serde_json::from_str(&logprob_response(json!([
            {"token": "Sorry", "logprob": -0.05},
            {"token": "A", "logprob": -14.0},
            {"token": "B", "logprob": -16.0}
        ])))
        .unwrap();
        let sorry_ans = parse_openai_logprobs_answer(&sorry_val, &req, 1.0).unwrap();
        assert_eq!(sorry_ans.choice, "");
        assert_eq!(sorry_ans.confidence, 0.0);

        let residual_val: Value = serde_json::from_str(&logprob_response(json!([
            {"token": "A", "logprob": -1.5},
            {"token": "B", "logprob": -2.5}
        ])))
        .unwrap();
        let residual_ans = parse_openai_logprobs_answer(&residual_val, &req, 1.0).unwrap();
        assert_eq!(residual_ans.choice, "");
        assert_eq!(residual_ans.confidence, 0.0);
    }

    #[test]
    fn from_affordances_enforces_utf8_byte_cap_on_hebrew_russian_and_em_dash() {
        use crate::screen_context::{AffordanceRole, AffordanceTarget, RiskTier, ScreenAffordance};
        let long_he = "קמח מלא אורגני — ".repeat(25);
        let long_ru = "Нажать кнопку рецепта — ".repeat(25);
        let affs = vec![
            ScreenAffordance {
                id: "e1".into(),
                role: AffordanceRole::Button,
                label: long_he.clone(),
                state: "unchecked".into(),
                risk: RiskTier::Safe,
                target: AffordanceTarget::SelectOption {
                    foreground: "apps".into(),
                    label: "e1".into(),
                },
            },
            ScreenAffordance {
                id: "e2".into(),
                role: AffordanceRole::Button,
                label: long_ru.clone(),
                state: String::new(),
                risk: RiskTier::Safe,
                target: AffordanceTarget::SelectOption {
                    foreground: "apps".into(),
                    label: "e2".into(),
                },
            },
        ];
        let mut ctx = BTreeMap::new();
        ctx.insert("screen".into(), long_he.clone());
        let req = DecisionRequest::from_affordances(long_ru, ctx, 7, &affs)
            .expect("multibyte Hebrew/Russian affordances must produce a valid DecisionRequest");
        assert!(req.goal.len() <= MAX_FIELD_BYTES);
        assert!(req.context["screen"].len() <= MAX_FIELD_BYTES);
        assert!(req.choices.iter().all(|c| c.description.len() <= MAX_FIELD_BYTES));
    }

    struct SlowShuffle;
    #[async_trait]
    impl DecisionProvider for SlowShuffle {
        fn verify_shuffled_band(&self) -> Option<Option<f64>> {
            Some(None)
        }
        async fn decide(&self, _request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(DecisionAnswer {
                choice: "first".into(),
                confidence: 0.9,
            })
        }
    }

    #[tokio::test]
    async fn verify_shuffled_does_not_starve_backup_provider_budget() {
        let selector = DecisionSelector::new(
            vec![Arc::new(SlowShuffle), Arc::new(Fixed("second", 0.9))],
            Duration::from_millis(200),
            0.7,
        )
        .unwrap();
        assert_eq!(selector.select(&request()).await, Some("second"));
    }
}
