// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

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

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSourceKind {
    Http,
    Gemini,
    Typesafe,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionSourceConfig {
    pub kind: DecisionSourceKind,
    pub endpoint: String,
    pub model: Option<String>,
    /// An environment reference such as `${DECISIONS_API_KEY}`.
    pub api_key: Option<String>,
}

impl std::fmt::Debug for DecisionSourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionSourceConfig")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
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

    /// Return a caller-supplied ID only when an eligible answer clears the confidence threshold.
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
            if let Ok(Ok(answer)) = timeout(remaining / slots, provider.decide(request)).await
                && (self.min_confidence..=1.0).contains(&answer.confidence)
                && let Some(choice) = request.choices.iter().find(|c| c.id == answer.choice)
            {
                return Some(choice.id.as_str());
            }
        }
        None
    }
}

/// Version 1 HTTP plugin: POST JSON `{version: 1, goal, context, choices: [{id, description}]}`
/// and return `{version: 1, choice, confidence}`. `context` maps strings to strings, `choice`
/// is a supplied ID, and `confidence` is its estimated probability from zero to one.
struct HttpDecisionProvider {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    wire: DecisionSourceKind,
    model: Option<String>,
    credential: Option<HeaderValue>,
}

impl HttpDecisionProvider {
    fn from_source(source: &DecisionSourceConfig) -> Result<Self, ()> {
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
            && (source.api_key.is_none() || !source.model.as_deref().is_some_and(nonempty_bounded))
        {
            return Err(());
        }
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
        })
    }

    fn payload(&self, request: &DecisionRequest) -> Value {
        if matches!(self.wire, DecisionSourceKind::Http) {
            return json!({"version": HTTP_VERSION, "goal": request.goal,
                "context": request.context, "choices": request.choices});
        }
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

#[async_trait]
impl DecisionProvider for HttpDecisionProvider {
    async fn decide(&self, request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
        use DecisionError::{InvalidResponse, Unavailable};
        let body = serde_json::to_vec(&self.payload(request)).map_err(|_| Unavailable)?;
        if body.len() > MAX_HTTP_BYTES {
            return Err(Unavailable);
        }
        let mut post = self
            .client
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
            _ => {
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
                    DecisionSourceKind::Http => None,
                    DecisionSourceKind::Gemini => Some(HeaderValue::from_static("test-credential")),
                    DecisionSourceKind::Typesafe => {
                        Some(HeaderValue::from_static("Bearer test-credential"))
                    }
                },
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
}
