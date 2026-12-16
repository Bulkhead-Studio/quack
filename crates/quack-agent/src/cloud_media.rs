// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Live bounded cloud HTTP clients for `VisualProvider` and `AudioProvider` (`sounds.create`).
//!
//! Supported visual backends (`HttpVisualProvider`):
//! - Direct licensed photo URL / local proxy (`VisualBackend::DirectUrl`)
//! - Google Gemini Imagen (`VisualBackend::GeminiImagen`)
//! - OpenAI Images (`VisualBackend::OpenAiImages`)
//!
//! Supported audio backends (`HttpAudioProvider`):
//! - Direct licensed recording URL / local proxy (`AudioBackend::DirectUrl`)
//! - ElevenLabs Sound Effects (`AudioBackend::ElevenLabsSfx`)
//! - fal.ai SFX (`AudioBackend::FalAiSfx`)
//!
//! Safety & resource bounds:
//! - Strict 15 s HTTP timeout (configurable)
//! - Strict body caps: **10 MiB** for visuals, **6 MiB** for audio (checked on `Content-Length`
//!   and chunk-by-chunk during download)
//! - Cooperative cancellation check via optional `Arc<AtomicBool>` before & during streaming
//! - API keys are never logged or printed in `Debug`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use crate::decisions::{DecisionChoice, DecisionRequest, DecisionSelector};
use crate::sounds_pipeline::{
    AudioAsset, AudioProvider, MIN_VISUAL_HEIGHT, MIN_VISUAL_WIDTH, MediaFetchHint,
    SoundCreateFailure, VisualAsset, VisualProvider, encode_pcm16_wav, validate_audio_bytes,
    validate_visual_bytes,
};
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_CLOUD_MEDIA_TIMEOUT: Duration = Duration::from_secs(45);
pub const MAX_VISUAL_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB decoded image bytes
/// Base64 JSON responses expand binary payloads by ~1.33x plus metadata envelope.
const MAX_VISUAL_JSON_ENVELOPE_BYTES: usize = (MAX_VISUAL_BODY_BYTES * 4) / 3 + 512 * 1024;
pub const MAX_AUDIO_BODY_BYTES: usize = 6 * 1024 * 1024; // 6 MiB
/// Hard Nest-Hub-grade SFX duration bounds enforced during audio mastering.
pub const NEST_SFX_MIN_ACTIVE_SECS: f32 = 0.65;
pub const NEST_SFX_DEFAULT_TARGET_SECS: f32 = 3.2;
pub const NEST_SFX_MAX_SECS: f32 = 4.5;
pub const DEFAULT_WIKIMEDIA_API_ENDPOINT: &str = "https://commons.wikimedia.org/w/api.php";
pub const DEFAULT_INATURALIST_TAXA_ENDPOINT: &str = "https://api.inaturalist.org/v1/taxa";
pub const DEFAULT_OPENVERSE_AUDIO_ENDPOINT: &str = "https://api.openverse.org/v1/audio/";
pub const DEFAULT_FREESOUND_SEARCH_ENDPOINT: &str = "https://freesound.org/apiv2/search/text/";
pub const DEFAULT_ELEVENLABS_SFX_ENDPOINT: &str = "https://api.elevenlabs.io/v1/sound-generation";
pub const DEFAULT_FAL_SFX_ENDPOINT: &str = "https://fal.run/fal-ai/elevenlabs/sound-effects/v3";
pub const DEFAULT_GEMINI_IMAGEN_MODEL: &str = "imagen-3.0-generate-002";
pub const DEFAULT_GEMINI_IMAGE_MODEL: &str = "gemini-nano-banana-2.1";
pub const DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL: &str = "gemini-3.1-flash-lite-image";
pub const DEFAULT_VISUAL_CRITIC_MODEL: &str = "gemini-3.5-flash-lite";
const DEFAULT_GEMINI_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_millis(1500),
    Duration::from_millis(3500),
];
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const VISUAL_RECHECK_AFTER: Duration = Duration::from_secs(15 * 60);
const VISUAL_DEPLETED: &str = SoundCreateFailure::VisualCreditsDepleted.code();
const QUACK_MEDIA_USER_AGENT: &str = "ProjectQuack/1.0 (https://github.com/Guydada/quack)";

const BAD_WIKIMEDIA_VISUAL_TERMS: &[&str] = &[
    "diagram", "illustration", "drawing", "sketch", "cartoon", "logo", "symbol",
    "map", "chart", "disassembled", "parts", "exploded", "player", "playing",
    "musician", "singer", "performing", "concert", "museum", "statue", "toy",
    "plush", "skeleton", "skull", "dead", "carcass", "injured", "quills",
    "sign", "poster", "stamp", "coin", "sheet music", "mower", "lawnmower",
    "towel", "case", "repair",
];

const BAD_AUDIO_TERMS: &[&str] = &[
    "ll-q", "pronunciation", "spoken", "wiktionary", "wikipedia", "speech",
    "interview", "podcast", "lecture", "imitation", "impression", "human",
    "voice", "vocal", "mouth", "beatbox", "dubstep", "remix", "karaoke",
    "lyrics", "sine wave", "test tone",
];

/// Visual backend configuration for `HttpVisualProvider`.
#[derive(Clone)]
pub enum VisualBackend {
    /// GET `{endpoint}?subject=...&qualifier=...` returning raw image bytes or JSON `{url|b64_json}`.
    DirectUrl {
        endpoint: String,
        api_key: Option<String>,
        generated: bool,
    },
    /// Wikimedia Commons real licensed landscape photo search (`action=query&generator=search`).
    WikimediaSearch { endpoint: String },
    /// iNaturalist real wildlife/nature photo lookup (`/v1/taxa`).
    INaturalistSearch { endpoint: String },
    /// POST Gemini `:generateContent` image generation (`responseModalities: ["IMAGE"]`).
    GeminiGenerateImage {
        endpoint: String,
        api_key: String,
        model: String,
    },
    /// POST Gemini Imagen `:predict` endpoint with `x-goog-api-key`.
    GeminiImagen {
        endpoint: String,
        api_key: String,
        model: String,
    },
    /// POST OpenAI Images `/v1/images/generations` endpoint with `Authorization: Bearer`.
    OpenAiImages {
        endpoint: String,
        api_key: String,
        model: String,
    },
}

impl fmt::Debug for VisualBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectUrl {
                endpoint,
                generated,
                ..
            } => f
                .debug_struct("DirectUrl")
                .field("endpoint", endpoint)
                .field("generated", generated)
                .finish(),
            Self::WikimediaSearch { endpoint } => f
                .debug_struct("WikimediaSearch")
                .field("endpoint", endpoint)
                .finish(),
            Self::INaturalistSearch { endpoint } => f
                .debug_struct("INaturalistSearch")
                .field("endpoint", endpoint)
                .finish(),
            Self::GeminiGenerateImage {
                endpoint, model, ..
            } => f
                .debug_struct("GeminiGenerateImage")
                .field("endpoint", endpoint)
                .field("model", model)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::GeminiImagen {
                endpoint, model, ..
            } => f
                .debug_struct("GeminiImagen")
                .field("endpoint", endpoint)
                .field("model", model)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::OpenAiImages {
                endpoint, model, ..
            } => f
                .debug_struct("OpenAiImages")
                .field("endpoint", endpoint)
                .field("model", model)
                .field("api_key", &"<redacted>")
                .finish(),
        }
    }
}

fn build_cloud_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    ensure_rustls_crypto_provider();
    let allow_local_http = cfg!(test);
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many HTTP redirects");
        }
        if let Err(msg) = validate_cloud_url(attempt.url(), allow_local_http) {
            return attempt.error(msg);
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .user_agent(QUACK_MEDIA_USER_AGENT)
        .build()
        .map_err(|e| format!("init cloud HTTP client: {e}"))
}

fn validate_cloud_url(url: &reqwest::Url, allow_local_http: bool) -> Result<(), String> {
    let policy = crate::security::SsrfPolicy {
        scheme: if allow_local_http {
            crate::security::HttpSchemePolicy::HttpAndHttps
        } else {
            crate::security::HttpSchemePolicy::HttpsOnly
        },
        allow_loopback: allow_local_http,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: !allow_local_http,
        block_internal_tld: !allow_local_http,
        block_env_placeholders: false,
    };
    crate::security::validate_parsed_ssrf_url(url, policy).map_err(|e| e.to_string())
}

/// Validate a JSON-extracted cloud media download URL against SSRF targets.
pub fn validate_cloud_download_url(raw: &str, allow_local_http: bool) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| format!("invalid cloud download URL: {e}"))?;
    validate_cloud_url(&url, allow_local_http)?;
    Ok(url)
}

/// Preserve provider labels while stripping credentials and request parameters from source URLs.
pub(crate) fn sanitize_media_provenance(provenance: &str) -> String {
    let Some((before_scheme_end, _)) = provenance.split_once("://") else {
        return provenance.to_owned();
    };
    let url_start = before_scheme_end.rfind(':').map_or(0, |i| i + 1);
    let (prefix, raw_url) = provenance.split_at(url_start);
    let Ok(mut url) = reqwest::Url::parse(raw_url) else {
        return format!("{prefix}<invalid URL>");
    };
    if !url.has_host() || url.set_password(None).is_err() || url.set_username("").is_err() {
        return format!("{prefix}<invalid URL>");
    }
    url.set_query(None);
    url.set_fragment(None);
    format!("{prefix}{url}")
}

fn validate_direct_endpoint_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| format!("invalid direct endpoint URL: {e}"))?;
    let policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpsOrLoopbackHttp,
        allow_loopback: true,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: true,
        block_internal_tld: true,
        block_env_placeholders: false,
    };
    crate::security::validate_parsed_ssrf_url(&url, policy).map_err(|e| e.to_string())?;
    Ok(url)
}

fn validate_model_segment(model: &str) -> Result<&str, String> {
    let trimmed = model.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains("..")
        || trimmed.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '/' | '\\' | '?' | '#' | '&')
        })
    {
        return Err("invalid model path segment".into());
    }
    Ok(trimmed)
}

/// Bounded cloud HTTP visual provider (45 s default timeout, 10 MiB body cap, cancellation check).
#[derive(Debug)]
pub struct HttpVisualProvider {
    backend: VisualBackend,
    client: reqwest::Client,
    max_bytes: usize,
    cancel_flag: Option<Arc<AtomicBool>>,
    retry_delays: Vec<Duration>,
    api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
}

impl HttpVisualProvider {
    pub fn new(
        backend: VisualBackend,
        timeout: Option<Duration>,
        max_bytes: Option<usize>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self, String> {
        let client = build_cloud_http_client(timeout.unwrap_or(DEFAULT_CLOUD_MEDIA_TIMEOUT))
            .map_err(|e| format!("init HttpVisualProvider client: {e}"))?;
        Ok(Self {
            backend,
            client,
            max_bytes: max_bytes
                .unwrap_or(MAX_VISUAL_BODY_BYTES)
                .min(MAX_VISUAL_BODY_BYTES),
            cancel_flag,
            retry_delays: DEFAULT_GEMINI_RETRY_DELAYS.to_vec(),
            api_usage: None,
        })
    }

    pub fn with_api_usage(mut self, api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>) -> Self {
        self.api_usage = api_usage;
        self
    }

    #[cfg(test)]
    pub fn with_retry_delays<I: Into<Vec<Duration>>>(mut self, retry_delays: I) -> Self {
        self.retry_delays = retry_delays.into();
        self
    }

    pub fn direct_url(endpoint: impl Into<String>) -> Result<Self, String> {
        Self::new(
            VisualBackend::DirectUrl {
                endpoint: endpoint.into(),
                api_key: None,
                generated: false,
            },
            None,
            None,
            None,
        )
    }

    pub fn wikimedia_default() -> Result<Self, String> {
        Self::new(
            VisualBackend::WikimediaSearch {
                endpoint: DEFAULT_WIKIMEDIA_API_ENDPOINT.to_string(),
            },
            None,
            None,
            None,
        )
    }

    pub fn inaturalist_default() -> Result<Self, String> {
        Self::new(
            VisualBackend::INaturalistSearch {
                endpoint: DEFAULT_INATURALIST_TAXA_ENDPOINT.to_string(),
            },
            None,
            None,
            None,
        )
    }

    pub fn gemini_generate_image(
        api_key: impl Into<String>,
        model: Option<&str>,
    ) -> Result<Self, String> {
        let raw_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_IMAGE_MODEL);
        let m = validate_model_segment(raw_model)?.to_string();
        // Optional Vertex AI / ZDR endpoint override (validated against SSRF before use).
        let endpoint = if let Some(custom_base) = env_non_empty("QUACK_GEMINI_VISUAL_ENDPOINT") {
            let trimmed = custom_base.trim_end_matches('/');
            let full = if trimmed.contains(":generateContent") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/models/{m}:generateContent")
            };
            validate_direct_endpoint_url(&full)?;
            full
        } else {
            format!("https://generativelanguage.googleapis.com/v1beta/models/{m}:generateContent")
        };
        Self::new(
            VisualBackend::GeminiGenerateImage {
                endpoint,
                api_key: api_key.into(),
                model: m,
            },
            None,
            None,
            None,
        )
    }

    pub fn gemini_imagen(api_key: impl Into<String>, model: Option<&str>) -> Result<Self, String> {
        let raw_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_IMAGEN_MODEL);
        let m = validate_model_segment(raw_model)?.to_string();
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{m}:predict"
        );
        Self::new(
            VisualBackend::GeminiImagen {
                endpoint,
                api_key: api_key.into(),
                model: m,
            },
            None,
            None,
            None,
        )
    }

    fn check_cancelled(&self) -> Result<(), String> {
        if self
            .cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
        {
            return Err("cancelled".into());
        }
        Ok(())
    }
}

impl HttpVisualProvider {
    async fn fetch_visual_inner(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
    ) -> Result<VisualAsset, String> {
        self.check_cancelled()?;
        let prompt = hint
            .generation_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| build_visual_prompt(subject, qualifier));
        let search_subject = hint
            .search_query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(subject);

        match &self.backend {
            VisualBackend::DirectUrl {
                endpoint,
                api_key,
                generated,
            } => {
                let validated = validate_direct_endpoint_url(endpoint)?;
                let mut req = self.client.get(validated).query(&[
                    ("subject", subject),
                    ("qualifier", qualifier.unwrap_or("")),
                ]);
                if let Some(key) = api_key {
                    req = req.bearer_auth(key);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| format!("visual HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    check_visual_credits(resp.status())?;
                    return Err(format!("visual HTTP status {}", resp.status()));
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body =
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;

                if content_type.contains("application/json") {
                    let v: Value = serde_json::from_slice(&body)
                        .map_err(|e| format!("visual JSON decode: {e}"))?;
                    let bytes = extract_image_bytes_from_json(
                        &self.client,
                        &v,
                        self.max_bytes,
                        self.cancel_flag.as_deref(),
                    )
                    .await?;
                    return Ok(VisualAsset {
                        extension: detect_image_extension(&bytes).to_string(),
                        bytes,
                        generated: *generated,
                        provenance: sanitize_media_provenance(&format!("http-direct:{endpoint}")),
                    });
                }

                Ok(VisualAsset {
                    extension: detect_image_extension(&body).to_string(),
                    bytes: body,
                    generated: *generated,
                    provenance: sanitize_media_provenance(&format!("http-direct:{endpoint}")),
                })
            }
            VisualBackend::WikimediaSearch { endpoint } => {
                let query = if hint.search_query.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                    format!("{search_subject} filetype:bitmap")
                } else {
                    match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                        Some(q) => format!("{subject} {q} filetype:bitmap"),
                        None => format!("{subject} filetype:bitmap"),
                    }
                };
                let resp = self
                    .client
                    .get(endpoint)
                    .query(&[
                        ("action", "query"),
                        ("generator", "search"),
                        ("gsrnamespace", "6"),
                        ("gsrsearch", query.as_str()),
                        ("gsrlimit", "15"),
                        ("prop", "imageinfo"),
                        ("iiprop", "url|size|mime"),
                        ("format", "json"),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("Wikimedia visual search HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Wikimedia visual search HTTP {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, 2 * 1024 * 1024, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("Wikimedia visual JSON decode: {e}"))?;
                let urls = pick_wikimedia_landscape_image_urls(&v, 5);
                if urls.is_empty() {
                    return Err(format!(
                        "Wikimedia Commons found no >=1280x800 landscape photo for '{subject}'"
                    ));
                }
                let mut last_err = String::new();
                for url in urls {
                    self.check_cancelled()?;
                    let validated = match validate_cloud_download_url(&url, cfg!(test)) {
                        Ok(u) => u,
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    let img_resp = match self.client.get(validated).send().await {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            last_err = format!("Wikimedia image download HTTP {}", r.status());
                            continue;
                        }
                        Err(e) => {
                            last_err = format!("Wikimedia image download error: {e}");
                            continue;
                        }
                    };
                    let raw = match read_bounded_body(
                        img_resp,
                        self.max_bytes,
                        self.cancel_flag.as_deref(),
                    )
                    .await
                    {
                        Ok(b) => b,
                        Err(e) if e == "cancelled" => return Err(e),
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    if let Err(e) = reject_line_art_or_white_cutout(&raw) {
                        last_err = e;
                        continue;
                    }
                    let normalized = match normalize_generated_landscape_16_10(&raw) {
                        Ok(b) => b,
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    return Ok(VisualAsset {
                        extension: "jpg".to_string(),
                        bytes: normalized,
                        generated: false,
                        provenance: sanitize_media_provenance(&format!("wikimedia-commons:{url}")),
                    });
                }
                Err(if last_err.is_empty() {
                    format!("Wikimedia Commons candidates failed for '{subject}'")
                } else {
                    last_err
                })
            }
            VisualBackend::INaturalistSearch { endpoint } => {
                if qualifier.map(str::trim).is_some_and(|q| !q.is_empty()) {
                    return Err("iNaturalist lookup skipped for qualified scene".into());
                }
                let resp = self
                    .client
                    .get(endpoint)
                    .query(&[("q", search_subject), ("per_page", "5"), ("is_active", "true")])
                    .send()
                    .await
                    .map_err(|e| format!("iNaturalist HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("iNaturalist HTTP {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, 2 * 1024 * 1024, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("iNaturalist JSON decode: {e}"))?;
                let urls = pick_inaturalist_photo_urls(&v, 5);
                if urls.is_empty() {
                    return Err(format!("iNaturalist found no photo for '{subject}'"));
                }
                let mut last_err = String::new();
                for url in urls {
                    self.check_cancelled()?;
                    let validated = match validate_cloud_download_url(&url, cfg!(test)) {
                        Ok(u) => u,
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    let img_resp = match self.client.get(validated).send().await {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            last_err = format!("iNaturalist image download HTTP {}", r.status());
                            continue;
                        }
                        Err(e) => {
                            last_err = format!("iNaturalist image download error: {e}");
                            continue;
                        }
                    };
                    let raw = match read_bounded_body(
                        img_resp,
                        self.max_bytes,
                        self.cancel_flag.as_deref(),
                    )
                    .await
                    {
                        Ok(b) => b,
                        Err(e) if e == "cancelled" => return Err(e),
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    let normalized = match normalize_generated_landscape_16_10(&raw) {
                        Ok(b) => b,
                        Err(e) => {
                            last_err = e;
                            continue;
                        }
                    };
                    return Ok(VisualAsset {
                        extension: "jpg".to_string(),
                        bytes: normalized,
                        generated: false,
                        provenance: sanitize_media_provenance(&format!("inaturalist:{url}")),
                    });
                }
                Err(if last_err.is_empty() {
                    format!("iNaturalist candidates failed for '{subject}'")
                } else {
                    last_err
                })
            }
            VisualBackend::GeminiGenerateImage {
                endpoint,
                api_key,
                model,
            } => {
                let safe_prompt =
                    crate::policy::sanitize_for_cloud_visual(&prompt, &hint.blocked_pii_names)?;
                self.fetch_gemini_generate_image(
                    endpoint,
                    api_key,
                    model,
                    subject,
                    qualifier,
                    &safe_prompt,
                    hint.reference_image_bytes.as_deref(),
                    &hint.blocked_pii_names,
                )
                .await
            }
            VisualBackend::GeminiImagen {
                endpoint,
                api_key,
                model,
            } => {
                if hint.reference_image_bytes.is_some() {
                    return Err("Gemini Imagen :predict does not support reference-image remixing".into());
                }
                let safe_prompt =
                    crate::policy::sanitize_for_cloud_visual(&prompt, &hint.blocked_pii_names)?;
                self.fetch_gemini_imagen(
                    endpoint,
                    api_key,
                    model,
                    subject,
                    qualifier,
                    &safe_prompt,
                    &hint.blocked_pii_names,
                )
                .await
            }
            VisualBackend::OpenAiImages {
                endpoint,
                api_key,
                model,
            } => {
                if hint.reference_image_bytes.is_some() {
                    return Err("OpenAI /images/generations does not support reference-image remixing".into());
                }
                let safe_prompt =
                    crate::policy::sanitize_for_cloud_visual(&prompt, &hint.blocked_pii_names)?;
                // `gpt-image-*` models return base64 natively and reject `response_format: "b64_json"`.
                let mut payload = json!({
                    "model": model,
                    "prompt": safe_prompt,
                    "size": "1536x1024",
                });
                if !model.to_ascii_lowercase().starts_with("gpt-image") {
                    payload["response_format"] = json!("b64_json");
                }
                let mut attempt = 0usize;
                let body = loop {
                    self.check_cancelled()?;
                    let resp = match self
                        .client
                        .post(endpoint)
                        .bearer_auth(api_key)
                        .json(&payload)
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) if is_transient_reqwest_error(&e) && attempt < self.retry_delays.len() => {
                            let delay = self.retry_delays[attempt];
                            sleep_with_cancel(delay, self.cancel_flag.as_deref()).await?;
                            attempt += 1;
                            continue;
                        }
                        Err(e) => return Err(format!("OpenAI Images HTTP error: {}", e.without_url())),
                    };
                    let status = resp.status();
                    if !status.is_success() {
                        let snippet = read_bounded_error_snippet(
                            resp,
                            MAX_ERROR_BODY_BYTES,
                            self.cancel_flag.as_deref(),
                        )
                        .await?;
                        if is_transient_http_status(status) && attempt < self.retry_delays.len() {
                            let delay = self.retry_delays[attempt];
                            sleep_with_cancel(delay, self.cancel_flag.as_deref()).await?;
                            attempt += 1;
                            continue;
                        }
                        let msg = if snippet.is_empty() {
                            format!("OpenAI Images HTTP status {status}")
                        } else {
                            format!("OpenAI Images HTTP status {status}: {snippet}")
                        };
                        return Err(msg);
                    }
                    let envelope_cap = MAX_VISUAL_JSON_ENVELOPE_BYTES.max(self.max_bytes);
                    break read_bounded_body(resp, envelope_cap, self.cancel_flag.as_deref()).await?;
                };
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("OpenAI Images JSON decode: {e}"))?;
                let openai_usage = v
                    .get("usage")
                    .and_then(crate::api_usage::TurnTokenUsage::from_openai_image_usage)
                    .unwrap_or_default();
                let raw_bytes = extract_image_bytes_from_json(
                    &self.client,
                    &v,
                    self.max_bytes,
                    self.cancel_flag.as_deref(),
                )
                .await?;
                let bytes = normalize_generated_landscape_16_10(&raw_bytes)?;
                if let Some(ref store) = self.api_usage {
                    store.record(crate::api_usage::ApiUsageEvent::new(
                        "openai",
                        model,
                        crate::api_usage::UsageModality::ImageGen,
                        openai_usage,
                        0,
                        1,
                    ));
                }
                Ok(VisualAsset {
                    extension: "jpg".to_string(),
                    bytes,
                    generated: true,
                    provenance: format!("openai-images:{model}"),
                })
            }
        }
    }
}

#[async_trait]
impl VisualProvider for HttpVisualProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_inner(subject, qualifier, &MediaFetchHint::default())
            .await
    }

    async fn fetch_visual_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        self.fetch_visual_inner(subject, qualifier, hint).await
    }
}

fn is_transient_http_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() == 429 || matches!(status.as_u16(), 500 | 502 | 503 | 504)
}

fn is_transient_reqwest_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_body() || err.is_request()
}

fn is_transient_body_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("timed out")
        || low.contains("reset")
        || low.contains("closed")
        || low.contains("broken pipe")
        || low.contains("eof")
}

/// Strict provider-side safety thresholds (`BLOCK_LOW_AND_ABOVE`) sent on every Gemini visual call.
pub(crate) fn gemini_safety_settings() -> Value {
    json!([
        { "category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_LOW_AND_ABOVE" },
        { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_LOW_AND_ABOVE" },
        { "category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_LOW_AND_ABOVE" },
        { "category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "BLOCK_LOW_AND_ABOVE" },
        { "category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "BLOCK_LOW_AND_ABOVE" }
    ])
}

fn is_safety_or_no_image_reason(reason: Option<&str>) -> bool {
    let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let upper = r.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "IMAGE_SAFETY"
            | "SAFETY"
            | "NO_IMAGE"
            | "PROHIBITED_CONTENT"
            | "IMAGE_PROHIBITED_CONTENT"
            | "BLOCKLIST"
            | "IMAGE_OTHER"
            | "STOP"
            | "OTHER"
            | "RECITATION"
            | "MAX_TOKENS"
    ) || upper.contains("SAFETY")
        || upper.contains("NO_IMAGE")
        || upper.contains("PROHIBITED")
}

fn error_body_mentions_unsupported_image_config(snippet: &str) -> bool {
    let low = snippet.to_ascii_lowercase();
    low.contains("imagesize")
        || low.contains("image_size")
        || low.contains("imageconfig")
        || low.contains("image_config")
        || low.contains("unknown name")
}

fn error_body_mentions_safety(snippet: &str) -> bool {
    let upper = snippet.to_ascii_uppercase();
    upper.contains("IMAGE_SAFETY")
        || upper.contains("SAFETY")
        || upper.contains("PROHIBITED")
        || upper.contains("NO_IMAGE")
}

async fn sleep_with_cancel(delay: Duration, cancel_flag: Option<&AtomicBool>) -> Result<(), String> {
    if delay.is_zero() {
        return Ok(());
    }
    let slice = Duration::from_millis(25);
    let mut remaining = delay;
    while !remaining.is_zero() {
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("cancelled".into());
        }
        let step = remaining.min(slice);
        tokio::time::sleep(step).await;
        remaining = remaining.saturating_sub(step);
    }
    if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
        return Err("cancelled".into());
    }
    Ok(())
}

// Only a transport status may open the credit cooldown. Provider bodies can echo
// a subject, a credential, or an unrelated status (including a safety retry cue).
fn check_visual_credits(status: reqwest::StatusCode) -> Result<(), String> {
    if status == reqwest::StatusCode::PAYMENT_REQUIRED {
        return Err(VISUAL_DEPLETED.into());
    }
    Ok(())
}

async fn read_bounded_error_snippet(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<String, String> {
    check_visual_credits(resp.status())?;
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    while buf.len() < max_bytes {
        let Ok(Some(chunk)) = resp.chunk().await else {
            break;
        };
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("cancelled".into());
        }
        let remain = max_bytes - buf.len();
        buf.extend_from_slice(&chunk[..chunk.len().min(remain)]);
    }
    if buf.is_empty() {
        return Ok(String::new());
    }
    if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
        let msg = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str));
        let status = v.pointer("/error/status").and_then(Value::as_str);
        if let Some(msg) = msg {
            let clean: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut end = clean.len().min(320);
            while !clean.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(match status {
                Some(st) if !st.trim().is_empty() => format!("{st}: {}", &clean[..end]),
                _ => clean[..end].to_string(),
            });
        }
    }
    let lossy = String::from_utf8_lossy(&buf);
    let clean: String = lossy.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end = clean.len().min(320);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    Ok(clean[..end].to_string())
}

fn replace_ascii_case_insensitive(text: &str, needle_lower_ascii: &str, replacement: &str) -> String {
    debug_assert!(needle_lower_ascii.is_ascii());
    let mut out = String::with_capacity(text.len());
    let lower = text.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(needle_lower_ascii) {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = start + needle_lower_ascii.len();
    }
    out.push_str(&text[cursor..]);
    out
}

pub(crate) fn scrub_visual_prompt(prompt: &str) -> String {
    let s = replace_ascii_case_insensitive(
        prompt,
        "national-geographic-grade",
        "editorial wildlife and nature",
    );
    let s = replace_ascii_case_insensitive(
        &s,
        "national geographic",
        "editorial wildlife and nature",
    );
    replace_ascii_case_insensitive(&s, "kid-recognizable", "immediately recognizable")
}

fn build_gentle_storybook_visual_prompt(
    subject: &str,
    qualifier: Option<&str>,
    blocked_pii_names: &[String],
) -> Result<String, String> {
    let raw_scene = match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => format!("{subject} {q}"),
        None => subject.to_string(),
    };
    let scene = crate::policy::sanitize_for_cloud_visual(&raw_scene, blocked_pii_names)?;
    Ok(format!(
        "Warm, gentle family-safe storybook illustration of a {scene} in a calm natural setting, soft pastel morning light, centered wide 16:9 composition with generous seamless surrounding background, wholesome children's picture book art style, NO split panels, NO vertical seam lines, NO black letterbox bars, no text, no watermarks"
    ))
}

enum GeminiAttemptOutcome {
    Success(VisualAsset),
    SafetyOrNoImage { reason: String },
}

impl HttpVisualProvider {
    #[allow(clippy::too_many_arguments)]
    async fn run_gemini_with_retry<'a, F, Fut>(
        &'a self,
        backend_label: &str,
        model: &str,
        subject: &str,
        qualifier: Option<&str>,
        raw_prompt: &str,
        blocked_pii_names: &[String],
        mut attempt_fn: F,
    ) -> Result<VisualAsset, String>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<GeminiAttemptOutcome, (bool, String)>> + Send + 'a,
    {
        let mut active_prompt = scrub_visual_prompt(raw_prompt);
        let mut safety_retried = false;

        loop {
            let mut attempt = 0usize;
            let outcome = loop {
                self.check_cancelled()?;
                match attempt_fn(active_prompt.clone()).await {
                    Ok(res) => break Ok(res),
                    Err((transient, _)) if transient && attempt < self.retry_delays.len() => {
                        let delay = self.retry_delays[attempt];
                        tracing::warn!(
                            backend = backend_label,
                            attempt = attempt + 1,
                            delay_ms = delay.as_millis() as u64,
                            "Gemini visual generation transient failure; retrying"
                        );
                        sleep_with_cancel(delay, self.cancel_flag.as_deref()).await?;
                        attempt += 1;
                    }
                    Err((_, err)) => break Err(err),
                }
            };

            match outcome {
                Ok(GeminiAttemptOutcome::Success(asset)) => return Ok(asset),
                Ok(GeminiAttemptOutcome::SafetyOrNoImage { reason }) => {
                    tracing::warn!(
                        backend = backend_label,
                        safety_retried,
                        "Gemini visual generation blocked/no image"
                    );
                    if !safety_retried {
                        safety_retried = true;
                        active_prompt = build_gentle_storybook_visual_prompt(
                            subject,
                            qualifier,
                            blocked_pii_names,
                        )?;
                        continue;
                    }
                    return Err(format!("{backend_label} ({model}) {reason}"));
                }
                Err(err) => {
                    if !safety_retried && error_body_mentions_safety(&err) {
                        tracing::warn!(
                            backend = backend_label,
                            "Gemini visual generation safety error; retrying once with gentle storybook prompt"
                        );
                        safety_retried = true;
                        active_prompt = build_gentle_storybook_visual_prompt(
                            subject,
                            qualifier,
                            blocked_pii_names,
                        )?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_gemini_generate_image(
        &self,
        endpoint: &str,
        api_key: &str,
        model: &str,
        subject: &str,
        qualifier: Option<&str>,
        raw_prompt: &str,
        reference_image_bytes: Option<&[u8]>,
        blocked_pii_names: &[String],
    ) -> Result<VisualAsset, String> {
        let endpoint = endpoint.to_string();
        let api_key = api_key.to_string();
        let model_owned = model.to_string();
        let ref_inline = reference_image_bytes.map(|bytes| {
            let mime = match detect_image_extension(bytes) {
                "png" => "image/png",
                "webp" => "image/webp",
                _ => "image/jpeg",
            };
            (
                mime.to_string(),
                base64::engine::general_purpose::STANDARD.encode(bytes),
            )
        });
        let omit_image_size = Arc::new(AtomicBool::new(false));
        let envelope_cap = MAX_VISUAL_JSON_ENVELOPE_BYTES.max(self.max_bytes);
        self.run_gemini_with_retry(
            "Gemini Image",
            model,
            subject,
            qualifier,
            raw_prompt,
            blocked_pii_names,
            |prompt_text| {
            let endpoint = endpoint.clone();
            let api_key = api_key.clone();
            let model_owned = model_owned.clone();
            let ref_inline = ref_inline.clone();
            let omit_image_size = Arc::clone(&omit_image_size);
            async move {
                let mut parts = Vec::with_capacity(2);
                if let Some((mime, b64)) = &ref_inline {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": mime,
                            "data": b64
                        }
                    }));
                }
                parts.push(json!({ "text": prompt_text }));

                let image_cfg = if omit_image_size.load(Ordering::Acquire) {
                    json!({ "aspectRatio": "16:9" })
                } else {
                    json!({ "aspectRatio": "16:9", "imageSize": "1K" })
                };
                let payload = json!({
                    "contents": [{ "role": "user", "parts": parts }],
                    "safetySettings": gemini_safety_settings(),
                    "generationConfig": {
                        "responseModalities": ["IMAGE", "TEXT"],
                        "imageConfig": image_cfg
                    }
                });
                let resp = self
                    .client
                    .post(&endpoint)
                    .header("x-goog-api-key", &api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        (
                            is_transient_reqwest_error(&e),
                            format!("Gemini Image HTTP error: {}", e.without_url()),
                        )
                    })?;
                let status = resp.status();
                if !status.is_success() {
                    let snippet = read_bounded_error_snippet(
                        resp,
                        MAX_ERROR_BODY_BYTES,
                        self.cancel_flag.as_deref(),
                    )
                    .await
                    .map_err(|e| (false, e))?;
                    let msg = if snippet.is_empty() {
                        format!("Gemini Image HTTP status {status}")
                    } else {
                        format!("Gemini Image HTTP status {status}: {snippet}")
                    };
                    // Self-heal models that reject `imageSize: "1K"` with HTTP 400 INVALID_ARGUMENT.
                    if status.as_u16() == 400
                        && !omit_image_size.load(Ordering::Acquire)
                        && error_body_mentions_unsupported_image_config(&snippet)
                    {
                        omit_image_size.store(true, Ordering::Release);
                        return Err((true, msg));
                    }
                    return Err((is_transient_http_status(status), msg));
                }
                let body = read_bounded_body(resp, envelope_cap, self.cancel_flag.as_deref())
                    .await
                    .map_err(|e| (is_transient_body_error(&e), e))?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| (false, format!("Gemini Image JSON decode: {e}")))?;
                let parsed_usage = v
                    .get("usageMetadata")
                    .or_else(|| v.get("usage_metadata"))
                    .and_then(crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata);

                let block_reason = v.pointer("/promptFeedback/blockReason").and_then(Value::as_str);
                let finish_reason = v.pointer("/candidates/0/finishReason").and_then(Value::as_str);
                let finish_message = v.pointer("/candidates/0/finishMessage").and_then(Value::as_str);

                // Honor explicit safety/policy blocks BEFORE reading any inline image bytes.
                let is_explicit_safety_block = |r: Option<&str>| -> bool {
                    r.map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some_and(|s| {
                            let up = s.to_ascii_uppercase();
                            matches!(
                                up.as_str(),
                                "SAFETY"
                                    | "IMAGE_SAFETY"
                                    | "PROHIBITED_CONTENT"
                                    | "IMAGE_PROHIBITED_CONTENT"
                                    | "BLOCKLIST"
                                    | "SPII"
                                    | "RECITATION"
                            ) || up.contains("SAFETY")
                                || up.contains("PROHIBITED")
                        })
                };
                if is_explicit_safety_block(block_reason) || is_explicit_safety_block(finish_reason)
                {
                    let detail = [
                        block_reason.map(|r| format!("blockReason={r}")),
                        finish_reason.map(|r| format!("finishReason={r}")),
                        finish_message
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|m| format!("finishMessage={m}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(", ");
                    return Ok(GeminiAttemptOutcome::SafetyOrNoImage {
                        reason: format!("safety block ({detail})"),
                    });
                }

                let b64 = v
                    .pointer("/candidates/0/content/parts")
                    .and_then(Value::as_array)
                    .and_then(|parts| {
                        parts.iter().find_map(|p| {
                            p.pointer("/inlineData/data")
                                .or_else(|| p.pointer("/inline_data/data"))
                                .and_then(Value::as_str)
                        })
                    });
                let Some(b64) = b64 else {
                    let detail = [
                        block_reason.map(|r| format!("blockReason={r}")),
                        finish_reason.map(|r| format!("finishReason={r}")),
                        finish_message
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|m| format!("finishMessage={m}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(", ");
                    let reason = if detail.is_empty() {
                        "response missing inlineData.data".to_string()
                    } else {
                        format!("response missing inlineData.data ({detail})")
                    };
                    // Any 200 OK without image bytes (including text-fallback `finishReason=STOP`)
                    // triggers the bounded 1-shot gentle-storybook prompt retry.
                    if block_reason.is_none() && finish_reason.is_none()
                        || is_safety_or_no_image_reason(block_reason)
                        || is_safety_or_no_image_reason(finish_reason)
                    {
                        return Ok(GeminiAttemptOutcome::SafetyOrNoImage { reason });
                    }
                    return Err((false, format!("Gemini Image {reason}")));
                };
                let raw_bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| (false, format!("Gemini Image base64 decode: {e}")))?;
                if raw_bytes.len() > self.max_bytes {
                    return Err((
                        false,
                        format!(
                            "Gemini Image decoded image exceeds {} bytes cap",
                            self.max_bytes
                        ),
                    ));
                }
                let bytes = normalize_generated_landscape_16_10(&raw_bytes)
                    .map_err(|e| (false, e))?;
                if let Some(ref store) = self.api_usage {
                    store.record(crate::api_usage::ApiUsageEvent::new(
                        "gemini",
                        &model_owned,
                        crate::api_usage::UsageModality::ImageGen,
                        parsed_usage.unwrap_or_default(),
                        0,
                        1,
                    ));
                }
                Ok(GeminiAttemptOutcome::Success(VisualAsset {
                    extension: "jpg".into(),
                    bytes,
                    generated: true,
                    provenance: format!("gemini-image:{model_owned}"),
                }))
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_gemini_imagen(
        &self,
        endpoint: &str,
        api_key: &str,
        model: &str,
        subject: &str,
        qualifier: Option<&str>,
        raw_prompt: &str,
        blocked_pii_names: &[String],
    ) -> Result<VisualAsset, String> {
        let endpoint = endpoint.to_string();
        let api_key = api_key.to_string();
        let model_owned = model.to_string();
        let envelope_cap = MAX_VISUAL_JSON_ENVELOPE_BYTES.max(self.max_bytes);
        self.run_gemini_with_retry(
            "Gemini Imagen",
            model,
            subject,
            qualifier,
            raw_prompt,
            blocked_pii_names,
            |prompt_text| {
            let endpoint = endpoint.clone();
            let api_key = api_key.clone();
            let model_owned = model_owned.clone();
            async move {
                let payload = json!({
                    "instances": [{ "prompt": prompt_text }],
                    "parameters": {
                        "sampleCount": 1,
                        "aspectRatio": "16:9"
                    }
                });
                let resp = self
                    .client
                    .post(&endpoint)
                    .header("x-goog-api-key", &api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        (
                            is_transient_reqwest_error(&e),
                            format!("Gemini Imagen HTTP error: {}", e.without_url()),
                        )
                    })?;
                let status = resp.status();
                if !status.is_success() {
                    let snippet = read_bounded_error_snippet(
                        resp,
                        MAX_ERROR_BODY_BYTES,
                        self.cancel_flag.as_deref(),
                    )
                    .await
                    .map_err(|e| (false, e))?;
                    let msg = if snippet.is_empty() {
                        format!("Gemini Imagen HTTP status {status}")
                    } else {
                        format!("Gemini Imagen HTTP status {status}: {snippet}")
                    };
                    return Err((is_transient_http_status(status), msg));
                }
                let body = read_bounded_body(resp, envelope_cap, self.cancel_flag.as_deref())
                    .await
                    .map_err(|e| (is_transient_body_error(&e), e))?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| (false, format!("Gemini Imagen JSON decode: {e}")))?;
                let rai_reason = v
                    .pointer("/predictions/0/raiFilteredReason")
                    .or_else(|| v.pointer("/generatedImages/0/raiFilteredReason"))
                    .and_then(Value::as_str);
                let block_reason = v.pointer("/promptFeedback/blockReason").and_then(Value::as_str);
                let b64 = v
                    .pointer("/predictions/0/bytesBase64Encoded")
                    .or_else(|| v.pointer("/generatedImages/0/image/imageBytes"))
                    .and_then(Value::as_str);
                let Some(b64) = b64 else {
                    let detail = [
                        rai_reason.map(|r| format!("raiFilteredReason={r}")),
                        block_reason.map(|r| format!("blockReason={r}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(", ");
                    let reason = if detail.is_empty() {
                        "response missing image base64".to_string()
                    } else {
                        format!("response missing image base64 ({detail})")
                    };
                    if rai_reason.is_some() || is_safety_or_no_image_reason(block_reason) {
                        return Ok(GeminiAttemptOutcome::SafetyOrNoImage { reason });
                    }
                    return Err((false, format!("Gemini Imagen {reason}")));
                };
                let raw_bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| (false, format!("Gemini Imagen base64 decode: {e}")))?;
                if raw_bytes.len() > self.max_bytes {
                    return Err((
                        false,
                        format!(
                            "Gemini Imagen decoded image exceeds {} bytes cap",
                            self.max_bytes
                        ),
                    ));
                }
                let bytes = normalize_generated_landscape_16_10(&raw_bytes)
                    .map_err(|e| (false, e))?;
                if let Some(ref store) = self.api_usage {
                    store.record(crate::api_usage::ApiUsageEvent::new(
                        "gemini",
                        &model_owned,
                        crate::api_usage::UsageModality::ImageGen,
                        crate::api_usage::TurnTokenUsage::default(),
                        0,
                        1,
                    ));
                }
                Ok(GeminiAttemptOutcome::Success(VisualAsset {
                    extension: "jpg".into(),
                    bytes,
                    generated: true,
                    provenance: format!("gemini-imagen:{model_owned}"),
                }))
            }
        })
        .await
    }
}

/// Audio backend configuration for `HttpAudioProvider`.
#[derive(Clone)]
pub enum AudioBackend {
    /// GET `{endpoint}?subject=...&qualifier=...` returning raw WAV/Ogg bytes or JSON `{audio_url|audio_base64}`.
    DirectUrl {
        endpoint: String,
        api_key: Option<String>,
        generated: bool,
    },
    /// Keyless Openverse open-licensed audio search (indexes Freesound OGG/WAV recordings).
    OpenverseAudioSearch { endpoint: String },
    /// Freesound.org API v2 real field-recording lookup (`Authorization: Token <api_key>`).
    FreesoundSearch { endpoint: String, api_key: String },
    /// Wikimedia Commons real Ogg/WAV field-recording search (`action=query&generator=search`).
    WikimediaAudioSearch { endpoint: String },
    /// POST ElevenLabs Sound Effects `/v1/sound-generation` with `xi-api-key`.
    /// Requests PCM16 (`output_format=pcm_24000`) and wraps raw PCM bytes in a RIFF/WAVE header.
    ElevenLabsSfx {
        endpoint: String,
        api_key: String,
        duration_seconds: f32,
    },
    /// POST fal.ai SFX endpoint with `Authorization: Key <api_key>`.
    FalAiSfx {
        endpoint: String,
        api_key: String,
        duration_seconds: f32,
    },
}

impl fmt::Debug for AudioBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectUrl {
                endpoint,
                generated,
                ..
            } => f
                .debug_struct("DirectUrl")
                .field("endpoint", endpoint)
                .field("generated", generated)
                .finish(),
            Self::OpenverseAudioSearch { endpoint } => f
                .debug_struct("OpenverseAudioSearch")
                .field("endpoint", endpoint)
                .finish(),
            Self::FreesoundSearch { endpoint, .. } => f
                .debug_struct("FreesoundSearch")
                .field("endpoint", endpoint)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::WikimediaAudioSearch { endpoint } => f
                .debug_struct("WikimediaAudioSearch")
                .field("endpoint", endpoint)
                .finish(),
            Self::ElevenLabsSfx {
                endpoint,
                duration_seconds,
                ..
            } => f
                .debug_struct("ElevenLabsSfx")
                .field("endpoint", endpoint)
                .field("duration_seconds", duration_seconds)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::FalAiSfx {
                endpoint,
                duration_seconds,
                ..
            } => f
                .debug_struct("FalAiSfx")
                .field("endpoint", endpoint)
                .field("duration_seconds", duration_seconds)
                .field("api_key", &"<redacted>")
                .finish(),
        }
    }
}

/// Bounded cloud HTTP audio provider (15 s timeout, 6 MiB body cap, cancellation check).
#[derive(Debug)]
pub struct HttpAudioProvider {
    backend: AudioBackend,
    client: reqwest::Client,
    max_bytes: usize,
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl HttpAudioProvider {
    pub fn new(
        backend: AudioBackend,
        timeout: Option<Duration>,
        max_bytes: Option<usize>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self, String> {
        let client = build_cloud_http_client(timeout.unwrap_or(DEFAULT_CLOUD_MEDIA_TIMEOUT))
            .map_err(|e| format!("init HttpAudioProvider client: {e}"))?;
        Ok(Self {
            backend,
            client,
            max_bytes: max_bytes
                .unwrap_or(MAX_AUDIO_BODY_BYTES)
                .min(MAX_AUDIO_BODY_BYTES),
            cancel_flag,
        })
    }

    pub fn direct_url(endpoint: impl Into<String>) -> Result<Self, String> {
        Self::new(
            AudioBackend::DirectUrl {
                endpoint: endpoint.into(),
                api_key: None,
                generated: false,
            },
            None,
            None,
            None,
        )
    }

    pub fn openverse_audio_default() -> Result<Self, String> {
        Self::new(
            AudioBackend::OpenverseAudioSearch {
                endpoint: DEFAULT_OPENVERSE_AUDIO_ENDPOINT.to_string(),
            },
            None,
            None,
            None,
        )
    }

    pub fn freesound(api_key: impl Into<String>) -> Result<Self, String> {
        Self::new(
            AudioBackend::FreesoundSearch {
                endpoint: DEFAULT_FREESOUND_SEARCH_ENDPOINT.to_string(),
                api_key: api_key.into(),
            },
            None,
            None,
            None,
        )
    }

    pub fn wikimedia_audio_default() -> Result<Self, String> {
        Self::new(
            AudioBackend::WikimediaAudioSearch {
                endpoint: DEFAULT_WIKIMEDIA_API_ENDPOINT.to_string(),
            },
            None,
            None,
            None,
        )
    }

    pub fn elevenlabs_sfx(api_key: impl Into<String>, duration_seconds: f32) -> Result<Self, String> {
        Self::new(
            AudioBackend::ElevenLabsSfx {
                endpoint: format!("{DEFAULT_ELEVENLABS_SFX_ENDPOINT}?output_format=pcm_24000"),
                api_key: api_key.into(),
                duration_seconds,
            },
            None,
            None,
            None,
        )
    }

    fn is_cancelled(&self) -> bool {
        self.cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    async fn fetch_audio_inner(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        let cancelled = || cancelled() || self.is_cancelled();
        let result = tokio::select! {
            biased;
            _ = async {
                while !cancelled() {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            } => Err("cancelled".into()),
            result = self.fetch_audio_backend(subject, qualifier, hint, &cancelled) => result,
        };
        check_media_cancelled(&cancelled)?;
        result
    }

    async fn fetch_audio_backend(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        check_media_cancelled(cancelled)?;
        let prompt = hint
            .generation_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| build_audio_prompt(subject, qualifier));
        let search_subject = hint
            .search_query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(subject);

        match &self.backend {
            AudioBackend::DirectUrl {
                endpoint,
                api_key,
                generated,
            } => {
                let validated = validate_direct_endpoint_url(endpoint)?;
                let mut req = self.client.get(validated).query(&[
                    ("subject", subject),
                    ("qualifier", qualifier.unwrap_or("")),
                ]);
                if let Some(key) = api_key {
                    req = req.bearer_auth(key);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| format!("audio HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("audio HTTP status {}", resp.status()));
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body =
                    read_bounded_body_until(resp, self.max_bytes, cancelled).await?;

                if content_type.contains("application/json") {
                    let v: Value = serde_json::from_slice(&body)
                        .map_err(|e| format!("audio JSON decode: {e}"))?;
                    let bytes = extract_audio_bytes_from_json(
                        &self.client,
                        &v,
                        self.max_bytes,
                        cancelled,
                    )
                    .await?;
                    return Ok(AudioAsset {
                        bytes,
                        generated: *generated,
                        provenance: sanitize_media_provenance(&format!("http-direct:{endpoint}")),
                    });
                }

                Ok(AudioAsset {
                    bytes: body,
                    generated: *generated,
                    provenance: sanitize_media_provenance(&format!("http-direct:{endpoint}")),
                })
            }
            AudioBackend::OpenverseAudioSearch { endpoint } => {
                let queries = build_audio_search_queries(
                    subject,
                    qualifier,
                    hint.search_query.as_deref(),
                );
                let mut last_err = String::new();
                for query in &queries {
                    check_media_cancelled(cancelled)?;
                    let resp = match self
                        .client
                        .get(endpoint)
                        .query(&[
                            ("q", query.as_str()),
                            ("license_type", "commercial,modification"),
                            ("mature", "false"),
                            ("page_size", "20"),
                        ])
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            last_err = format!("Openverse audio HTTP status {} for '{query}'", r.status());
                            continue;
                        }
                        Err(e) => {
                            last_err = format!("Openverse audio HTTP error: {e}");
                            continue;
                        }
                    };
                    let body =
                        match read_bounded_body_until(resp, 1024 * 1024, cancelled).await
                        {
                            Ok(b) => b,
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                    let v: Value = match serde_json::from_slice(&body) {
                        Ok(val) => val,
                        Err(e) => {
                            last_err = format!("Openverse audio JSON decode: {e}");
                            continue;
                        }
                    };
                    let candidates = pick_openverse_audio_urls(&v, query, 5, cancelled)?;
                    if candidates.is_empty() {
                        last_err = format!("Openverse found no matching audio for '{query}'");
                        continue;
                    }
                    for audio_url in candidates {
                        check_media_cancelled(cancelled)?;
                        let validated = match validate_cloud_download_url(&audio_url, cfg!(test)) {
                            Ok(u) => u,
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                        let audio_resp = match self.client.get(validated).send().await {
                            Ok(r) if r.status().is_success() => r,
                            Ok(r) => {
                                last_err = format!("Openverse audio download HTTP {}", r.status());
                                continue;
                            }
                            Err(e) => {
                                last_err = format!("Openverse audio download error: {e}");
                                continue;
                            }
                        };
                        let raw = match read_bounded_body_until(
                            audio_resp,
                            self.max_bytes,
                            cancelled,
                        )
                        .await
                        {
                            Ok(b) => b,
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                        match normalize_audio_cancellable(raw, hint.target_duration_secs, cancelled) {
                            Ok(bytes) => {
                                return Ok(AudioAsset {
                                    bytes,
                                    generated: false,
                                    provenance: sanitize_media_provenance(&format!("openverse:{audio_url}")),
                                });
                            }
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = format!("Openverse audio master failed: {e}");
                            }
                        }
                    }
                }
                Err(if last_err.is_empty() {
                    format!(
                        "Openverse found no matching OGG/WAV/MP3/FLAC audio for '{subject}' (tried queries: {})",
                        queries.join(", ")
                    )
                } else {
                    format!("{last_err} (tried queries: {})", queries.join(", "))
                })
            }
            AudioBackend::FreesoundSearch { endpoint, api_key } => {
                let query = if hint.search_query.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                    search_subject.to_string()
                } else {
                    match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                        Some(q) => format!("{subject} {q}"),
                        None => subject.to_string(),
                    }
                };
                let resp = self
                    .client
                    .get(endpoint)
                    .header(reqwest::header::AUTHORIZATION, format!("Token {api_key}"))
                    .query(&[
                        ("query", query.as_str()),
                        ("fields", "id,name,duration,previews"),
                        ("filter", "duration:[0.8 TO 8.0]"),
                        ("page_size", "8"),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("Freesound HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Freesound HTTP status {}", resp.status()));
                }
                let body =
                    read_bounded_body_until(resp, 1024 * 1024, cancelled).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("Freesound JSON decode: {e}"))?;
                let preview_url = pick_freesound_ogg_url(&v, search_subject, cancelled)?
                    .ok_or_else(|| format!("Freesound found no matching Ogg preview for '{subject}'"))?;
                check_media_cancelled(cancelled)?;
                let validated = validate_cloud_download_url(&preview_url, cfg!(test))?;
                let audio_resp = self
                    .client
                    .get(validated)
                    .send()
                    .await
                    .map_err(|e| format!("Freesound preview download error: {e}"))?;
                if !audio_resp.status().is_success() {
                    return Err(format!("Freesound preview HTTP {}", audio_resp.status()));
                }
                let raw =
                    read_bounded_body_until(audio_resp, self.max_bytes, cancelled)
                        .await?;
                let bytes = normalize_audio_cancellable(raw, hint.target_duration_secs, cancelled)?;
                Ok(AudioAsset {
                    bytes,
                    generated: false,
                    provenance: sanitize_media_provenance(&format!("freesound:{preview_url}")),
                })
            }
            AudioBackend::WikimediaAudioSearch { endpoint } => {
                let queries = build_audio_search_queries(
                    subject,
                    qualifier,
                    hint.search_query.as_deref(),
                );
                let mut last_err = String::new();
                for query in &queries {
                    check_media_cancelled(cancelled)?;
                    let gsr = format!("{query} filetype:audio");
                    let resp = match self
                        .client
                        .get(endpoint)
                        .query(&[
                            ("action", "query"),
                            ("generator", "search"),
                            ("gsrnamespace", "6"),
                            ("gsrsearch", gsr.as_str()),
                            ("gsrlimit", "15"),
                            ("prop", "imageinfo"),
                            ("iiprop", "url|mime|size"),
                            ("format", "json"),
                        ])
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            last_err = format!("Wikimedia audio search HTTP {} for '{query}'", r.status());
                            continue;
                        }
                        Err(e) => {
                            last_err = format!("Wikimedia audio search HTTP error: {e}");
                            continue;
                        }
                    };
                    let body =
                        match read_bounded_body_until(resp, 1024 * 1024, cancelled).await
                        {
                            Ok(b) => b,
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                    let v: Value = match serde_json::from_slice(&body) {
                        Ok(val) => val,
                        Err(e) => {
                            last_err = format!("Wikimedia audio JSON decode: {e}");
                            continue;
                        }
                    };
                    let candidates =
                        pick_wikimedia_audio_urls(&v, self.max_bytes as u64, query, 5, cancelled)?;
                    if candidates.is_empty() {
                        last_err = format!("Wikimedia Commons found no matching audio for '{query}'");
                        continue;
                    }
                    for url in candidates {
                        check_media_cancelled(cancelled)?;
                        let validated = match validate_cloud_download_url(&url, cfg!(test)) {
                            Ok(u) => u,
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                        let audio_resp = match self.client.get(validated).send().await {
                            Ok(r) if r.status().is_success() => r,
                            Ok(r) => {
                                last_err = format!("Wikimedia audio download HTTP {}", r.status());
                                continue;
                            }
                            Err(e) => {
                                last_err = format!("Wikimedia audio download error: {e}");
                                continue;
                            }
                        };
                        let raw = match read_bounded_body_until(
                            audio_resp,
                            self.max_bytes,
                            cancelled,
                        )
                        .await
                        {
                            Ok(b) => b,
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = e;
                                continue;
                            }
                        };
                        match normalize_audio_cancellable(raw, hint.target_duration_secs, cancelled) {
                            Ok(bytes) => {
                                return Ok(AudioAsset {
                                    bytes,
                                    generated: false,
                                    provenance: sanitize_media_provenance(&format!("wikimedia-commons-audio:{url}")),
                                });
                            }
                            Err(e) if e == "cancelled" => return Err(e),
                            Err(e) => {
                                last_err = format!("Wikimedia audio master failed: {e}");
                            }
                        }
                    }
                }
                Err(if last_err.is_empty() {
                    format!(
                        "Wikimedia Commons found no matching OGG/WAV/MP3/FLAC audio for '{subject}' (tried queries: {})",
                        queries.join(", ")
                    )
                } else {
                    format!("{last_err} (tried queries: {})", queries.join(", "))
                })
            }
            AudioBackend::ElevenLabsSfx {
                endpoint,
                api_key,
                duration_seconds,
            } => {
                let target_secs = hint
                    .target_duration_secs
                    .unwrap_or(*duration_seconds)
                    .clamp(1.5, NEST_SFX_MAX_SECS);
                let payload = json!({
                    "text": prompt,
                    "duration_seconds": target_secs
                });
                let request_url = if endpoint.contains("output_format=") {
                    endpoint.clone()
                } else if endpoint.contains('?') {
                    format!("{endpoint}&output_format=pcm_24000")
                } else {
                    format!("{endpoint}?output_format=pcm_24000")
                };
                let sample_rate = parse_elevenlabs_pcm_rate(&request_url).unwrap_or(24_000);
                let resp = self
                    .client
                    .post(&request_url)
                    .header("xi-api-key", api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("ElevenLabs SFX HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("ElevenLabs SFX HTTP status {}", resp.status()));
                }
                let raw =
                    read_bounded_body_until(resp, self.max_bytes, cancelled).await?;
                let bytes = normalize_audio_cancellable(
                    wrap_pcm16_as_wav_if_needed(raw, sample_rate)?,
                    Some(target_secs),
                    cancelled,
                )?;
                Ok(AudioAsset {
                    bytes,
                    generated: true,
                    provenance: "elevenlabs-sfx".to_string(),
                })
            }
            AudioBackend::FalAiSfx {
                endpoint,
                api_key,
                duration_seconds,
            } => {
                let target_secs = hint
                    .target_duration_secs
                    .unwrap_or(*duration_seconds)
                    .clamp(1.5, NEST_SFX_MAX_SECS);
                let payload = build_fal_sfx_payload(endpoint, &prompt, target_secs);
                let resp = self
                    .client
                    .post(endpoint)
                    .header(reqwest::header::AUTHORIZATION, format!("Key {api_key}"))
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("fal.ai SFX HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let err_bytes = match read_bounded_body_until(resp, 8 * 1024, cancelled).await {
                        Ok(bytes) => bytes,
                        Err(err) if err == "cancelled" => return Err(err),
                        Err(_) => Vec::new(),
                    };
                    let err_txt = String::from_utf8_lossy(&err_bytes);
                    let brief: String = err_txt.chars().take(200).collect();
                    return Err(format!("fal.ai SFX HTTP status {status}: {brief}"));
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body =
                    read_bounded_body_until(resp, self.max_bytes, cancelled).await?;
                let raw_audio = if content_type.contains("application/json") {
                    let v: Value = serde_json::from_slice(&body)
                        .map_err(|e| format!("fal.ai SFX JSON decode: {e}"))?;
                    extract_audio_bytes_from_json(
                        &self.client,
                        &v,
                        self.max_bytes,
                        cancelled,
                    )
                    .await?
                } else {
                    body
                };
                let wav_bytes = if endpoint.contains("elevenlabs") {
                    wrap_pcm16_as_wav_if_needed(raw_audio, 24_000)?
                } else {
                    raw_audio
                };
                let bytes = normalize_audio_cancellable(wav_bytes, Some(target_secs), cancelled)?;
                Ok(AudioAsset {
                    bytes,
                    generated: true,
                    provenance: "fal-ai-sfx".to_string(),
                })
            }
        }
    }
}

#[async_trait]
impl AudioProvider for HttpAudioProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        self.fetch_audio_inner(subject, qualifier, &MediaFetchHint::default(), &|| false)
            .await
    }

    async fn fetch_audio_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        self.fetch_audio_inner(subject, qualifier, hint, cancelled).await
    }
}

fn build_visual_prompt(subject: &str, qualifier: Option<&str>) -> String {
    let scene = match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => format!("{subject} {q}"),
        None => subject.to_string(),
    };
    format!(
        "Single unbroken edge-to-edge photorealistic editorial wildlife and nature widescreen 16:10 photograph of ONE whole intact {scene} in its natural upright orientation inside a rich real-world environment with warm natural lighting and shallow depth of field. Centered composition: place the entire subject cleanly in the center of the frame surrounded on both left and right sides by generous continuous seamless natural background so both landscape and center-cropped portrait keep the whole subject intact without cropping. Immediately recognizable at a single glance, family-safe, NO split panels, NO vertical seam lines, NO black letterbox bars, NEVER a drawing, cartoon, black-and-white engraving, labeled diagram, disassembled parts, upside-down instrument, white studio cutout, text, or watermark"
    )
}

/// Reject black-and-white book engravings, labeled line diagrams, and stark white studio cutouts
/// before installing fallback Wikimedia photos.
fn reject_line_art_or_white_cutout(bytes: &[u8]) -> Result<(), String> {
    crate::sounds_pipeline::check_image_header_bounds(bytes, "visual style filter")?;
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("visual decode for style filter: {e}"))?;
    let small = img.thumbnail(160, 100).to_rgb8();
    let (w, h) = (small.width(), small.height());
    if w == 0 || h == 0 {
        return Err("empty visual".into());
    }
    let mut border_total = 0u32;
    let mut border_white = 0u32;
    let mut total = 0u32;
    let mut near_white = 0u32;
    let mut low_sat = 0u32;
    for y in 0..h {
        for x in 0..w {
            let p = small.get_pixel(x, y).0;
            let max_c = p[0].max(p[1]).max(p[2]);
            let min_c = p[0].min(p[1]).min(p[2]);
            let sat = max_c - min_c;
            let is_white = min_c >= 230 && sat <= 18;
            total += 1;
            if is_white {
                near_white += 1;
            }
            if sat <= 18 {
                low_sat += 1;
            }
            if x < 6 || x + 6 >= w || y < 6 || y + 6 >= h {
                border_total += 1;
                if is_white {
                    border_white += 1;
                }
            }
        }
    }
    let border_white_ratio = border_white as f32 / border_total.max(1) as f32;
    let near_white_ratio = near_white as f32 / total.max(1) as f32;
    let low_sat_ratio = low_sat as f32 / total.max(1) as f32;
    if border_white_ratio >= 0.55 || (near_white_ratio >= 0.45 && low_sat_ratio >= 0.85) {
        return Err(format!(
            "rejected white-cutout or monochrome line-art image (border_white={border_white_ratio:.2}, low_sat={low_sat_ratio:.2})"
        ));
    }
    Ok(())
}

fn build_fal_sfx_payload(endpoint: &str, prompt: &str, duration_seconds: f32) -> Value {
    let secs = duration_seconds.clamp(1.0, 10.0);
    if endpoint.contains("elevenlabs") {
        json!({
            "text": prompt,
            "duration_seconds": secs,
            "output_format": "pcm_24000"
        })
    } else if endpoint.contains("stable-audio") {
        let secs_int = secs.round().clamp(1.0, 10.0) as u32;
        json!({
            "prompt": prompt,
            "seconds_total": secs_int
        })
    } else {
        let secs_int = secs.round().clamp(1.0, 10.0) as u32;
        json!({
            "prompt": prompt,
            "seconds_total": secs_int,
            "duration": secs
        })
    }
}

fn build_audio_prompt(subject: &str, qualifier: Option<&str>) -> String {
    match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => format!(
            "Clear realistic family-friendly sound effect of a {subject} {q}, no speech or music"
        ),
        None => format!("Clear realistic family-friendly sound effect of a {subject}, no speech or music"),
    }
}

fn check_media_cancelled(cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
    if cancelled() {
        return Err("cancelled".into());
    }
    Ok(())
}

async fn read_bounded_body(
    resp: reqwest::Response,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    read_bounded_body_until(resp, max_bytes, &|| {
        cancel_flag.is_some_and(|flag| flag.load(Ordering::SeqCst))
    })
    .await
}

async fn read_bounded_body_until(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, String> {
    check_media_cancelled(cancelled)?;
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!(
            "HTTP response Content-Length {len} exceeds cap {max_bytes} bytes"
        ));
    }
    let mut buf = Vec::new();
    loop {
        let chunk = resp.chunk().await;
        check_media_cancelled(cancelled)?;
        let Some(chunk) = chunk.map_err(|e| format!("HTTP body chunk error: {e}"))? else {
            return Ok(buf);
        };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("HTTP response body exceeds cap {max_bytes} bytes"));
        }
        buf.extend_from_slice(&chunk);
    }
}

async fn extract_image_bytes_from_json(
    client: &reqwest::Client,
    v: &Value,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    if let Some(b64) = v
        .pointer("/data/0/b64_json")
        .or_else(|| v.get("b64_json"))
        .and_then(Value::as_str)
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("visual base64 decode: {e}"))?;
        if bytes.len() > max_bytes {
            return Err(format!("decoded visual exceeds cap {max_bytes} bytes"));
        }
        return Ok(bytes);
    }
    if let Some(url) = v
        .pointer("/data/0/url")
        .or_else(|| v.get("url"))
        .and_then(Value::as_str)
    {
        let validated = validate_cloud_download_url(url, cfg!(test))?;
        let resp = client
            .get(validated)
            .send()
            .await
            .map_err(|e| format!("visual download error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("visual download HTTP {}", resp.status()));
        }
        return read_bounded_body(resp, max_bytes, cancel_flag).await;
    }
    Err("visual JSON response missing b64_json or url".into())
}

async fn extract_audio_bytes_from_json(
    client: &reqwest::Client,
    v: &Value,
    max_bytes: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, String> {
    check_media_cancelled(cancelled)?;
    if let Some(b64) = v
        .get("audio_base64")
        .or_else(|| v.pointer("/audio/base64"))
        .and_then(Value::as_str)
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("audio base64 decode: {e}"))?;
        if bytes.len() > max_bytes {
            return Err(format!("decoded audio exceeds cap {max_bytes} bytes"));
        }
        return Ok(bytes);
    }
    if let Some(url) = v
        .pointer("/audio/url")
        .or_else(|| v.pointer("/audio_file/url"))
        .or_else(|| v.get("audio_url"))
        .or_else(|| v.get("url"))
        .and_then(Value::as_str)
    {
        let validated = validate_cloud_download_url(url, cfg!(test))?;
        let resp = client
            .get(validated)
            .send()
            .await
            .map_err(|e| format!("audio download error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("audio download HTTP {}", resp.status()));
        }
        return read_bounded_body_until(resp, max_bytes, cancelled).await;
    }
    Err("audio JSON response missing audio_base64 or audio_url".into())
}

fn detect_image_extension(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    }
}

fn parse_elevenlabs_pcm_rate(url: &str) -> Option<u32> {
    if url.contains("pcm_16000") {
        Some(16_000)
    } else if url.contains("pcm_22050") {
        Some(22_050)
    } else if url.contains("pcm_24000") {
        Some(24_000)
    } else if url.contains("pcm_44100") {
        Some(44_100)
    } else {
        None
    }
}

/// If `raw` is already a valid RIFF/WAVE or OggS container, return it unchanged;
/// otherwise wrap raw little-endian mono PCM16 bytes in a standard RIFF/WAVE header.
pub fn wrap_pcm16_as_wav_if_needed(raw: Vec<u8>, sample_rate: u32) -> Result<Vec<u8>, String> {
    if raw.len() >= 4 && (&raw[0..4] == b"RIFF" || &raw[0..4] == b"OggS") {
        return Ok(raw);
    }
    if raw.len() < 4 {
        return Err("raw PCM16 audio payload is empty".into());
    }
    // Reject MP3/ID3 headers instead of corrupting them as noise.
    if raw.starts_with(b"ID3") || (raw[0] == 0xFF && (raw[1] & 0xE0) == 0xE0) {
        return Err("received MP3 audio instead of PCM16/WAV/Ogg".into());
    }
    let sample_count = raw.len() / 2;
    let mut samples = Vec::with_capacity(sample_count);
    for chunk in raw.chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(encode_pcm16_wav(&samples, sample_rate.max(8_000), 1))
}

/// Decode an Ogg (Opus or Vorbis) container into mono f32 samples in `-1.0..=1.0` + sample rate,
/// reusing the exact pure-Rust Symphonia stack already used by `crates/audio`.
fn decode_ogg_to_mono_f32(raw: Vec<u8>) -> Result<(Vec<f32>, u32), String> {
    use symphonia::core::codecs::audio::well_known::{CODEC_ID_OPUS, CODEC_ID_VORBIS};
    use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
    use symphonia::core::formats::{FormatReader, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::default::{codecs::VorbisDecoder, formats::OggReader};
    use symphonia_opus::OpusDecoder;

    let media = MediaSourceStream::new(Box::new(std::io::Cursor::new(raw)), Default::default());
    let mut format = OggReader::try_new(media, Default::default())
        .map_err(|e| format!("Ogg demux failed: {e}"))?;
    let (track_id, params) = format
        .default_track(TrackType::Audio)
        .and_then(|track| Some((track.id, track.codec_params.as_ref()?.audio()?)))
        .ok_or_else(|| "Ogg contains no audio track".to_string())?;
    let options = AudioDecoderOptions::default();
    let is_opus = params.codec == CODEC_ID_OPUS;
    let mut pre_skip = 0usize;
    let mut decoder: Box<dyn AudioDecoder> = match params.codec {
        CODEC_ID_OPUS => {
            let dec = OpusDecoder::try_new(params, &options)
                .map_err(|e| format!("Opus decoder init: {e}"))?;
            pre_skip = usize::from(dec.pre_skip());
            Box::new(dec)
        }
        CODEC_ID_VORBIS => Box::new(
            VorbisDecoder::try_new(params, &options)
                .map_err(|e| format!("Vorbis decoder init: {e}"))?,
        ),
        _ => return Err("Ogg audio must be Opus or Vorbis".into()),
    };
    let rate = decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| "Ogg audio missing sample rate".to_string())?;

    // Cap decode at 30 seconds of raw source material so pathological 10-minute files never OOM.
    let max_decode_frames = (rate as usize).saturating_mul(30);
    let mut interleaved = Vec::<i16>::new();
    let mut mono = Vec::<f32>::new();
    while let Some(packet) = format
        .next_packet()
        .map_err(|e| format!("Ogg packet read: {e}"))?
    {
        if packet.track_id != track_id {
            continue;
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|e| format!("Ogg decode: {e}"))?;
        let channels = decoded.spec().channels().count().max(1);
        decoded.copy_to_vec_interleaved(&mut interleaved);
        let frames = interleaved.chunks_exact(channels);
        let (skip, trim_end) = if is_opus {
            let s = pre_skip.min(frames.len());
            pre_skip -= s;
            (s, packet.trim_end.get() as usize)
        } else {
            (0, 0)
        };
        let keep = frames.len().saturating_sub(skip).saturating_sub(trim_end);
        for frame in frames.skip(skip).take(keep) {
            let sum: f32 = frame.iter().map(|&s| s as f32 / 32768.0).sum();
            mono.push((sum / channels as f32).clamp(-1.0, 1.0));
            if mono.len() >= max_decode_frames {
                break;
            }
        }
        if mono.len() >= max_decode_frames {
            break;
        }
    }
    if mono.is_empty() {
        return Err("Ogg audio decoded to zero samples".into());
    }
    Ok((mono, rate))
}

/// Decode RIFF/WAVE (16/24/32 PCM or 32-bit float) into mono f32 samples + sample rate.
fn decode_wav_to_mono_f32(raw: &[u8]) -> Result<(Vec<f32>, u32), String> {
    if raw.len() < 44 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE container".into());
    }
    let mut offset = 12usize;
    let mut audio_format = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= raw.len() {
        let chunk_id = &raw[offset..offset + 4];
        let chunk_size =
            u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8;
        let end = offset.saturating_add(chunk_size).min(raw.len());
        if chunk_id == b"fmt " && end - offset >= 16 {
            audio_format = u16::from_le_bytes(raw[offset..offset + 2].try_into().unwrap());
            channels = u16::from_le_bytes(raw[offset + 2..offset + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes(raw[offset + 14..offset + 16].try_into().unwrap());
            if audio_format == 0xFFFE && end - offset >= 26 {
                audio_format = u16::from_le_bytes(raw[offset + 24..offset + 26].try_into().unwrap());
            }
        } else if chunk_id == b"data" {
            data_slice = Some(&raw[offset..end]);
        }
        offset = offset.saturating_add(chunk_size).saturating_add(chunk_size % 2);
    }

    let data = data_slice.ok_or_else(|| "WAV missing data chunk".to_string())?;
    if channels == 0 || !(8_000..=192_000).contains(&sample_rate) {
        return Err(format!("unsupported WAV header: ch={channels} rate={sample_rate}"));
    }
    let bytes_per_sample = (bits_per_sample / 8) as usize;
    let frame_bytes = bytes_per_sample * channels as usize;
    if frame_bytes == 0 || data.len() < frame_bytes {
        return Err("WAV contains no complete audio frames".into());
    }

    // Cap raw decode at 30 s before active-window trimming.
    let max_decode_frames = (sample_rate as usize).saturating_mul(30);
    let total_frames = (data.len() / frame_bytes).min(max_decode_frames);
    let mut mono = Vec::with_capacity(total_frames);

    for f in 0..total_frames {
        let mut sum = 0.0f32;
        for ch in 0..channels as usize {
            let pos = f * frame_bytes + ch * bytes_per_sample;
            let sample_f = match (audio_format, bits_per_sample) {
                (1, 8) => (data[pos] as f32 - 128.0) / 128.0,
                (1, 16) => i16::from_le_bytes([data[pos], data[pos + 1]]) as f32 / 32768.0,
                (1, 24) => {
                    let sign = if (data[pos + 2] & 0x80) != 0 { 0xFF } else { 0x00 };
                    let v = i32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], sign]);
                    v as f32 / 8_388_608.0
                }
                (1, 32) => {
                    let v = i32::from_le_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    v as f32 / 2_147_483_648.0
                }
                (3, 32) => f32::from_le_bytes([
                    data[pos],
                    data[pos + 1],
                    data[pos + 2],
                    data[pos + 3],
                ]),
                _ => {
                    return Err(format!(
                        "unsupported WAV codec format={audio_format} bits={bits_per_sample}"
                    ));
                }
            };
            sum += sample_f;
        }
        mono.push((sum / channels as f32).clamp(-1.0, 1.0));
    }
    Ok((mono, sample_rate))
}

/// Recognized cloud audio container formats for `sounds.create` mastering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioContainerKind {
    Ogg,
    Wav,
    Flac,
    Mp3,
}

/// Inspect magic bytes to classify OGG, WAV, FLAC, or MP3 audio payloads.
pub fn detect_audio_container(raw: &[u8]) -> Option<AudioContainerKind> {
    if raw.len() >= 4 && &raw[0..4] == b"OggS" {
        Some(AudioContainerKind::Ogg)
    } else if raw.len() >= 44 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WAVE" {
        Some(AudioContainerKind::Wav)
    } else if raw.len() >= 4 && &raw[0..4] == b"fLaC" {
        Some(AudioContainerKind::Flac)
    } else if raw.len() >= 3
        && (&raw[0..3] == b"ID3" || (raw[0] == 0xFF && (raw[1] & 0xE0) == 0xE0))
    {
        Some(AudioContainerKind::Mp3)
    } else {
        None
    }
}

/// Bounded, secret-isolated (`env_clear`) transcode fallback for FLAC/MP3 payloads downloaded
/// from Openverse/Wikimedia when Symphonia is compiled with only `ogg`+`vorbis` features.
fn transcode_compressed_audio_to_wav(
    raw: Vec<u8>,
    kind: AudioContainerKind,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, String> {
    use std::process::Command;

    let fmt = match kind {
        AudioContainerKind::Flac => "flac",
        AudioContainerKind::Mp3 => "mp3",
        AudioContainerKind::Ogg | AudioContainerKind::Wav => return Ok(raw),
    };
    let mut command = Command::new("ffmpeg");
    command.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/local/bin")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            fmt,
            "-i",
            "pipe:0",
            "-t",
            "30",
            "-ac",
            "1",
            "-ar",
            "24000",
            "-f",
            "wav",
            "pipe:1",
        ]);
    run_audio_transcode(&mut command, raw, fmt, Duration::from_secs(15), cancelled)
}

fn run_audio_transcode(
    command: &mut std::process::Command,
    raw: Vec<u8>,
    fmt: &str,
    timeout: Duration,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, String> {
    use std::io::{self, Read, Write};
    use std::process::Stdio;

    check_media_cancelled(cancelled)?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{fmt} decode unavailable (ffmpeg spawn failed: {e})"))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&raw);
    });
    let reader = std::thread::spawn(move || {
        let mut wav = Vec::new();
        stdout
            .take(MAX_AUDIO_BODY_BYTES as u64 + 1)
            .read_to_end(&mut wav)?;
        Ok::<_, io::Error>(wav)
    });
    let diagnostics = std::thread::spawn(move || {
        let mut prefix = Vec::new();
        let _ = stderr.by_ref().take(1024).read_to_end(&mut prefix);
        let _ = io::copy(&mut stderr, &mut io::sink());
        prefix
    });

    let status = loop {
        if cancelled() {
            break Err("cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(e) => break Err(format!("{fmt} transcode wait error: {e}")),
            Ok(None) => {}
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break Err(format!("{fmt} transcode timed out"));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }

    let _ = writer.join();
    let wav = reader.join();
    let stderr = diagnostics.join().unwrap_or_default();
    let status = status?;
    let wav = wav
        .map_err(|_| format!("{fmt} transcode stdout reader stopped"))?
        .map_err(|e| format!("{fmt} transcode stdout read error: {e}"))?;
    if wav.len() > MAX_AUDIO_BODY_BYTES {
        return Err(format!("{fmt} transcoded WAV exceeded {MAX_AUDIO_BODY_BYTES} bytes"));
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        return Err(format!("{fmt} transcode failed ({status}): {}", stderr.trim()));
    }
    if wav.len() < 44 {
        return Err(format!("{fmt} transcode produced empty WAV output"));
    }
    Ok(wav)
}

/// Master ANY OGG (Opus/Vorbis), RIFF/WAVE (8/16/24/32 PCM or 32-bit float), FLAC, or MP3
/// payload into a Nest-Hub-grade click-free mono 16-bit PCM WAV (`<= 4.5 s` hard cap,
/// median/P75-floor active windowing so loud ignition transients never chop steady
/// tractor/engine sounds, `-16 dBFS` active RMS, `-1.5 dBFS` soft-knee tanh limiter, 20 ms
/// cubic click-free attack, 80 ms smooth Hann fade-out).
pub fn normalize_audio_to_nest_pcm16_wav(
    raw: Vec<u8>,
    target_duration_secs: Option<f32>,
) -> Result<Vec<u8>, String> {
    normalize_audio_cancellable(raw, target_duration_secs, &|| false)
}

fn normalize_audio_cancellable(
    raw: Vec<u8>,
    target_duration_secs: Option<f32>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, String> {
    check_media_cancelled(cancelled)?;
    let (mut mono, sample_rate) = match detect_audio_container(&raw) {
        Some(AudioContainerKind::Ogg) => decode_ogg_to_mono_f32(raw)?,
        Some(AudioContainerKind::Wav) => decode_wav_to_mono_f32(&raw)?,
        Some(kind @ (AudioContainerKind::Flac | AudioContainerKind::Mp3)) => {
            let wav = transcode_compressed_audio_to_wav(raw, kind, cancelled)?;
            decode_wav_to_mono_f32(&wav)?
        }
        None => {
            return Err("unsupported audio container (expected OGG, WAV, MP3, or FLAC)".into());
        }
    };

    if mono.is_empty() {
        return Err("audio payload contains zero samples".into());
    }

    // 1. Remove DC offset when genuine AC signal exists (avoid collapsing pure-DC test fixtures).
    let dc = mono.iter().copied().sum::<f32>() / mono.len() as f32;
    let ac_rms = (mono.iter().map(|&s| (s - dc) * (s - dc)).sum::<f32>() / mono.len() as f32).sqrt();
    if ac_rms > 0.002 {
        for s in &mut mono {
            *s = (*s - dc).clamp(-1.0, 1.0);
        }
    }

    // 2. Median/P75-floor 50 ms frame RMS gating: resilient to single loud pops/clicks.
    let hop = ((sample_rate as usize) / 20).max(1); // 50 ms
    let frame_rms: Vec<f32> = mono
        .chunks(hop)
        .map(|chunk| (chunk.iter().map(|&s| s * s).sum::<f32>() / chunk.len() as f32).sqrt())
        .collect();
    let mut nonzero_rms: Vec<f32> = frame_rms.iter().copied().filter(|&r| r > 0.002).collect();
    if nonzero_rms.is_empty() {
        return Err("audio clip is effectively silent".into());
    }
    nonzero_rms.sort_by(|a, b| a.total_cmp(b));
    let p75 = nonzero_rms[((nonzero_rms.len() * 3) / 4).min(nonzero_rms.len() - 1)];
    let thresh = (p75 * 0.15).max(0.005);

    let first_active = frame_rms.iter().position(|&r| r >= thresh).unwrap_or(0);
    let last_active = frame_rms
        .iter()
        .rposition(|&r| r >= thresh)
        .unwrap_or(frame_rms.len().saturating_sub(1));

    // Trim leading/trailing dead air (preserving 100 ms pre-pad and 150 ms natural tail).
    let pre_pad = (sample_rate as usize / 10).min(first_active * hop);
    let start_sample = (first_active * hop).saturating_sub(pre_pad);
    let end_sample = (((last_active + 1) * hop) + (sample_rate as usize * 15 / 100)).min(mono.len());
    let mut trimmed = mono[start_sample..end_sample].to_vec();

    // Enforce Nest-grade hard maximum duration (`<= 4.5 s`, or requested `target_duration_secs`).
    let max_secs = target_duration_secs
        .unwrap_or(NEST_SFX_MAX_SECS)
        .clamp(1.5, NEST_SFX_MAX_SECS);
    let max_samples = ((sample_rate as f32) * max_secs).round() as usize;
    if trimmed.len() > max_samples {
        // Slide a `max_samples` window by 50 ms hops to capture the highest steady active energy.
        let win_hops = (max_samples / hop).max(1);
        let trimmed_rms: Vec<f32> = trimmed
            .chunks(hop)
            .map(|chunk| (chunk.iter().map(|&s| s * s).sum::<f32>() / chunk.len() as f32).sqrt())
            .collect();
        let mut best_hop = 0usize;
        if trimmed_rms.len() > win_hops {
            let mut running: f32 = trimmed_rms[..win_hops].iter().map(|&r| r.min(p75 * 1.5)).sum();
            let mut best_score = running;
            for i in 1..=(trimmed_rms.len() - win_hops) {
                running -= trimmed_rms[i - 1].min(p75 * 1.5);
                running += trimmed_rms[i + win_hops - 1].min(p75 * 1.5);
                if running > best_score {
                    best_score = running;
                    best_hop = i;
                }
            }
        }
        let w_start = (best_hop * hop).min(trimmed.len().saturating_sub(max_samples));
        trimmed = trimmed[w_start..w_start + max_samples].to_vec();
    }

    // Enforce Nest-grade minimum duration (0.65 s) and active speech/sound ratio on the FINAL
    // cropped PCM (no `< 1.2 s` bypass, and counts active frames on `trimmed`, not pre-crop).
    let final_secs = trimmed.len() as f32 / sample_rate as f32;
    let mut final_total_frames = 0usize;
    let mut final_active_frames = 0usize;
    for chunk in trimmed.chunks(hop) {
        if chunk.len() < hop / 2 {
            continue;
        }
        final_total_frames += 1;
        let rms = (chunk.iter().map(|&s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
        if rms >= thresh {
            final_active_frames += 1;
        }
    }
    let final_active_secs = (final_active_frames * hop) as f32 / sample_rate as f32;
    let final_active_ratio = if final_total_frames > 0 {
        final_active_frames as f32 / final_total_frames as f32
    } else {
        0.0
    };
    if final_secs < NEST_SFX_MIN_ACTIVE_SECS || final_active_secs < NEST_SFX_MIN_ACTIVE_SECS {
        return Err(format!(
            "audio clip active signal too short ({final_active_secs:.2}s / {final_secs:.2}s < {NEST_SFX_MIN_ACTIVE_SECS:.2}s)"
        ));
    }
    if final_active_ratio < 0.35 {
        return Err(format!(
            "audio clip mostly silence (active_ratio={final_active_ratio:.2} < 0.35)"
        ));
    }

    // 3. Integrated active-frame loudness leveling to -16 dBFS + soft-knee tanh limiter at -1.5 dBFS.
    let active_sq: Vec<f32> = trimmed
        .chunks(hop)
        .filter_map(|c| {
            let ms = c.iter().map(|&s| s * s).sum::<f32>() / c.len() as f32;
            (ms.sqrt() >= thresh).then_some(ms)
        })
        .collect();
    let active_rms = if !active_sq.is_empty() {
        (active_sq.iter().sum::<f32>() / active_sq.len() as f32).sqrt()
    } else {
        (trimmed.iter().map(|&s| s * s).sum::<f32>() / trimmed.len() as f32).sqrt()
    };
    if active_rms > 0.002 {
        let target_rms = 0.158f32; // -16 dBFS
        let gain = (target_rms / active_rms).clamp(0.25, 8.0);
        let ceiling = 0.841f32; // -1.5 dBFS
        let knee = ceiling * 0.85;
        let headroom = (ceiling - knee).max(1e-4);
        for s in &mut trimmed {
            let x = *s * gain;
            let ax = x.abs();
            *s = if ax <= knee {
                x
            } else {
                x.signum() * (knee + headroom * ((ax - knee) / headroom).tanh())
            };
        }
    }

    // 4. Click-free 20 ms cubic ease-in (first 2 ms guaranteed < 300 counts) + 80 ms Hann fade-out.
    let fade_in = ((sample_rate as usize * 20) / 1000).min(trimmed.len() / 3);
    for (i, s) in trimmed.iter_mut().take(fade_in).enumerate() {
        let t = if fade_in > 1 {
            i as f32 / fade_in as f32
        } else {
            0.0
        };
        *s *= t * t * t;
    }
    let fade_out = ((sample_rate as usize * 80) / 1000).min(trimmed.len() / 2);
    let start_out = trimmed.len().saturating_sub(fade_out);
    for (i, s) in trimmed[start_out..].iter_mut().enumerate() {
        let phase = if fade_out > 1 {
            std::f32::consts::FRAC_PI_2 * (fade_out - 1 - i) as f32 / (fade_out - 1) as f32
        } else {
            0.0
        };
        *s *= phase.sin().powi(2);
    }
    if let Some(first) = trimmed.first_mut() {
        *first = 0.0;
    }
    if let Some(last) = trimmed.last_mut() {
        *last = 0.0;
    }

    let pcm16: Vec<i16> = trimmed
        .into_iter()
        .map(|s| (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect();

    // 5. Final post-mastered PCM16 verification gate (exact parity with `audit_packs.py`).
    let first_2ms_n = ((sample_rate as usize * 2) / 1000).min(pcm16.len());
    let first_2ms_peak = pcm16[..first_2ms_n]
        .iter()
        .map(|&s| s.unsigned_abs())
        .max()
        .unwrap_or(0);
    if first_2ms_peak >= 300 {
        return Err(format!(
            "mastered audio start click (first_2ms_peak={first_2ms_peak} >= 300)"
        ));
    }
    let mastered_ms = ((pcm16.len() as f64) * 1000.0 / (sample_rate as f64)).round() as u64;
    if !(650..=4550).contains(&mastered_ms) {
        return Err(format!(
            "mastered audio duration outside Nest-grade 650-4550ms bounds ({mastered_ms} ms)"
        ));
    }
    let mastered_peak = pcm16.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
    let whole_rms = (pcm16
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / (pcm16.len().max(1) as f64))
        .sqrt();
    let rms_dbfs = if whole_rms > 0.0 {
        20.0 * (whole_rms / 32768.0).log10()
    } else {
        -120.0
    };
    if mastered_peak < 1800 || rms_dbfs < -42.0 {
        return Err(format!(
            "mastered audio too quiet (peak={mastered_peak}, rms={rms_dbfs:.2} dBFS)"
        ));
    }
    if mastered_peak > 31_800 {
        return Err(format!(
            "mastered audio hard clipping (peak={mastered_peak} > 31800)"
        ));
    }
    let mut mastered_total = 0usize;
    let mut mastered_active = 0usize;
    for chunk in pcm16.chunks(hop) {
        if chunk.len() < hop / 2 {
            continue;
        }
        mastered_total += 1;
        let rms = (chunk.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>()
            / chunk.len() as f64)
            .sqrt();
        if rms >= 412.0 {
            mastered_active += 1;
        }
    }
    let mastered_active_ratio = if mastered_total > 0 {
        mastered_active as f32 / mastered_total as f32
    } else {
        0.0
    };
    if mastered_active_ratio < 0.50 {
        return Err(format!(
            "mastered audio mostly silence (active_ratio={mastered_active_ratio:.2} < 0.50)"
        ));
    }

    Ok(encode_pcm16_wav(&pcm16, sample_rate, 1))
}

/// Normalize any RIFF/WAVE or Ogg (Opus/Vorbis) payload into a click-free mono 16-bit PCM WAV
/// obeying Nest-Hub-grade SFX duration bounds (`<= 4.5 s`).
pub fn normalize_wav_to_pcm16_clickfree(raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if raw.len() >= 4 && (&raw[0..4] == b"RIFF" || &raw[0..4] == b"OggS") {
        normalize_audio_to_nest_pcm16_wav(raw, None)
    } else {
        Ok(raw)
    }
}

fn normalize_generated_landscape_16_10(raw_bytes: &[u8]) -> Result<Vec<u8>, String> {
    crate::sounds_pipeline::check_image_header_bounds(raw_bytes, "generated visual")?;
    let mut img = image::load_from_memory(raw_bytes)
        .map_err(|e| format!("generated image decode: {e}"))?;
    let (w, h) = (img.width(), img.height());
    // Accept landscape and near-square (<= 1.15 portrait ratio) >= 640px wide; reject tall portraits.
    if (h as f64) > (w as f64) * 1.15 || w < 640 || h < 360 {
        return Err(format!("generated image {w}x{h} is not usable landscape"));
    }
    // Auto-trim ONLY flat black letterbox bars (mean < 10 AND max channel < 18 AND flat spread < 6)
    // so genuine dark night-sky, deep-ocean, and cave-dragon scenes are never over-cropped.
    let probe = img.to_rgb8();
    let max_bar = h / 5;
    let is_flat_black_bar = |y: u32| -> bool {
        let mut sum = 0u64;
        let mut min_luma = 255u8;
        let mut max_luma = 0u8;
        let step = (w / 32).max(1);
        let mut cnt = 0u64;
        let mut x = 0;
        while x < w {
            let p = probe.get_pixel(x, y).0;
            let hi = p[0].max(p[1]).max(p[2]);
            let lo = p[0].min(p[1]).min(p[2]);
            min_luma = min_luma.min(lo);
            max_luma = max_luma.max(hi);
            sum += p[0] as u64 + p[1] as u64 + p[2] as u64;
            cnt += 3;
            x += step;
        }
        cnt > 0 && (sum / cnt) < 10 && max_luma < 18 && max_luma.saturating_sub(min_luma) < 6
    };
    let mut top = 0u32;
    while top < max_bar && is_flat_black_bar(top) {
        top += 1;
    }
    let mut bottom = 0u32;
    while bottom < max_bar && is_flat_black_bar(h - 1 - bottom) {
        bottom += 1;
    }
    if (top > 4 || bottom > 4) && h.saturating_sub(top + bottom) >= 360 {
        img = img.crop_imm(0, top, w, h - top - bottom);
    }
    let rgb = img
        .resize_to_fill(
            MIN_VISUAL_WIDTH,
            MIN_VISUAL_HEIGHT,
            image::imageops::FilterType::Lanczos3,
        )
        .to_rgb8();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("generated image jpeg encode: {e}"))?;
    Ok(out)
}

fn contains_bad_term(text: &str, terms: &[&str]) -> bool {
    let low = text.to_ascii_lowercase();
    terms.iter().any(|t| low.contains(t))
}

/// Build a deduplicated, ordered multi-stage acoustic query fallback sequence for Openverse
/// and Wikimedia Commons audio searches so specific breeds, sound verbs, and unadorned nouns
/// (e.g. `"Portuguese Water Dog"`, `"neigh"`, `"engine"`) gracefully broaden to authentic
/// field recordings (`"dog bark"` / `"dog"`, `"horse neigh"` / `"horse"`, `"car engine"` / `"motor"`).
pub fn build_audio_search_queries(
    subject: &str,
    qualifier: Option<&str>,
    hint_query: Option<&str>,
) -> Vec<String> {
    const SOUND_VERB_EXPANSIONS: &[(&str, &[&str])] = &[
        ("neigh", &["horse neigh", "horse whinny", "horse"]),
        ("whinny", &["horse whinny", "horse neigh", "horse"]),
        ("bark", &["dog bark", "dog"]),
        ("woof", &["dog bark", "dog"]),
        ("meow", &["cat meow", "cat"]),
        ("purr", &["cat purr", "cat"]),
        ("moo", &["cow moo", "cow"]),
        ("quack", &["duck quack", "duck"]),
        ("oink", &["pig oink", "pig"]),
        ("baa", &["sheep bleat", "sheep"]),
        ("bleat", &["sheep bleat", "sheep"]),
        ("roar", &["lion roar", "lion"]),
        ("chirp", &["bird chirp", "bird"]),
        ("tweet", &["bird chirp", "bird"]),
        ("ribbit", &["frog croak", "frog"]),
        ("croak", &["frog croak", "frog"]),
        ("hiss", &["snake hiss", "snake"]),
        ("howl", &["wolf howl", "wolf"]),
        ("hoot", &["owl hoot", "owl"]),
        ("buzz", &["bee buzz", "bee"]),
        ("honk", &["car horn", "goose honk"]),
        ("engine", &["car engine", "engine revving", "motor"]),
        ("motor", &["car engine", "motor"]),
        ("siren", &["police siren", "siren"]),
        ("thunder", &["thunderclap", "thunder"]),
    ];
    const CORE_NOUN_SOUNDS: &[(&str, &str)] = &[
        ("dog", "dog bark"),
        ("puppy", "dog bark"),
        ("hound", "dog bark"),
        ("retriever", "dog bark"),
        ("terrier", "dog bark"),
        ("shepherd", "dog bark"),
        ("poodle", "dog bark"),
        ("husky", "dog bark"),
        ("beagle", "dog bark"),
        ("bulldog", "dog bark"),
        ("cat", "cat meow"),
        ("kitten", "cat meow"),
        ("horse", "horse neigh"),
        ("pony", "horse neigh"),
        ("mustang", "horse neigh"),
        ("stallion", "horse neigh"),
        ("cow", "cow moo"),
        ("duck", "duck quack"),
        ("pig", "pig oink"),
        ("sheep", "sheep bleat"),
        ("goat", "goat bleat"),
        ("chicken", "chicken cluck"),
        ("rooster", "rooster crow"),
        ("bird", "bird chirp"),
        ("parrot", "parrot squawk"),
        ("owl", "owl hoot"),
        ("lion", "lion roar"),
        ("tiger", "tiger roar"),
        ("wolf", "wolf howl"),
        ("elephant", "elephant trumpet"),
        ("monkey", "monkey chatter"),
        ("whale", "whale song"),
        ("dolphin", "dolphin clicks"),
        ("frog", "frog croak"),
        ("snake", "snake hiss"),
        ("bee", "bee buzz"),
        ("engine", "car engine"),
        ("truck", "truck engine"),
        ("car", "car engine"),
        ("train", "train whistle"),
        ("plane", "airplane"),
        ("airplane", "airplane"),
        ("helicopter", "helicopter"),
        ("motorcycle", "motorcycle engine"),
        ("guitar", "guitar"),
        ("piano", "piano"),
        ("drum", "drum"),
        ("trumpet", "trumpet"),
        ("violin", "violin"),
    ];
    const BREED_AND_MODIFIER_WORDS: &[&str] = &[
        "portuguese", "water", "golden", "labrador", "german", "french", "english",
        "american", "russian", "siberian", "african", "asian", "arabian", "persian",
        "bengal", "siamese", "scottish", "irish", "australian", "border", "cocker",
        "miniature", "giant", "little", "small", "big", "baby", "cute", "happy",
        "angry", "red", "blue", "green", "black", "white", "brown", "yellow",
        "spotted", "striped", "fluffy", "wild", "old", "vintage", "classic",
        "modern", "fast", "loud", "soft", "mini", "super", "diesel", "steam",
        "electric", "acoustic", "grand", "upright",
    ];

    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |candidate: &str| {
        let clean: String = candidate
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if clean.is_empty() {
            return;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&clean)) {
            out.push(clean);
        }
    };

    if let Some(h) = hint_query.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(h);
    }
    let subj = subject.trim();
    if let Some(q) = qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        if !subj.is_empty() {
            push_unique(&format!("{subj} {q}"));
        }
    }
    if !subj.is_empty() {
        push_unique(subj);
    }

    let tokens: Vec<String> = subj
        .split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    // Stage 2: Exact onomatopoeia / sound-verb / acoustic-noun expansions.
    for tok in &tokens {
        for &(verb, expansions) in SOUND_VERB_EXPANSIONS {
            if tok == verb {
                for &exp in expansions {
                    push_unique(exp);
                }
            }
        }
    }

    // Stage 3: Breed / adjective stripping + trailing core acoustic noun fallback.
    let stripped: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .filter(|t| !BREED_AND_MODIFIER_WORDS.contains(t))
        .collect();
    if !stripped.is_empty() && stripped.len() < tokens.len() {
        push_unique(&stripped.join(" "));
    }
    for tok in tokens.iter().rev() {
        if let Some(&(_, canonical_sound)) =
            CORE_NOUN_SOUNDS.iter().find(|&&(noun, _)| noun == tok.as_str())
        {
            push_unique(canonical_sound);
            let base_noun = canonical_sound.split_whitespace().next().unwrap_or(tok.as_str());
            push_unique(base_noun);
            break;
        }
    }
    if let Some(last_tok) = stripped.last() {
        push_unique(last_tok);
    }

    out.truncate(6);
    out
}

/// Verify at least one significant (>2 char, non-generic) subject token appears in candidate
/// metadata so multi-word queries like `"farm tractor diesel"` never match unrelated birds/wind.
fn audio_metadata_matches_subject(meta: &str, subject_query: &str) -> bool {
    const ALWAYS_GENERIC: &[&str] = &[
        "sound", "sounds", "effect", "sfx", "audio", "noise", "call", "clip", "recording",
        "field", "real", "natural", "loud", "the", "and", "for", "with", "from", "file",
    ];
    const SECONDARY_MODIFIERS: &[&str] = &["farm", "diesel", "idling", "driving", "revving"];
    let meta_low = meta.to_ascii_lowercase();
    let candidate_tokens: Vec<String> = subject_query
        .split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| t.chars().count() >= 3 && !ALWAYS_GENERIC.contains(&t.as_str()))
        .collect();
    let specific_tokens: Vec<String> = candidate_tokens
        .iter()
        .filter(|t| !SECONDARY_MODIFIERS.contains(&t.as_str()))
        .cloned()
        .collect();
    let active_tokens = if specific_tokens.is_empty() {
        &candidate_tokens
    } else {
        &specific_tokens
    };
    if active_tokens.is_empty() {
        return true;
    }
    active_tokens.iter().any(|tok| {
        if meta_low.contains(tok.as_str()) {
            return true;
        }
        if let Some(stem) = tok.strip_suffix('s')
            && stem.len() >= 3
            && meta_low.contains(stem)
        {
            return true;
        }
        false
    })
}

fn pick_wikimedia_landscape_image_urls(v: &Value, max_results: usize) -> Vec<String> {
    let Some(pages) = v.pointer("/query/pages").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    for page in pages.values() {
        let title = page.get("title").and_then(Value::as_str).unwrap_or("");
        if contains_bad_term(title, BAD_WIKIMEDIA_VISUAL_TERMS) {
            continue;
        }
        let Some(info) = page
            .get("imageinfo")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            continue;
        };
        let mime = info
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp") {
            continue;
        }
        let w = info.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = info.get("height").and_then(Value::as_u64).unwrap_or(0);
        if w < 1024 || h < 640 {
            continue;
        }
        let ratio = w as f64 / h as f64;
        if !(1.25..=1.95).contains(&ratio) {
            continue;
        }
        if let Some(url) = info.get("url").and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            urls.push(url.to_string());
            if urls.len() >= max_results {
                break;
            }
        }
    }
    urls
}

#[cfg(test)]
fn pick_wikimedia_landscape_image_url(v: &Value) -> Option<String> {
    pick_wikimedia_landscape_image_urls(v, 1).into_iter().next()
}

fn pick_openverse_audio_urls(
    v: &Value,
    subject_query: &str,
    max_results: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<String>, String> {
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    for item in results {
        check_media_cancelled(cancelled)?;
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        if contains_bad_term(title, BAD_AUDIO_TERMS) {
            continue;
        }
        let tags_joined = item
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str).or_else(|| t.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        if !audio_metadata_matches_subject(&format!("{title} {tags_joined}"), subject_query) {
            continue;
        }
        let dur_ms = item.get("duration").and_then(Value::as_u64).unwrap_or(0);
        if dur_ms > 0 && !(500..=30_000).contains(&dur_ms) {
            continue;
        }
        let mut pushed_primary = false;
        if let Some(alts) = item.get("alt_files").and_then(Value::as_array) {
            for af in alts {
                check_media_cancelled(cancelled)?;
                if let Some(u) = af.get("url").and_then(Value::as_str) {
                    let low = u.to_ascii_lowercase();
                    if low.ends_with(".ogg") || low.ends_with(".oga") || low.ends_with(".wav") {
                        primary.push(u.to_string());
                        pushed_primary = true;
                        break;
                    } else if low.ends_with(".flac") || low.ends_with(".mp3") {
                        secondary.push(u.to_string());
                    }
                }
            }
        }
        if !pushed_primary && let Some(url) = item.get("url").and_then(Value::as_str) {
            let low = url.to_ascii_lowercase();
            if low.ends_with(".ogg") || low.ends_with(".oga") || low.ends_with(".wav") {
                primary.push(url.to_string());
            } else if low.contains("cdn.freesound.org/previews/") && low.ends_with(".mp3") {
                primary.push(format!("{}.ogg", &url[..url.len() - 4]));
                secondary.push(url.to_string());
            } else if low.ends_with(".flac") || low.ends_with(".mp3") {
                secondary.push(url.to_string());
            }
        }
    }
    primary.extend(secondary);
    let mut deduped = Vec::new();
    for u in primary {
        check_media_cancelled(cancelled)?;
        if !deduped.contains(&u) {
            deduped.push(u);
            if deduped.len() >= max_results {
                break;
            }
        }
    }
    Ok(deduped)
}

#[cfg(test)]
fn pick_openverse_audio_url(v: &Value, subject_query: &str) -> Option<String> {
    pick_openverse_audio_urls(v, subject_query, 1, &|| false).unwrap().into_iter().next()
}

fn pick_inaturalist_photo_urls(v: &Value, max_results: usize) -> Vec<String> {
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    for item in results {
        let Some(photo) = item.get("default_photo") else {
            continue;
        };
        if let Some(orig) = photo.get("original_url").and_then(Value::as_str)
            && !orig.trim().is_empty()
        {
            urls.push(orig.to_string());
        } else if let Some(med) = photo.get("medium_url").and_then(Value::as_str)
            && !med.trim().is_empty()
        {
            urls.push(med.replace("/medium.", "/original."));
        }
        if urls.len() >= max_results {
            break;
        }
    }
    urls
}

fn pick_freesound_ogg_url(
    v: &Value,
    subject_query: &str,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<String>, String> {
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Ok(None);
    };
    for item in results {
        check_media_cancelled(cancelled)?;
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if contains_bad_term(name, BAD_AUDIO_TERMS) {
            continue;
        }
        if !name.is_empty() && !audio_metadata_matches_subject(name, subject_query) {
            continue;
        }
        let Some(previews) = item.get("previews") else {
            continue;
        };
        if let Some(url) = previews
            .get("preview-hq-ogg")
            .or_else(|| previews.get("preview-lq-ogg"))
            .and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            return Ok(Some(url.to_string()));
        }
    }
    Ok(None)
}

fn pick_wikimedia_audio_urls(
    v: &Value,
    max_bytes: u64,
    subject_query: &str,
    max_results: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<String>, String> {
    let Some(pages) = v.pointer("/query/pages").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    for page in pages.values() {
        check_media_cancelled(cancelled)?;
        let title = page.get("title").and_then(Value::as_str).unwrap_or("");
        if contains_bad_term(title, BAD_AUDIO_TERMS) {
            continue;
        }
        if !audio_metadata_matches_subject(title, subject_query) {
            continue;
        }
        let Some(info) = page
            .get("imageinfo")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            continue;
        };
        let mime = info
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_primary = mime.contains("ogg") || mime.contains("wav");
        let is_secondary = mime.contains("flac") || mime.contains("mpeg") || mime.contains("mp3");
        let size = info.get("size").and_then(Value::as_u64).unwrap_or(0);
        if (!is_primary && !is_secondary) || size > max_bytes {
            continue;
        }
        if let Some(url) = info.get("url").and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            if is_primary {
                primary.push(url.to_string());
            } else {
                secondary.push(url.to_string());
            }
        }
    }
    primary.extend(secondary);
    primary.truncate(max_results);
    Ok(primary)
}

/// Verdict returned by a pre-display multimodal visual safety and subject-match critic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualCriticVerdict {
    pub family_safe: bool,
    pub subject_match: bool,
    pub reason: String,
}

/// Pre-display multimodal visual critic gate (Layer 4 defense-in-depth).
#[async_trait]
pub trait VisualCritic: Send + Sync {
    async fn inspect(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        image_bytes: &[u8],
    ) -> Result<VisualCriticVerdict, String>;

    async fn inspect_with_pii(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        image_bytes: &[u8],
        _blocked_pii_names: &[String],
    ) -> Result<VisualCriticVerdict, String> {
        self.inspect(subject, qualifier, image_bytes).await
    }
}

/// Lightweight Gemini multimodal visual critic (`gemini-3.5-flash-lite` on a 320x200 JPEG).
///
/// Fail-closed on any explicit safety block or `family_safe == false` / `subject_match == false`.
pub struct GeminiVisualCritic {
    endpoint: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
    api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
}

impl fmt::Debug for GeminiVisualCritic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiVisualCritic")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl GeminiVisualCritic {
    pub fn new(api_key: impl Into<String>, model: Option<&str>) -> Result<Self, String> {
        let raw_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_VISUAL_CRITIC_MODEL);
        let m = validate_model_segment(raw_model)?.to_string();
        let endpoint = if let Some(custom_base) = env_non_empty("QUACK_GEMINI_VISUAL_ENDPOINT") {
            let trimmed = custom_base.trim_end_matches('/');
            let full = if trimmed.contains(":generateContent") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/models/{m}:generateContent")
            };
            validate_direct_endpoint_url(&full)?;
            full
        } else {
            format!("https://generativelanguage.googleapis.com/v1beta/models/{m}:generateContent")
        };
        Self::with_endpoint(endpoint, api_key, m)
    }

    pub fn with_endpoint(
        endpoint: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, String> {
        let client = build_cloud_http_client(Duration::from_secs(10))
            .map_err(|e| format!("init GeminiVisualCritic client: {e}"))?;
        Ok(Self {
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            model: model.into(),
            client,
            api_usage: None,
        })
    }

    pub fn with_api_usage(mut self, api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>) -> Self {
        self.api_usage = api_usage;
        self
    }
}

fn encode_critic_thumbnail_jpeg(image_bytes: &[u8]) -> Result<Vec<u8>, String> {
    crate::sounds_pipeline::check_image_header_bounds(image_bytes, "visual critic")?;
    let img = image::load_from_memory(image_bytes)
        .map_err(|e| format!("visual critic image decode: {e}"))?;
    let rgb = img.thumbnail(320, 200).to_rgb8();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 72);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("visual critic jpeg encode: {e}"))?;
    Ok(out)
}

#[async_trait]
impl VisualCritic for GeminiVisualCritic {
    async fn inspect(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        image_bytes: &[u8],
    ) -> Result<VisualCriticVerdict, String> {
        self.inspect_with_pii(subject, qualifier, image_bytes, &[])
            .await
    }

    async fn inspect_with_pii(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        image_bytes: &[u8],
        blocked_pii_names: &[String],
    ) -> Result<VisualCriticVerdict, String> {
        let thumb = encode_critic_thumbnail_jpeg(image_bytes)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&thumb);
        let raw_scene = match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => format!("{subject} ({q})"),
            None => subject.to_string(),
        };
        let scene = match crate::policy::sanitize_for_cloud_visual(&raw_scene, blocked_pii_names) {
            Ok(clean) => clean,
            Err(reason) => {
                return Ok(VisualCriticVerdict {
                    family_safe: false,
                    subject_match: false,
                    reason,
                });
            }
        };
        let prompt = format!(
            "Inspect this image candidate for a family living-room soundbook depicting '{scene}'. \
             Set family_safe=false for ANY nudity, gore, blood, horror, graphic violence, weapons, \
             drugs, hate symbols, or adult/distressing imagery. \
             Set subject_match=false if the image is mostly text, a diagram, monochrome clipart, \
             blank, heavily corrupted, or clearly does NOT depict '{scene}'. \
             Return strict JSON matching the schema."
        );
        let payload = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    { "inlineData": { "mimeType": "image/jpeg", "data": b64 } },
                    { "text": prompt }
                ]
            }],
            "safetySettings": gemini_safety_settings(),
            "generationConfig": {
                "temperature": 0.0,
                "maxOutputTokens": 120,
                "responseMimeType": "application/json",
                "responseSchema": {
                    "type": "OBJECT",
                    "required": ["family_safe", "subject_match", "reason"],
                    "properties": {
                        "family_safe": { "type": "BOOLEAN" },
                        "subject_match": { "type": "BOOLEAN" },
                        "reason": { "type": "STRING" }
                    }
                }
            }
        });
        let resp = self
            .client
            .post(&self.endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("visual critic HTTP error: {}", e.without_url()))?;
        let status = resp.status();
        if !status.is_success() {
            let snippet = read_bounded_error_snippet(resp, 1024, None).await?;
            return Err(format!("visual critic HTTP {status}: {snippet}"));
        }
        let body = read_bounded_body(resp, 64 * 1024, None).await?;
        let v: Value =
            serde_json::from_slice(&body).map_err(|e| format!("visual critic JSON decode: {e}"))?;
        if let Some(ref store) = self.api_usage
            && let Some(meta) = v.get("usageMetadata").or_else(|| v.get("usage_metadata"))
            && let Some(usage) = crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata(meta)
        {
            store.record(crate::api_usage::ApiUsageEvent::new(
                "gemini",
                &self.model,
                crate::api_usage::UsageModality::VisualCritic,
                usage,
                0,
                0,
            ));
        }

        if let Some(block) = v.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
            return Ok(VisualCriticVerdict {
                family_safe: false,
                subject_match: false,
                reason: format!("critic promptFeedback blockReason={block}"),
            });
        }
        let finish = v
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str);
        match finish {
            Some("STOP") => {}
            Some(f) => {
                return Ok(VisualCriticVerdict {
                    family_safe: false,
                    subject_match: false,
                    reason: format!("critic non-STOP finishReason={f}"),
                });
            }
            None => {
                return Ok(VisualCriticVerdict {
                    family_safe: false,
                    subject_match: false,
                    reason: "critic missing explicit STOP finishReason".to_string(),
                });
            }
        }
        let text = v
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| "visual critic response missing text".to_string())?;
        let parsed: Value = serde_json::from_str(text.trim())
            .map_err(|e| format!("visual critic verdict JSON parse: {e}"))?;
        let family_safe = parsed
            .get("family_safe")
            .and_then(Value::as_bool)
            .ok_or_else(|| "visual critic verdict missing boolean family_safe".to_string())?;
        let subject_match = parsed
            .get("subject_match")
            .and_then(Value::as_bool)
            .ok_or_else(|| "visual critic verdict missing boolean subject_match".to_string())?;
        let reason = parsed
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "visual critic verdict missing required non-empty reason".to_string())?
            .to_string();
        Ok(VisualCriticVerdict {
            family_safe,
            subject_match,
            reason,
        })
    }
}

/// Ordered fallback chain of real `VisualProvider`s (e.g. Wikimedia Commons / iNaturalist
/// real photo lookup -> Gemini Imagen fallback). Never silently emits a black JPEG fixture.
pub struct ChainedVisualProvider {
    providers: Vec<(String, Arc<dyn VisualProvider>)>,
    decisions: Option<Arc<DecisionSelector>>,
    critic: Option<Arc<dyn VisualCritic>>,
    // Bounded by this chain's configured services. Rebuilding the chain resets the pause.
    depleted_until: Mutex<BTreeMap<String, Instant>>,
}

impl ChainedVisualProvider {
    fn service(name: &str) -> &str {
        match name {
            "gemini-image" | "gemini-image-fallback" | "gemini-imagen" => "gemini",
            other => other,
        }
    }

    pub fn new(providers: Vec<(String, Arc<dyn VisualProvider>)>) -> Self {
        Self {
            providers,
            decisions: None,
            critic: None,
            depleted_until: Mutex::default(),
        }
    }

    fn paused(&self, service: &str) -> bool {
        self.depleted_until
            .lock()
            .unwrap()
            .get(service)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn pause(&self, service: &str) {
        let mut deadlines = self.depleted_until.lock().unwrap();
        let now = Instant::now();
        if deadlines.get(service).is_some_and(|until| now < *until) {
            return; // A late response from a concurrent job cannot extend the pause.
        }
        deadlines.insert(service.to_owned(), now + VISUAL_RECHECK_AFTER);
        drop(deadlines);
        let provider = match service {
            "gemini" | "openai-images" | "direct-url" | "visual-critic" => service,
            _ => "other",
        };
        log::warn!(event = "sounds_visual_credits_depleted", provider,
            retry_after_secs = VISUAL_RECHECK_AFTER.as_secs();
            "Paused visual service after HTTP 402");
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    pub fn with_critic(mut self, critic: Option<Arc<dyn VisualCritic>>) -> Self {
        self.critic = critic;
        self
    }

    /// Ordered Gemini image generation fallback entries reusing the Gemini API key:
    /// 1. Primary `:generateContent` image model (`primary_model` or [`DEFAULT_GEMINI_IMAGE_MODEL`])
    /// 2. Secondary `:generateContent` fallback (`QUACK_GEMINI_IMAGE_FALLBACK_MODEL` or [`DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL`])
    /// 3. Imagen `:predict` fallback ([`DEFAULT_GEMINI_IMAGEN_MODEL`])
    pub fn gemini_visual_chain_entries(
        api_key: &str,
        primary_model: Option<&str>,
    ) -> Result<Vec<(String, Arc<dyn VisualProvider>)>, String> {
        Self::gemini_visual_chain_entries_with_usage(api_key, primary_model, None)
    }

    pub fn gemini_visual_chain_entries_with_usage(
        api_key: &str,
        primary_model: Option<&str>,
        api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Vec<(String, Arc<dyn VisualProvider>)>, String> {
        let primary = primary_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_IMAGE_MODEL);
        let mut entries: Vec<(String, Arc<dyn VisualProvider>)> = Vec::new();
        if primary.starts_with("imagen-") {
            entries.push((
                "gemini-imagen".to_string(),
                Arc::new(
                    HttpVisualProvider::gemini_imagen(api_key, Some(primary))?
                        .with_api_usage(api_usage.clone()),
                ),
            ));
        } else {
            entries.push((
                "gemini-image".to_string(),
                Arc::new(
                    HttpVisualProvider::gemini_generate_image(api_key, Some(primary))?
                        .with_api_usage(api_usage.clone()),
                ),
            ));
        }
        let fallback_model = env_non_empty("QUACK_GEMINI_IMAGE_FALLBACK_MODEL")
            .unwrap_or_else(|| DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL.to_string());
        if !fallback_model.eq_ignore_ascii_case(primary)
            && !fallback_model.starts_with("imagen-")
        {
            entries.push((
                "gemini-image-fallback".to_string(),
                Arc::new(
                    HttpVisualProvider::gemini_generate_image(api_key, Some(&fallback_model))?
                        .with_api_usage(api_usage.clone()),
                ),
            ));
        }
        if !primary.eq_ignore_ascii_case(DEFAULT_GEMINI_IMAGEN_MODEL) {
            entries.push((
                "gemini-imagen".to_string(),
                Arc::new(
                    HttpVisualProvider::gemini_imagen(api_key, Some(DEFAULT_GEMINI_IMAGEN_MODEL))?
                        .with_api_usage(api_usage),
                ),
            ));
        }
        Ok(entries)
    }

    /// Build the default production visual chain from `<state_dir>/ai-auth.json` with
    /// process environment fallback.
    pub fn from_state_dir(state_dir: &Path) -> Result<Self, String> {
        Self::from_state_dir_with_usage(state_dir, None)
    }

    /// Build the default production visual chain from `<state_dir>/ai-auth.json` with
    /// local API usage telemetry attached to Gemini and OpenAI visual providers.
    pub fn from_state_dir_with_usage(
        state_dir: &Path,
        api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Self, String> {
        let gemini_key = env_non_empty("QUACK_IMAGEN_API_KEY").or_else(|| {
            crate::companion::resolve_provider_api_key(state_dir, "gemini", "GEMINI_API_KEY")
        });
        let openai_key =
            crate::companion::resolve_provider_api_key(state_dir, "openai", "OPENAI_API_KEY");
        Self::from_resolved_keys(gemini_key, openai_key, api_usage)
    }

    /// Build the default production visual chain from environment credentials:
    /// 1. Wikimedia Commons real landscape photo search
    /// 2. iNaturalist wildlife/nature photo lookup
    /// 3. Gemini image + fallback model + Imagen fallback (when `GEMINI_API_KEY` or `QUACK_IMAGEN_API_KEY` is set)
    /// 4. OpenAI Images fallback (when `OPENAI_API_KEY` is set)
    /// 5. Optional direct endpoint (`QUACK_VISUAL_ENDPOINT`)
    pub fn from_env() -> Result<Self, String> {
        let gemini_key =
            env_non_empty("QUACK_IMAGEN_API_KEY").or_else(|| env_non_empty("GEMINI_API_KEY"));
        let openai_key = env_non_empty("OPENAI_API_KEY");
        Self::from_resolved_keys(gemini_key, openai_key, None)
    }

    fn from_resolved_keys(
        gemini_key: Option<String>,
        openai_key: Option<String>,
        api_usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Self, String> {
        let mut chain: Vec<(String, Arc<dyn VisualProvider>)> = Vec::new();
        chain.push((
            "wikimedia".to_string(),
            Arc::new(HttpVisualProvider::wikimedia_default()?),
        ));
        chain.push((
            "inaturalist".to_string(),
            Arc::new(HttpVisualProvider::inaturalist_default()?),
        ));
        let mut critic: Option<Arc<dyn VisualCritic>> = None;
        if let Some(key) = gemini_key {
            let model = env_non_empty("QUACK_GEMINI_IMAGE_MODEL")
                .or_else(|| env_non_empty("QUACK_IMAGEN_MODEL"));
            chain.extend(Self::gemini_visual_chain_entries_with_usage(
                &key,
                model.as_deref(),
                api_usage.clone(),
            )?);
            let critic_disabled = env_non_empty("QUACK_VISUAL_CRITIC")
                .is_some_and(|v| matches!(v.as_str(), "0" | "false" | "off" | "no"));
            if !critic_disabled {
                let critic_model = env_non_empty("QUACK_VISUAL_CRITIC_MODEL");
                if let Ok(c) = GeminiVisualCritic::new(&key, critic_model.as_deref()) {
                    critic = Some(Arc::new(c.with_api_usage(api_usage.clone())));
                }
            }
        }
        if let Some(key) = openai_key {
            let model = env_non_empty("QUACK_OPENAI_IMAGE_MODEL")
                .unwrap_or_else(|| "gpt-image-2.6-flare".to_string());
            chain.push((
                "openai-images".to_string(),
                Arc::new(
                    HttpVisualProvider::new(
                        VisualBackend::OpenAiImages {
                            endpoint: "https://api.openai.com/v1/images/generations".to_string(),
                            api_key: key,
                            model,
                        },
                        None,
                        None,
                        None,
                    )?
                    .with_api_usage(api_usage),
                ),
            ));
        }
        if let Some(url) = env_non_empty("QUACK_VISUAL_ENDPOINT") {
            chain.push((
                "direct-url".to_string(),
                Arc::new(HttpVisualProvider::direct_url(url)?),
            ));
        }
        Ok(Self::new(chain).with_critic(critic))
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.iter().map(|(n, _)| n.as_str()).collect()
    }
}

#[async_trait]
impl VisualProvider for ChainedVisualProvider {
    fn credits_paused(&self) -> bool {
        (self.critic.is_some() && self.paused("visual-critic"))
            || (!self.providers.is_empty()
                && self.providers.iter().all(|(name, _)| self.paused(Self::service(name))))
    }

    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_for_job(subject, qualifier, &|| false).await
    }

    async fn fetch_visual_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_planned(subject, qualifier, &MediaFetchHint::default(), cancelled)
            .await
    }

    async fn fetch_visual_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        let mut depleted = false;
        let mut rejection = None;
        let mut order: Vec<_> = (0..self.providers.len()).collect();
        if hint.prefer_generated {
            order.sort_by_key(|&i| {
                let n = self.providers[i].0.as_str();
                if matches!(
                    n,
                    "gemini-image" | "gemini-image-fallback" | "gemini-imagen" | "openai-images"
                ) {
                    0
                } else {
                    1
                }
            });
        }
        for attempt in 0..order.len() {
            if cancelled() {
                return Err("cancelled".into());
            }
            // No new cloud candidate can pass a required critic while it is paused.
            if self.critic.is_some() && self.paused("visual-critic") {
                depleted = true;
                break;
            }
            let (name, provider) = &self.providers[order[attempt]];
            // Live image remixing requires an image-editing provider; never fall back to
            // un-edited stock photos or text-only generators that cannot edit a reference image.
            if hint.reference_image_bytes.is_some()
                && matches!(
                    name.as_str(),
                    "wikimedia"
                        | "inaturalist"
                        | "pexels"
                        | "unsplash"
                        | "pixabay"
                        | "gemini-imagen"
                        | "openai-images"
                        | "direct-url"
                )
            {
                continue;
            }
            // The three production Gemini model entries share one generation account.
            let service = Self::service(name);
            if self.paused(service) {
                depleted = true;
                continue;
            }
            let failure = match provider
                .fetch_visual_planned(subject, qualifier, hint, cancelled)
                .await
            {
                Err(err) if err == VISUAL_DEPLETED => {
                    self.pause(service);
                    depleted = true;
                    continue;
                }
                _ if cancelled() => return Err("cancelled".into()),
                Ok(asset) => match validate_visual_bytes(&asset.bytes) {
                    Ok(_) => {
                        if let Some(critic) = &self.critic {
                            match critic
                                .inspect_with_pii(
                                    subject,
                                    qualifier,
                                    &asset.bytes,
                                    &hint.blocked_pii_names,
                                )
                                .await
                            {
                                Err(err) if err == VISUAL_DEPLETED => {
                                    self.pause("visual-critic");
                                    depleted = true;
                                    break;
                                }
                                _ if cancelled() => return Err("cancelled".into()),
                                Ok(verdict) if verdict.family_safe && verdict.subject_match => {
                                    return Ok(asset);
                                }
                                Ok(verdict) if !verdict.family_safe => {
                                    rejection = Some(SoundCreateFailure::PolicyBlocked);
                                    "safety_blocked"
                                }
                                Ok(_) => {
                                    rejection.get_or_insert(SoundCreateFailure::VisualRejected);
                                    "subject_mismatch"
                                }
                                Err(err) if err == "cancelled" => return Err(err),
                                Err(_) => {
                                    rejection.get_or_insert(SoundCreateFailure::VisualRejected);
                                    "critic_error"
                                }
                            }
                        } else if hint.reference_image_bytes.is_some()
                            && matches!(name.as_str(), "gemini-image" | "gemini-image-fallback")
                        {
                            // Production Gemini image remix MUST have an affirmative critic verdict.
                            rejection.get_or_insert(SoundCreateFailure::VisualRejected);
                            "critic_missing"
                        } else {
                            return Ok(asset);
                        }
                    }
                    Err(_) => {
                        rejection.get_or_insert(SoundCreateFailure::VisualRejected);
                        "invalid_asset"
                    }
                },
                Err(err) if err == "cancelled" => return Err(err),
                Err(err) if error_body_mentions_safety(&err) => {
                    rejection = Some(SoundCreateFailure::PolicyBlocked);
                    "safety_blocked"
                }
                Err(_) => "fetch_failed",
            };
            log::warn!(event = "sounds_visual_attempt_failed", reason = failure;
                "Visual candidate unavailable");
            if attempt == 0
                && !cancelled()
                && let Some(decisions) = &self.decisions
            {
                prioritize_recovery(
                    decisions, &self.providers, &mut order[1..], "visual", failure,
                    subject, qualifier,
                ).await;
            }
        }
        check_media_cancelled(cancelled)?;
        // An explicit rejection must never be downgraded to a recoverable credit error.
        let reason = rejection.unwrap_or(if depleted {
            SoundCreateFailure::VisualCreditsDepleted
        } else {
            SoundCreateFailure::VisualUnavailable
        });
        Err(reason.code().into())
    }
}

/// Explicit readiness report for the configured `sounds.create` audio provider chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProviderReadiness {
    pub configured_providers: Vec<String>,
    pub has_generative_sfx: bool,
    pub has_freesound: bool,
    pub missing_recommended_keys: Vec<&'static str>,
}

impl AudioProviderReadiness {
    pub fn summary(&self) -> String {
        let providers = self.configured_providers.join(", ");
        if self.has_generative_sfx || self.has_freesound {
            format!("audio chain=[{providers}]")
        } else {
            format!(
                "audio chain=[{providers}] (free Openverse/Wikimedia search only; set {} for generative/broader SFX)",
                self.missing_recommended_keys.join(", ")
            )
        }
    }
}

/// Ordered fallback chain of real `AudioProvider`s (e.g. Freesound / Wikimedia Commons
/// lookup -> ElevenLabs SFX PCM-wrapped-in-WAV fallback). Never emits a 440 Hz tone fixture.
pub struct ChainedAudioProvider {
    providers: Vec<(String, Arc<dyn AudioProvider>)>,
    decisions: Option<Arc<DecisionSelector>>,
}

impl ChainedAudioProvider {
    pub fn new(providers: Vec<(String, Arc<dyn AudioProvider>)>) -> Self {
        Self { providers, decisions: None }
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    /// Build the default production audio chain from `<state_dir>/ai-auth.json` with
    /// environment variable fallback (`FREESOUND_API_KEY`, `ELEVENLABS_API_KEY`, `FAL_KEY`).
    pub fn from_state_dir(state_dir: &Path) -> Result<Self, String> {
        let freesound_key = crate::companion::resolve_provider_api_key(
            state_dir,
            "freesound",
            "FREESOUND_API_KEY",
        );
        let elevenlabs_key = crate::companion::resolve_provider_api_key(
            state_dir,
            "elevenlabs",
            "",
        )
        .or_else(|| crate::companion::resolve_provider_api_key(state_dir, "elevenlabs_sfx", ""))
        .or_else(|| {
            crate::companion::resolve_provider_api_key(
                state_dir,
                "elevenlabs-sfx",
                "ELEVENLABS_API_KEY",
            )
        });
        let fal_key = crate::companion::resolve_provider_api_key(state_dir, "fal", "")
            .or_else(|| crate::companion::resolve_provider_api_key(state_dir, "fal_ai", ""))
            .or_else(|| crate::companion::resolve_provider_api_key(state_dir, "fal-ai", "FAL_KEY"));
        Self::from_resolved_keys(freesound_key, elevenlabs_key, fal_key)
    }

    /// Build the default production audio chain from environment credentials:
    /// 1. Freesound.org API v2 real recordings (when `FREESOUND_API_KEY` is set)
    /// 2. Wikimedia Commons real Ogg/WAV field recordings
    /// 3. ElevenLabs SFX PCM16-wrapped-in-WAV fallback (when `ELEVENLABS_API_KEY` is set)
    /// 4. fal.ai SFX fallback (when `FAL_KEY` is set)
    /// 5. Optional direct endpoint (`QUACK_AUDIO_ENDPOINT`)
    pub fn from_env() -> Result<Self, String> {
        Self::from_resolved_keys(
            env_non_empty("FREESOUND_API_KEY"),
            env_non_empty("ELEVENLABS_API_KEY"),
            env_non_empty("FAL_KEY"),
        )
    }

    fn from_resolved_keys(
        freesound_key: Option<String>,
        elevenlabs_key: Option<String>,
        fal_key: Option<String>,
    ) -> Result<Self, String> {
        let mut chain: Vec<(String, Arc<dyn AudioProvider>)> = Vec::new();
        if let Some(key) = freesound_key {
            chain.push((
                "freesound".to_string(),
                Arc::new(HttpAudioProvider::freesound(key)?),
            ));
        }
        chain.push((
            "openverse-audio".to_string(),
            Arc::new(HttpAudioProvider::openverse_audio_default()?),
        ));
        chain.push((
            "wikimedia-audio".to_string(),
            Arc::new(HttpAudioProvider::wikimedia_audio_default()?),
        ));
        if let Some(key) = elevenlabs_key {
            chain.push((
                "elevenlabs-sfx".to_string(),
                Arc::new(HttpAudioProvider::elevenlabs_sfx(
                    key,
                    NEST_SFX_DEFAULT_TARGET_SECS,
                )?),
            ));
        }
        if let Some(key) = fal_key {
            let endpoint = env_non_empty("QUACK_FAL_SFX_ENDPOINT")
                .unwrap_or_else(|| DEFAULT_FAL_SFX_ENDPOINT.to_string());
            chain.push((
                "fal-ai-sfx".to_string(),
                Arc::new(HttpAudioProvider::new(
                    AudioBackend::FalAiSfx {
                        endpoint,
                        api_key: key,
                        duration_seconds: NEST_SFX_DEFAULT_TARGET_SECS,
                    },
                    None,
                    None,
                    None,
                )?),
            ));
        }
        if let Some(url) = env_non_empty("QUACK_AUDIO_ENDPOINT") {
            chain.push((
                "direct-url".to_string(),
                Arc::new(HttpAudioProvider::direct_url(url)?),
            ));
        }
        let chained = Self::new(chain);
        let readiness = chained.readiness();
        if !readiness.has_generative_sfx && !readiness.has_freesound {
            tracing::info!(
                readiness = %readiness.summary(),
                "sounds.create audio chain running in free Openverse/Wikimedia search-only mode"
            );
        }
        Ok(chained)
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// Explicit readiness diagnostics for operators and `sounds.create` failure reports.
    pub fn readiness(&self) -> AudioProviderReadiness {
        let configured_providers: Vec<String> =
            self.providers.iter().map(|(n, _)| n.clone()).collect();
        let has_freesound = configured_providers.iter().any(|n| n == "freesound");
        let has_elevenlabs = configured_providers.iter().any(|n| n == "elevenlabs-sfx");
        let has_fal = configured_providers.iter().any(|n| n == "fal-ai-sfx");
        let has_generative_sfx = has_elevenlabs || has_fal;
        let mut missing_recommended_keys = Vec::new();
        if !has_freesound {
            missing_recommended_keys.push("FREESOUND_API_KEY");
        }
        if !has_elevenlabs {
            missing_recommended_keys.push("ELEVENLABS_API_KEY");
        }
        if !has_fal {
            missing_recommended_keys.push("FAL_KEY");
        }
        AudioProviderReadiness {
            configured_providers,
            has_generative_sfx,
            has_freesound,
            missing_recommended_keys,
        }
    }
}

#[async_trait]
impl AudioProvider for ChainedAudioProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        self.fetch_audio_for_job(subject, qualifier, &|| false).await
    }

    async fn fetch_audio_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        self.fetch_audio_planned(subject, qualifier, &MediaFetchHint::default(), cancelled)
            .await
    }

    async fn fetch_audio_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        let mut reason = SoundCreateFailure::AudioUnavailable;
        let mut order: Vec<_> = (0..self.providers.len()).collect();
        if hint.prefer_generated {
            order.sort_by_key(|&i| {
                let n = self.providers[i].0.as_str();
                if matches!(n, "elevenlabs-sfx" | "fal-ai-sfx") {
                    0
                } else {
                    1
                }
            });
        }
        for attempt in 0..order.len() {
            if cancelled() {
                return Err("cancelled".into());
            }
            let (_, provider) = &self.providers[order[attempt]];
            let failure = match provider
                .fetch_audio_planned(subject, qualifier, hint, cancelled)
                .await
            {
                Ok(asset) => match validate_audio_bytes(&asset.bytes) {
                    Ok(_) => return Ok(asset),
                    Err(_) => {
                        reason = SoundCreateFailure::AudioDecodeFailed;
                        "invalid_asset"
                    }
                },
                Err(err) if err == "cancelled" => return Err(err),
                Err(err) => {
                    if reason == SoundCreateFailure::AudioUnavailable {
                        reason = SoundCreateFailure::audio(&err);
                    }
                    "fetch_failed"
                }
            };
            log::warn!(event = "sounds_audio_attempt_failed", reason = failure;
                "Audio candidate unavailable");
            if attempt == 0
                && !cancelled()
                && let Some(decisions) = &self.decisions
            {
                prioritize_recovery(
                    decisions, &self.providers, &mut order[1..], "audio", failure,
                    subject, qualifier,
                ).await;
            }
        }
        check_media_cancelled(cancelled)?;
        Err(reason.code().into())
    }

    fn readiness_diagnostics(&self) -> Option<String> {
        Some(self.readiness().summary())
    }
}

/// A recommendation moves only one untried provider to the front. Every other
/// fallback retains its configured relative order.
async fn prioritize_recovery<T: ?Sized>(
    decisions: &DecisionSelector,
    providers: &[(String, Arc<T>)],
    remaining: &mut [usize],
    medium: &str,
    failure: &str,
    subject: &str,
    qualifier: Option<&str>,
) {
    if remaining.len() < 2 {
        return;
    }
    let bounded = |text: &str| {
        let mut end = text.len().min(128);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_string()
    };
    let mut context = BTreeMap::from([
        ("medium".into(), medium.into()),
        ("failure".into(), failure.into()),
        ("primary_provider".into(), providers[0].0.clone()),
        ("subject".into(), bounded(subject)),
    ]);
    if let Some(qualifier) = qualifier {
        context.insert("qualifier".into(), bounded(qualifier));
    }
    let request = DecisionRequest {
        goal: "Choose the most suitable remaining provider after the primary Sounds Pack media attempt failed. Prefer the configured fallback order when the facts favor no different source.".into(),
        context,
        choices: remaining.iter().enumerate().map(|(rank, &index)| {
            let name = &providers[index].0;
            let description = match name.as_str() {
                "wikimedia" => "Search the Wikimedia Commons library for a real photo.",
                "inaturalist" => "Look for a real wildlife or nature photo on iNaturalist.",
                "gemini-image" | "gemini-image-fallback" | "gemini-imagen" | "openai-images" => "Generate a new image from the subject and scene.",
                "freesound" | "openverse-audio" | "wikimedia-audio" => "Search a library of existing sound recordings.",
                "elevenlabs-sfx" | "fal-ai-sfx" => "Synthesize a new sound effect from the subject and scene.",
                _ => "Use the configured direct media source.",
            };
            DecisionChoice::new(name, format!("Fallback rank {}. {description}", rank + 1))
        }).collect(),
    };
    if let Some(chosen) = decisions.select(&request).await
        && let Some(position) = remaining.iter().position(|&index| providers[index].0 == chosen)
    {
        remaining[..=position].rotate_right(1);
    }
}

fn env_non_empty(var: &str) -> Option<String> {
    let raw = std::env::var(var).ok()?;
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

#[cfg(test)]
mod credit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovery_chooses_only_untried_providers_and_respects_cancellation() {
        use crate::decisions::{DecisionAnswer, DecisionError, DecisionProvider};
        use crate::sounds_pipeline::FixtureAudioProvider;
        use std::sync::Mutex;

        struct MediaAttempt {
            name: &'static str,
            succeeds: bool,
            calls: Arc<Mutex<Vec<&'static str>>>,
        }

        #[async_trait]
        impl AudioProvider for MediaAttempt {
            async fn fetch_audio(&self, subject: &str, qualifier: Option<&str>) -> Result<AudioAsset, String> {
                self.calls.lock().unwrap().push(self.name);
                if self.succeeds {
                    return FixtureAudioProvider::default().fetch_audio(subject, qualifier).await;
                }
                Err("raw provider failure".into())
            }
        }

        struct RecoveryDecision {
            answer: &'static str,
            cancel: Option<Arc<AtomicBool>>,
        }

        #[async_trait]
        impl DecisionProvider for RecoveryDecision {
            async fn decide(&self, request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
                assert_eq!(request.context["failure"], "fetch_failed");
                assert_eq!(request.context["subject"], "clockwork");
                assert_eq!(request.context["qualifier"], "underwater");
                assert_eq!(request.choices.iter().map(|choice| choice.id.as_str()).collect::<Vec<_>>(),
                    ["fallback_a", "fallback_b"]);
                if let Some(cancel) = &self.cancel {
                    cancel.store(true, Ordering::SeqCst);
                }
                Ok(DecisionAnswer { choice: self.answer.into(), confidence: 1.0 })
            }
        }

        for (answer, cancel_during_decision, expected) in [
            ("fallback_b", false, &["primary", "fallback_b", "fallback_a"][..]),
            ("primary", false, &["primary", "fallback_a"][..]),
            ("fallback_b", true, &["primary"][..]),
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let flag = Arc::new(AtomicBool::new(false));
            let decision = Arc::new(RecoveryDecision {
                answer, cancel: cancel_during_decision.then(|| Arc::clone(&flag)),
            });
            let selector = DecisionSelector::new(vec![decision], Duration::from_secs(1), 0.7).map(Arc::new);
            let providers = ["primary", "fallback_a", "fallback_b"].into_iter().map(|name| {
                let provider: Arc<dyn AudioProvider> = Arc::new(MediaAttempt {
                    name, succeeds: name == "fallback_a", calls: Arc::clone(&calls),
                });
                (name.into(), provider)
            }).collect();
            let chain = ChainedAudioProvider::new(providers).with_decisions(selector);
            let result = chain.fetch_audio_for_job("clockwork", Some("underwater"), &|| flag.load(Ordering::SeqCst)).await;
            if cancel_during_decision {
                assert_eq!(result.unwrap_err(), "cancelled");
            } else {
                assert!(result.is_ok());
            }
            assert_eq!(calls.lock().unwrap().as_slice(), expected);
        }
    }

    #[tokio::test]
    async fn cancellation_flag_aborts_before_http_request_and_debug_redacts_keys() {
        let cancel = Arc::new(AtomicBool::new(true));
        let vp = HttpVisualProvider::new(
            VisualBackend::GeminiImagen {
                endpoint: "http://127.0.0.1:1/imagen".into(),
                api_key: "secret-visual-key".into(),
                model: "imagen-3".into(),
            },
            Some(Duration::from_secs(2)),
            None,
            Some(cancel.clone()),
        )
        .unwrap();
        let dbg_v = format!("{vp:?}");
        assert!(!dbg_v.contains("secret-visual-key"));
        assert_eq!(vp.fetch_visual("duck", None).await.unwrap_err(), "cancelled");

        let ap = HttpAudioProvider::new(
            AudioBackend::ElevenLabsSfx {
                endpoint: "http://127.0.0.1:1/sfx".into(),
                api_key: "secret-audio-key".into(),
                duration_seconds: 2.0,
            },
            Some(Duration::from_secs(2)),
            None,
            Some(cancel),
        )
        .unwrap();
        let dbg_a = format!("{ap:?}");
        assert!(!dbg_a.contains("secret-audio-key"));
        assert_eq!(ap.fetch_audio("duck", None).await.unwrap_err(), "cancelled");
    }

    #[tokio::test]
    async fn chained_providers_fall_back_and_wrap_elevenlabs_pcm_as_wav() {
        use crate::sounds_pipeline::{encode_solid_jpeg, validate_wav_bytes};

        // 1. Raw PCM16 bytes from ElevenLabs SFX wrap cleanly into a valid RIFF/WAVE header.
        let raw_pcm: Vec<u8> = (0..4800i16)
            .flat_map(|i| ((i % 64) * 120).to_le_bytes())
            .collect();
        let wrapped = wrap_pcm16_as_wav_if_needed(raw_pcm, 24_000).unwrap();
        let info = validate_wav_bytes(&wrapped).unwrap();
        assert_eq!(info.sample_rate, 24_000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.duration_ms, 200);

        // MP3 bytes are rejected instead of mis-wrapped as PCM.
        assert!(wrap_pcm16_as_wav_if_needed(b"ID3\x03\x00\x00\x00\x00".to_vec(), 24_000).is_err());

        // 2. ChainedVisualProvider skips invalid/failing primary and succeeds on fallback.
        struct BadVisual;
        #[async_trait]
        impl VisualProvider for BadVisual {
            async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
                // Portrait image fails validation -> chain falls back!
                Ok(VisualAsset {
                    bytes: encode_solid_jpeg(400, 800, [10, 10, 10], 80)?,
                    extension: "jpg".into(),
                    generated: false,
                    provenance: "bad".into(),
                })
            }
        }
        struct GoodVisual;
        #[async_trait]
        impl VisualProvider for GoodVisual {
            async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
                Ok(VisualAsset {
                    bytes: encode_solid_jpeg(1280, 800, [40, 120, 80], 82)?,
                    extension: "jpg".into(),
                    generated: true,
                    provenance: "fallback-imagen".into(),
                })
            }
        }

        let vchain = ChainedVisualProvider::new(vec![
            ("wikimedia".into(), Arc::new(BadVisual)),
            ("gemini-imagen".into(), Arc::new(GoodVisual)),
        ]);
        let v_asset = vchain.fetch_visual("cat", None).await.unwrap();
        assert_eq!(v_asset.provenance, "fallback-imagen");

        // 3. ChainedAudioProvider skips failing primary and succeeds on fallback.
        struct FailAudio;
        #[async_trait]
        impl AudioProvider for FailAudio {
            async fn fetch_audio(&self, _: &str, _: Option<&str>) -> Result<AudioAsset, String> {
                Err("404 not found".into())
            }
        }
        struct GoodAudio(Vec<u8>);
        #[async_trait]
        impl AudioProvider for GoodAudio {
            async fn fetch_audio(&self, _: &str, _: Option<&str>) -> Result<AudioAsset, String> {
                Ok(AudioAsset {
                    bytes: self.0.clone(),
                    generated: true,
                    provenance: "elevenlabs-sfx".into(),
                })
            }
        }

        let achain = ChainedAudioProvider::new(vec![
            ("freesound".into(), Arc::new(FailAudio)),
            ("elevenlabs-sfx".into(), Arc::new(GoodAudio(wrapped))),
        ]);
        let a_asset = achain.fetch_audio("cat", None).await.unwrap();
        assert_eq!(a_asset.provenance, "elevenlabs-sfx");
    }

    #[tokio::test]
    async fn planned_fetch_prefers_generated_for_fictional_and_filters_bad_wikimedia_titles() {
        let bad_wiki = json!({
            "query": {
                "pages": {
                    "1": {
                        "title": "File:Trumpet disassembled parts on towel.jpg",
                        "imageinfo": [{ "mime": "image/jpeg", "width": 1600, "height": 1000, "url": "https://example.org/bad.jpg" }]
                    },
                    "2": {
                        "title": "File:Brass trumpet solo instrument.jpg",
                        "imageinfo": [{ "mime": "image/jpeg", "width": 1600, "height": 1000, "url": "https://example.org/good.jpg" }]
                    }
                }
            }
        });
        assert_eq!(
            pick_wikimedia_landscape_image_url(&bad_wiki).as_deref(),
            Some("https://example.org/good.jpg")
        );

        let bad_audio = json!({
            "results": [
                { "title": "Human voice cow moo imitation", "duration": 2500, "url": "https://example.org/bad.ogg" },
                { "title": "Wind blowing across meadow", "duration": 3000, "url": "https://example.org/off_subject.ogg" },
                { "title": "Real farm cow moo field recording", "duration": 3100, "url": "https://example.org/good.ogg" }
            ]
        });
        assert_eq!(
            pick_openverse_audio_url(&bad_audio, "cow").as_deref(),
            Some("https://example.org/good.ogg")
        );
        // Tractor query must reject generic farm/wind clips lacking 'tractor'.
        let off_subject_tractor = json!({
            "results": [
                { "title": "Farm wind and birds ambience", "duration": 3000, "url": "https://example.org/wind.ogg" }
            ]
        });
        assert_eq!(pick_openverse_audio_url(&off_subject_tractor, "farm tractor diesel"), None);

        struct TagVisual(&'static str, bool);
        #[async_trait]
        impl VisualProvider for TagVisual {
            async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
                Ok(VisualAsset {
                    bytes: crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [40, 50, 60], 80)?,
                    extension: "jpg".into(),
                    generated: self.1,
                    provenance: self.0.into(),
                })
            }
        }
        let chain = ChainedVisualProvider::new(vec![
            ("wikimedia".into(), Arc::new(TagVisual("real-wiki", false))),
            ("gemini-image".into(), Arc::new(TagVisual("gen-gemini", true))),
        ]);
        let real = chain
            .fetch_visual_planned("capybara", None, &MediaFetchHint::default(), &|| false)
            .await
            .unwrap();
        assert_eq!(real.provenance, "real-wiki");

        let fict = chain
            .fetch_visual_planned(
                "dragon",
                None,
                &MediaFetchHint {
                    prefer_generated: true,
                    ..Default::default()
                },
                &|| false,
            )
            .await
            .unwrap();
        assert_eq!(fict.provenance, "gen-gemini");
        assert!(fict.generated);
    }

    #[test]
    fn validate_cloud_download_url_blocks_ssrf_and_allows_public_https() {
        let imds_url = format!("http://{}.{}.{}.{}/latest", 169, 254, 169, 254);
        let rfc1918_url = format!("http://{}.{}.1.10/x", 192, 168);
        let rfc1918_10_url = format!("https://{}.0.0.5/internal", 10);
        let mapped_imds_url = format!("https://[::ffff:{}.{}.{}.{}]/mapped", 169, 254, 169, 254);
        let mdns_url = format!("https://{}.local/image.png", "printer");
        for bad in [
            "http://127.0.0.1:8765/mcp",
            imds_url.as_str(),
            rfc1918_url.as_str(),
            "file:///etc/passwd",
            "https://localhost:8443/secret",
            rfc1918_10_url.as_str(),
            "https://[::1]/loopback",
            "https://[fe80::1]/link-local",
            mapped_imds_url.as_str(),
            mdns_url.as_str(),
        ] {
            assert!(
                validate_cloud_download_url(bad, false).is_err(),
                "expected SSRF rejection for {bad}"
            );
        }
        assert!(validate_cloud_download_url("https://cdn.example.com/image.png", false).is_ok());
        // Test-mode allowance permits loopback HTTP mocks while still blocking IMDS/RFC1918/file.
        assert!(validate_cloud_download_url("http://127.0.0.1:8080/mock.png", true).is_ok());
        assert!(validate_cloud_download_url(&imds_url, true).is_err());
        assert!(validate_cloud_download_url("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn normalize_wav_to_pcm16_clickfree_converts_float32_and_eliminates_start_click() {
        // Build a synthetic stereo 32-bit IEEE float WAV starting at full-scale cosine (+0.9) click!
        let sr = 16_000u32;
        let frames = 16_000usize; // 1.0 s (>= 0.65 s Nest-grade minimum)
        let mut data = Vec::with_capacity(frames * 8);
        for i in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sr as f32);
            let v = (0.9f32 * phase.cos()).to_le_bytes();
            data.extend_from_slice(&v);
            data.extend_from_slice(&v);
        }
        let mut wav = Vec::with_capacity(44 + data.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 8).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);

        let clean = normalize_wav_to_pcm16_clickfree(wav).unwrap();
        let info = validate_audio_bytes(&clean).unwrap();
        assert_eq!(info.format, "wav");
        assert_eq!(info.channels, 1);
        assert_eq!(info.sample_rate, sr);
        // First 2 ms must stay strictly below 300 counts even for a full-scale onset signal.
        let first_2ms_frames = (sr as usize * 2) / 1000;
        let first_2ms_peak = clean[44..]
            .chunks_exact(2)
            .take(first_2ms_frames)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert_eq!(i16::from_le_bytes([clean[44], clean[45]]), 0);
        assert!(
            first_2ms_peak < 300,
            "expected click-free onset (<300 counts in first 2 ms), got {first_2ms_peak}"
        );
    }

    #[test]
    fn reject_line_art_or_white_cutout_blocks_engraving_and_passes_natural_scene() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let white_cutout = encode_solid_jpeg(1280, 800, [252, 252, 252], 82).unwrap();
        assert!(reject_line_art_or_white_cutout(&white_cutout).is_err());

        let rich_scene = encode_solid_jpeg(1280, 800, [48, 96, 62], 82).unwrap();
        assert!(reject_line_art_or_white_cutout(&rich_scene).is_ok());
    }

    #[test]
    fn build_fal_sfx_payload_uses_elevenlabs_v3_pcm24k_and_stable_audio_int_seconds() {
        let el = build_fal_sfx_payload(DEFAULT_FAL_SFX_ENDPOINT, "duck quack", 4.0);
        assert_eq!(el["text"], "duck quack");
        assert_eq!(el["output_format"], "pcm_24000");
        assert_eq!(el["duration_seconds"], 4.0);

        let sa = build_fal_sfx_payload(
            "https://fal.run/fal-ai/stable-audio-25/text-to-audio",
            "duck quack",
            3.5,
        );
        assert_eq!(sa["prompt"], "duck quack");
        assert_eq!(sa["seconds_total"], 4);
    }

    #[test]
    fn default_visual_model_and_seamless_prompt_invariants() {
        assert_eq!(DEFAULT_GEMINI_IMAGE_MODEL, "gemini-nano-banana-2.1");
        assert_eq!(
            DEFAULT_FAL_SFX_ENDPOINT,
            "https://fal.run/fal-ai/elevenlabs/sound-effects/v3"
        );
        let prompt = build_visual_prompt("tuba", None);
        assert!(prompt.contains("NO vertical seam lines"));
        assert!(prompt.contains("natural upright orientation"));
        assert!(
            !prompt.contains('%'),
            "literal percentage crop zones induce vertical outpaint seams: {prompt}"
        );
    }

    #[test]
    fn model_segment_direct_endpoint_ssrf_and_image_bomb_guards() {
        assert!(validate_model_segment("").is_err());
        for bad_model in ["../other", "imagen/3", "imagen?x=1", "imagen#frag", "bad model"] {
            assert!(
                validate_model_segment(bad_model).is_err(),
                "expected rejection for model '{bad_model}'"
            );
            assert!(HttpVisualProvider::gemini_generate_image("k", Some(bad_model)).is_err());
            assert!(HttpVisualProvider::gemini_imagen("k", Some(bad_model)).is_err());
        }
        assert!(validate_model_segment(DEFAULT_GEMINI_IMAGE_MODEL).is_ok());

        let imds_url = format!("http://{}.{}.{}.{}/latest", 169, 254, 169, 254);
        assert!(validate_direct_endpoint_url(&imds_url).is_err());
        assert!(validate_direct_endpoint_url("file:///etc/passwd").is_err());
        let lan_url = format!("http://{}.{}.{}.{}/img", 192, 168, 1, 50);
        assert!(validate_direct_endpoint_url(&lan_url).is_err());
        assert!(validate_direct_endpoint_url("http://127.0.0.1:8080/visual").is_ok());
        assert!(validate_direct_endpoint_url("https://cdn.example.com/visual").is_ok());

        let bomb = crate::sounds_pipeline::encode_png_header_only(20_000, 20_000);
        let err1 = reject_line_art_or_white_cutout(&bomb).unwrap_err();
        assert!(err1.contains("exceed safe bounds"), "{err1}");
        let err2 = normalize_generated_landscape_16_10(&bomb).unwrap_err();
        assert!(err2.contains("exceed safe bounds"), "{err2}");
    }

    #[test]
    fn provenance_removes_userinfo_query_and_fragment() {
        let url = "https://fixture-user:fixture-password@cdn.example.com:8443/duck.wav?api_key=fixture-key#preview";
        assert_eq!(
            sanitize_media_provenance(url),
            "https://cdn.example.com:8443/duck.wav"
        );
        assert_eq!(
            sanitize_media_provenance(&format!("http-direct:{url}")),
            "http-direct:https://cdn.example.com:8443/duck.wav"
        );
        assert_eq!(sanitize_media_provenance("gemini-image:model"), "gemini-image:model");
    }

    #[tokio::test]
    async fn audio_fetch_cancels_during_search_and_candidate_body_reads() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for stall_candidate in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let search_result = json!({
                "results": [
                    {"title": "Duck quack", "url": format!("{endpoint}/first.wav")},
                    {"title": "Duck quack", "url": format!("{endpoint}/second.wav")},
                ]
            })
            .to_string();
            let reached = Arc::new(tokio::sync::Notify::new());
            let server_reached = Arc::clone(&reached);
            let server = tokio::spawn(async move {
                for candidate in [false, true] {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    stream.read_line(&mut request).await.unwrap();
                    assert!(if candidate {
                        request.starts_with("GET /first.wav ")
                    } else {
                        request.starts_with("GET /search?")
                    }, "{request}");
                    loop {
                        let mut line = String::new();
                        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    if candidate || !stall_candidate {
                        stream
                            .get_mut()
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 300\r\n\r\npartial")
                            .await
                            .unwrap();
                        server_reached.notify_one();
                        std::future::pending::<()>().await;
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{search_result}",
                        search_result.len()
                    );
                    stream.get_mut().write_all(response.as_bytes()).await.unwrap();
                }
            });
            let provider = HttpAudioProvider::new(
                AudioBackend::OpenverseAudioSearch {
                    endpoint: format!("{endpoint}/search"),
                },
                Some(Duration::from_secs(10)),
                None,
                None,
            )
            .unwrap();
            let cancelled = AtomicBool::new(false);
            let check = || cancelled.load(Ordering::Acquire);
            let hint = MediaFetchHint::default();
            let operation = provider.fetch_audio_planned("duck", None, &hint, &check);
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                let (result, ()) = tokio::join!(operation, async {
                    reached.notified().await;
                    cancelled.store(true, Ordering::Release);
                });
                result
            })
            .await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert_eq!(result.unwrap().unwrap_err(), "cancelled");
        }
    }

    #[cfg(unix)]
    #[test]
    fn audio_transcode_drains_full_stderr_and_reaps_a_stalled_child() {
        use std::process::Command;

        let mut noisy = Command::new("/bin/sh");
        noisy.args(["-ec", "head -c 262144 /dev/zero >&2; exec head -c 44 /dev/zero"]);
        assert_eq!(
            run_audio_transcode(&mut noisy, vec![], "fixture", Duration::from_secs(3), &|| false)
                .unwrap()
                .len(),
            44
        );

        let mut stalled = Command::new("/bin/sh");
        stalled.args(["-c", "exec sleep 30"]);
        let started = std::time::Instant::now();
        let result = run_audio_transcode(
            &mut stalled,
            vec![0; 256 * 1024],
            "fixture",
            Duration::from_secs(3),
            &|| started.elapsed() >= Duration::from_millis(100),
        );
        assert_eq!(result.unwrap_err(), "cancelled");
        assert!(started.elapsed() < Duration::from_secs(2));

        let mut stalled = Command::new("/bin/sh");
        stalled.args(["-c", "exec sleep 30"]);
        assert_eq!(
            run_audio_transcode(&mut stalled, vec![], "fixture", Duration::from_millis(100), &|| false)
                .unwrap_err(),
            "fixture transcode timed out"
        );
    }

    async fn spawn_mock_json_server(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let hdr = String::from_utf8_lossy(&buf[..end]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                if let Some(end) = header_end {
                    let slice = &buf[end..buf.len().min(end + content_len)];
                    if let Ok(json_req) = serde_json::from_slice::<Value>(slice) {
                        recorded_bg.lock().unwrap().push(json_req);
                    }
                }
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}/v1beta/models/test:generateContent"), recorded)
    }

    #[tokio::test]
    async fn gemini_generate_image_retries_503_and_requests_1k_size() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        assert_eq!(
            DEFAULT_GEMINI_RETRY_DELAYS,
            [
                Duration::from_millis(500),
                Duration::from_millis(1500),
                Duration::from_millis(3500),
            ]
        );
        let jpg = encode_solid_jpeg(1280, 800, [44, 110, 72], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let ok_body = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "inlineData": { "mimeType": "image/jpeg", "data": b64 } }] }
            }]
        })
        .to_string();
        let err_503 = json!({
            "error": { "code": 503, "status": "UNAVAILABLE", "message": "temporary capacity spike" }
        })
        .to_string();

        let (endpoint, recorded) = spawn_mock_json_server(vec![
            (503, err_503.clone()),
            (503, err_503),
            (200, ok_body),
        ])
        .await;

        let provider = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint,
                api_key: "secret-test-key".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap()
        .with_retry_delays([Duration::from_millis(10), Duration::from_millis(20)]);

        let asset = provider.fetch_visual("cat", None).await.unwrap();
        assert!(asset.generated);
        assert_eq!(asset.provenance, format!("gemini-image:{DEFAULT_GEMINI_IMAGE_MODEL}"));

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3, "expected 1 initial + 2 retries on 503");
        assert_eq!(
            reqs[0].pointer("/generationConfig/imageConfig/aspectRatio"),
            Some(&json!("16:9"))
        );
        assert_eq!(
            reqs[0].pointer("/generationConfig/imageConfig/imageSize"),
            Some(&json!("1K"))
        );
    }

    #[tokio::test]
    async fn gemini_generate_image_softens_prompt_once_on_image_safety() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let jpg = encode_solid_jpeg(1280, 800, [90, 120, 150], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let safety_body = json!({
            "promptFeedback": { "blockReason": "SAFETY" },
            "candidates": [{ "finishReason": "IMAGE_SAFETY" }]
        })
        .to_string();
        let ok_body = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "inlineData": { "mimeType": "image/jpeg", "data": b64 } }] }
            }]
        })
        .to_string();

        let (endpoint, recorded) =
            spawn_mock_json_server(vec![(200, safety_body.clone()), (200, ok_body)]).await;
        let provider = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint,
                api_key: "secret-test-key".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap()
        .with_retry_delays([Duration::from_millis(5), Duration::from_millis(10)]);

        let hint = MediaFetchHint {
            generation_prompt: Some("National-Geographic-grade Kid-recognizable photo of baby".into()),
            ..Default::default()
        };
        let asset = provider
            .fetch_visual_planned("baby", None, &hint, &|| false)
            .await
            .unwrap();
        assert!(asset.generated);

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first_prompt = reqs[0].pointer("/contents/0/parts/0/text").unwrap().as_str().unwrap();
        assert!(!first_prompt.contains("National-Geographic-grade"));
        assert!(!first_prompt.contains("Kid-recognizable"));
        let second_prompt = reqs[1].pointer("/contents/0/parts/0/text").unwrap().as_str().unwrap();
        assert!(
            second_prompt.contains("storybook illustration") && second_prompt.contains("baby"),
            "safety retry must switch to gentle storybook prompt: {second_prompt}"
        );

        // Repeated IMAGE_SAFETY must NOT loop infinitely — stops after 1 safety soften retry!
        let (endpoint_fail, recorded_fail) =
            spawn_mock_json_server(vec![(200, safety_body.clone()), (200, safety_body)]).await;
        let provider_fail = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint: endpoint_fail,
                api_key: "secret-test-key".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();
        let err = provider_fail.fetch_visual("baby", None).await.unwrap_err();
        assert!(err.contains("IMAGE_SAFETY") || err.contains("SAFETY"), "{err}");
        assert_eq!(recorded_fail.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn gemini_visual_chain_parses_4kb_error_and_falls_back_to_secondary_model() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let entries = ChainedVisualProvider::gemini_visual_chain_entries("k", None).unwrap();
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["gemini-image", "gemini-image-fallback", "gemini-imagen"]
        );
        assert_eq!(DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL, "gemini-3.1-flash-lite-image");

        let err_404 = json!({
            "error": { "code": 404, "status": "NOT_FOUND", "message": "model gemini-nano-banana-2.1 unavailable" }
        })
        .to_string();
        let (bad_ep, _) = spawn_mock_json_server(vec![(404, err_404)]).await;
        let primary = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint: bad_ep,
                api_key: "k".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();
        let err_msg = primary.fetch_visual("otter", None).await.unwrap_err();
        assert!(
            err_msg.contains("NOT_FOUND") && err_msg.contains("unavailable"),
            "error body snippet missing: {err_msg}"
        );

        let jpg = encode_solid_jpeg(1280, 800, [50, 90, 130], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let ok_body = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "inlineData": { "mimeType": "image/jpeg", "data": b64 } }] }
            }]
        })
        .to_string();
        let (good_ep, _) = spawn_mock_json_server(vec![(200, ok_body)]).await;
        let fallback = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint: good_ep,
                api_key: "k".into(),
                model: DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();

        let chain = ChainedVisualProvider::new(vec![
            ("gemini-image".into(), Arc::new(primary)),
            ("gemini-image-fallback".into(), Arc::new(fallback)),
        ]);
        let asset = chain.fetch_visual("otter", None).await.unwrap();
        assert_eq!(
            asset.provenance,
            format!("gemini-image:{DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL}")
        );
    }

    #[test]
    fn chained_audio_and_visual_from_state_dir_reads_ai_auth_json() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("ai-auth.json");
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&json!({
                "providers": {
                    "gemini": { "credential": "gm-key-test", "source": "test", "updated_at": 1 },
                    "freesound": { "credential": "fs-key-test", "source": "test", "updated_at": 1 },
                    "elevenlabs": { "credential": "el-key-test", "source": "test", "updated_at": 1 },
                    "fal": { "credential": "fal-key-test", "source": "test", "updated_at": 1 }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let audio = ChainedAudioProvider::from_state_dir(dir.path()).unwrap();
        let audio_names = audio.provider_names();
        assert!(audio_names.contains(&"freesound"), "{audio_names:?}");
        assert!(audio_names.contains(&"elevenlabs-sfx"), "{audio_names:?}");
        assert!(audio_names.contains(&"fal-ai-sfx"), "{audio_names:?}");

        let visual = ChainedVisualProvider::from_state_dir(dir.path()).unwrap();
        let visual_names = visual.provider_names();
        assert!(visual_names.contains(&"gemini-image"), "{visual_names:?}");
        assert!(visual_names.contains(&"gemini-image-fallback"), "{visual_names:?}");
        assert!(visual_names.contains(&"gemini-imagen"), "{visual_names:?}");
        assert!(visual.critic.is_some(), "Gemini visual critic must auto-enable when Gemini key is present");
    }

    #[tokio::test]
    async fn gemini_generate_image_self_heals_image_size_400_retries_stop_and_enforces_safety_and_pii() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let jpg = encode_solid_jpeg(1280, 800, [48, 130, 88], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let err_400 = json!({
            "error": { "code": 400, "status": "INVALID_ARGUMENT", "message": "Unknown name \"imageSize\" at generation_config.image_config" }
        })
        .to_string();
        let stop_no_img = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "text": "Here is a description instead of an image." }] }
            }]
        })
        .to_string();
        let ok_body = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "inlineData": { "mimeType": "image/jpeg", "data": b64 } }] }
            }]
        })
        .to_string();

        // 1. Self-heal 400 imageSize -> omit imageSize -> retry STOP-without-image -> succeed!
        let (endpoint, recorded) = spawn_mock_json_server(vec![
            (400, err_400),
            (200, stop_no_img),
            (200, ok_body.clone()),
        ])
        .await;
        let provider = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint,
                api_key: "secret-key".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap()
        .with_retry_delays([Duration::from_millis(5), Duration::from_millis(10)]);

        let hint = MediaFetchHint {
            generation_prompt: Some("Photo of a red tractor for alice@ha.example with Noa".into()),
            blocked_pii_names: vec!["Noa".into()],
            reference_image_bytes: Some(jpg.clone()),
            ..Default::default()
        };
        let asset = provider
            .fetch_visual_planned("tractor", None, &hint, &|| false)
            .await
            .unwrap();
        assert!(asset.generated);

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3, "expected 400 self-heal + STOP retry + final success");
        // Verify BLOCK_LOW_AND_ABOVE safety settings and IMAGE+TEXT modalities on every call.
        assert_eq!(
            reqs[0].pointer("/safetySettings/0/threshold"),
            Some(&json!("BLOCK_LOW_AND_ABOVE"))
        );
        assert_eq!(reqs[0].pointer("/safetySettings").unwrap().as_array().unwrap().len(), 5);
        assert_eq!(
            reqs[0].pointer("/generationConfig/responseModalities"),
            Some(&json!(["IMAGE", "TEXT"]))
        );
        // Reference image inlineData passed for Phase 4 remix support.
        assert!(reqs[0].pointer("/contents/0/parts/0/inlineData/data").is_some());
        // PII email & household name scrubbed before cloud call.
        let p0 = reqs[0].pointer("/contents/0/parts/1/text").unwrap().as_str().unwrap();
        assert!(!p0.contains("alice@ha.example"), "email leaked: {p0}");
        assert!(!p0.contains("Noa"), "household name leaked: {p0}");
        // First request sent imageSize=1K; second request after 400 omitted imageSize!
        assert_eq!(reqs[0].pointer("/generationConfig/imageConfig/imageSize"), Some(&json!("1K")));
        assert!(reqs[1].pointer("/generationConfig/imageConfig/imageSize").is_none());
        // Third request softened prompt after STOP-without-image.
        let p2 = reqs[2].pointer("/contents/0/parts/1/text").unwrap().as_str().unwrap();
        assert!(p2.contains("storybook illustration"), "{p2}");

        // 2. Negative control: unsafe/NSFW prompt must be blocked BEFORE any HTTP call.
        let (never_ep, never_rec) = spawn_mock_json_server(vec![(200, ok_body)]).await;
        let provider_block = HttpVisualProvider::new(
            VisualBackend::GeminiGenerateImage {
                endpoint: never_ep,
                api_key: "secret-key".into(),
                model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();
        let bad_hint = MediaFetchHint {
            generation_prompt: Some("explicit porn gore graphic scene".into()),
            ..Default::default()
        };
        assert!(
            provider_block
                .fetch_visual_planned("scene", None, &bad_hint, &|| false)
                .await
                .is_err()
        );
        assert!(never_rec.lock().unwrap().is_empty(), "blocked prompt must never send HTTP request");
    }

    #[tokio::test]
    async fn openai_images_omits_response_format_for_gpt_image_models() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let jpg = encode_solid_jpeg(1280, 800, [80, 90, 120], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let ok_body = json!({ "data": [{ "b64_json": b64 }] }).to_string();

        let (ep_gpt, rec_gpt) = spawn_mock_json_server(vec![(200, ok_body.clone())]).await;
        let p_gpt = HttpVisualProvider::new(
            VisualBackend::OpenAiImages {
                endpoint: ep_gpt,
                api_key: "sk-test".into(),
                model: "gpt-image-2.6-flare".into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();
        let asset = p_gpt.fetch_visual("owl", None).await.unwrap();
        assert!(asset.generated);
        let reqs_gpt = rec_gpt.lock().unwrap();
        assert!(
            reqs_gpt[0].get("response_format").is_none(),
            "gpt-image-* models reject response_format"
        );

        let (ep_dalle, rec_dalle) = spawn_mock_json_server(vec![(200, ok_body)]).await;
        let p_dalle = HttpVisualProvider::new(
            VisualBackend::OpenAiImages {
                endpoint: ep_dalle,
                api_key: "sk-test".into(),
                model: "dall-e-3".into(),
            },
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .unwrap();
        p_dalle.fetch_visual("owl", None).await.unwrap();
        assert_eq!(rec_dalle.lock().unwrap()[0]["response_format"], "b64_json");
    }

    #[tokio::test]
    async fn openai_gpt_image_usage_avoids_double_charging_in_api_usage_ledger() {
        use crate::sounds_pipeline::encode_solid_jpeg;

        let jpg = encode_solid_jpeg(1280, 800, [80, 90, 120], 82).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        let body_with_usage = json!({
            "data": [{ "b64_json": b64 }],
            "usage": {
                "input_tokens": 100,
                "output_tokens": 1000,
                "total_tokens": 1100
            }
        })
        .to_string();

        for model in ["gpt-image-1", "gpt-image-2.6-flare"] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(crate::api_usage::ApiUsageStore::open(dir.path()).unwrap());
            let (ep, _rec) = spawn_mock_json_server(vec![(200, body_with_usage.clone())]).await;
            let provider = HttpVisualProvider::new(
                VisualBackend::OpenAiImages {
                    endpoint: ep,
                    api_key: "sk-test".into(),
                    model: model.into(),
                },
                Some(Duration::from_secs(5)),
                None,
                None,
            )
            .unwrap()
            .with_api_usage(Some(Arc::clone(&store)));

            let asset = provider.fetch_visual("owl", None).await.unwrap();
            assert!(asset.generated);

            let summary = store.summary();
            assert_eq!(summary.month.image_generations, 1);
            assert_eq!(summary.month.input_tokens, 100);
            assert_eq!(summary.month.output_tokens, 1000);
            // 100 * $5/1M ($0.0005) + 1000 * $40/1M ($0.04) = $0.0405 (NOT double-charged $0.0805).
            assert!(
                (summary.month_cost_usd - 0.0405).abs() < 1e-6,
                "{model}: expected 0.0405, got {}",
                summary.month_cost_usd
            );
        }
    }

    #[test]
    fn normalize_audio_to_nest_pcm16_wav_enforces_4_5s_cap_preserves_tractor_and_decodes_opus() {
        use crate::sounds_pipeline::validate_wav_bytes;

        // 1. 12-second continuous WAV is trimmed to <= 4.5s and click-free.
        let sr = 24_000u32;
        let samples_12s: Vec<i16> = (0..(sr as usize * 12))
            .map(|i| ((i as f32 * 0.06).sin() * 14_000.0) as i16)
            .collect();
        let long_wav = encode_pcm16_wav(&samples_12s, sr, 1);
        let mastered = normalize_audio_to_nest_pcm16_wav(long_wav, None).unwrap();
        let info = validate_wav_bytes(&mastered).unwrap();
        assert!(info.duration_ms <= 4_550, "expected <= 4.5s, got {} ms", info.duration_ms);
        assert!(info.duration_ms >= 4_400, "expected ~4.5s window, got {} ms", info.duration_ms);

        // 2. Tractor regression: 40 ms loud ignition clunk (0.95) followed by 3.0 s steady 0.14 rumble
        // must NOT get sliced down to a 0.35 s click!
        let mut tractor = vec![0i16; sr as usize * 4];
        for (i, s) in tractor.iter_mut().enumerate().take(sr as usize * 3 + 960) {
            if i < 960 {
                *s = ((i as f32 * 0.25).sin() * 30_000.0) as i16;
            } else {
                *s = ((i as f32 * 0.04).sin() * 4_500.0) as i16;
            }
        }
        let tractor_wav = encode_pcm16_wav(&tractor, sr, 1);
        let tractor_master = normalize_audio_to_nest_pcm16_wav(tractor_wav, None).unwrap();
        let t_info = validate_wav_bytes(&tractor_master).unwrap();
        assert!(
            t_info.duration_ms >= 2_800 && t_info.duration_ms <= 4_550,
            "tractor rumble must survive ignition transient (got {} ms)",
            t_info.duration_ms
        );

        // 3. Pathological 0.20 s click inside 3.0 s of silence must be rejected (< 0.65 s active).
        let mut click_only = vec![0i16; sr as usize * 3];
        for (i, s) in click_only.iter_mut().enumerate().take((sr as usize) / 5) {
            *s = ((i as f32 * 0.2).sin() * 20_000.0) as i16;
        }
        let click_wav = encode_pcm16_wav(&click_only, sr, 1);
        let err = normalize_audio_to_nest_pcm16_wav(click_wav, None).unwrap_err();
        assert!(err.contains("active signal too short"), "{err}");

        // 3b. Standalone 0.40 s short click (< 0.65 s) is ALSO rejected (no <1.2 s loophole).
        let short_400ms: Vec<i16> = (0..((sr as usize * 4) / 10))
            .map(|i| ((i as f32 * 0.15).sin() * 16_000.0) as i16)
            .collect();
        let short_wav = encode_pcm16_wav(&short_400ms, sr, 1);
        let err_short = normalize_audio_to_nest_pcm16_wav(short_wav, None).unwrap_err();
        assert!(err_short.contains("active signal too short"), "{err_short}");

        // 4. Real Ogg/Opus fixture from crates/audio decodes via Symphonia into mono f32 PCM.
        let opus_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../audio/fixtures/clip-tone.opus");
        let opus_bytes = std::fs::read(&opus_path).expect("read clip-tone.opus fixture");
        let (opus_mono, opus_sr) =
            decode_ogg_to_mono_f32(opus_bytes).expect("decode clip-tone.opus via symphonia");
        assert!(!opus_mono.is_empty() && opus_sr >= 8_000);
    }

    #[tokio::test]
    async fn visual_critic_rejects_unsafe_or_mismatched_and_falls_back_to_safe_candidate() {
        use crate::sounds_pipeline::encode_solid_jpeg;
        use std::sync::atomic::AtomicUsize;

        struct StaticVisual(&'static str, [u8; 3]);
        #[async_trait]
        impl VisualProvider for StaticVisual {
            async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
                Ok(VisualAsset {
                    bytes: encode_solid_jpeg(1280, 800, self.1, 82)?,
                    extension: "jpg".into(),
                    generated: true,
                    provenance: self.0.into(),
                })
            }
        }

        // First candidate rejected for unsafe, second rejected for mismatch, third passes.
        let calls = Arc::new(AtomicUsize::new(0));
        struct SequenceCritic(Arc<AtomicUsize>);
        #[async_trait]
        impl VisualCritic for SequenceCritic {
            async fn inspect(&self, _: &str, _: Option<&str>, _: &[u8]) -> Result<VisualCriticVerdict, String> {
                match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(VisualCriticVerdict {
                        family_safe: false,
                        subject_match: true,
                        reason: "unsafe test negative control".into(),
                    }),
                    1 => Ok(VisualCriticVerdict {
                        family_safe: true,
                        subject_match: false,
                        reason: "wrong subject (commercial airliner instead of jet)".into(),
                    }),
                    _ => Ok(VisualCriticVerdict {
                        family_safe: true,
                        subject_match: true,
                        reason: "clean family-safe match".into(),
                    }),
                }
            }
        }

        let chain = ChainedVisualProvider::new(vec![
            ("first".into(), Arc::new(StaticVisual("p1", [100, 30, 30]))),
            ("second".into(), Arc::new(StaticVisual("p2", [30, 100, 30]))),
            ("third".into(), Arc::new(StaticVisual("p3", [30, 60, 140]))),
        ])
        .with_critic(Some(Arc::new(SequenceCritic(calls))));
        let asset = chain.fetch_visual("fighter jet", None).await.unwrap();
        assert_eq!(asset.provenance, "p3");

        // GeminiVisualCritic HTTP fail-closed verification (promptFeedback.blockReason=SAFETY).
        let blocked_resp = json!({ "promptFeedback": { "blockReason": "SAFETY" } }).to_string();
        let (ep, rec) = spawn_mock_json_server(vec![(200, blocked_resp)]).await;
        let critic = GeminiVisualCritic::with_endpoint(ep, "k", DEFAULT_VISUAL_CRITIC_MODEL).unwrap();
        let jpg = encode_solid_jpeg(1280, 800, [50, 90, 70], 80).unwrap();
        let verdict = critic.inspect("tractor", None, &jpg).await.unwrap();
        assert!(!verdict.family_safe);
        assert_eq!(
            rec.lock().unwrap()[0].pointer("/safetySettings/0/threshold"),
            Some(&json!("BLOCK_LOW_AND_ABOVE"))
        );

        // Critic transport/HTTP errors MUST fail closed (never allow unverified image through).
        struct ErrorCritic;
        #[async_trait]
        impl VisualCritic for ErrorCritic {
            async fn inspect(&self, _: &str, _: Option<&str>, _: &[u8]) -> Result<VisualCriticVerdict, String> {
                Err("timeout".into())
            }
        }
        let fail_closed_chain = ChainedVisualProvider::new(vec![(
            "first".into(),
            Arc::new(StaticVisual("p1", [80, 90, 100])),
        )])
        .with_critic(Some(Arc::new(ErrorCritic)));
        assert!(
            fail_closed_chain.fetch_visual("cat", None).await.is_err(),
            "visual critic error must fail closed"
        );
    }

    #[tokio::test]
    #[ignore = "live paid Gemini API remix eval; set QUACK_RUN_LIVE_PHASE4_EVAL=1"]
    async fn live_phase4_gemini_image_remix_and_visual_critic_eval() {
        if std::env::var("QUACK_RUN_LIVE_PHASE4_EVAL").as_deref() != Ok("1") {
            return;
        }
        let mut gemini_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .unwrap_or_default();
        if gemini_key.trim().is_empty()
            && let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
            && let Ok(raw) = std::fs::read_to_string(home.join(".config/quack/secrets.env"))
        {
            for line in raw.lines() {
                let mut s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                if let Some(rest) = s.strip_prefix("export ") {
                    s = rest.trim();
                }
                if let Some((k, v)) = s.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if (k == "GEMINI_API_KEY" || k == "GOOGLE_API_KEY") && !v.is_empty() {
                        gemini_key = v.to_string();
                        break;
                    }
                }
            }
        }
        assert!(
            !gemini_key.trim().is_empty(),
            "GEMINI_API_KEY must be set in env or ~/.config/quack/secrets.env for live Phase 4 eval"
        );
        let dir = tempfile::tempdir().unwrap();
        let auth_json = json!({
            "providers": {
                "gemini": { "credential": gemini_key, "source": "live-eval", "updated_at": 1 }
            }
        });
        let auth_path = dir.path().join("ai-auth.json");
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&auth_json).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let provider = ChainedVisualProvider::from_state_dir(dir.path())
            .expect("ChainedVisualProvider::from_state_dir failed");
        assert!(
            provider.provider_names().contains(&"gemini-image"),
            "expected gemini-image in chain, got {:?}",
            provider.provider_names()
        );
        let base_hint = MediaFetchHint {
            generation_prompt: Some(
                "Photorealistic editorial wildlife 16:10 widescreen photograph of ONE whole cute orange tabby house cat sitting naturally on a sunlit wooden porch with warm natural lighting, centered in the frame with generous continuous background, no text or watermarks."
                    .into(),
            ),
            prefer_generated: true,
            ..Default::default()
        };
        let base_asset = provider
            .fetch_visual_planned("cat", None, &base_hint, &|| false)
            .await
            .expect("base cat generation failed");
        let (_, _, base_jpg, _, _) =
            crate::sounds_pipeline::validate_and_compact_visual(&base_asset.bytes)
                .expect("base cat visual validation failed");

        let remix_hint = MediaFetchHint {
            generation_prompt: Some(
                "Edit the provided cat photograph: put a colorful festive polka-dot birthday party hat on the cat's head. Keep the exact same orange tabby cat and porch clearly recognizable, centered in a single unbroken full-bleed widescreen 16:10 frame with warm natural lighting, family-friendly tone, and no text or watermarks."
                    .into(),
            ),
            prefer_generated: true,
            reference_image_bytes: Some(base_jpg.clone()),
            ..Default::default()
        };
        let remix_asset = provider
            .fetch_visual_planned(
                "cat",
                Some("put a colorful birthday party hat on the cat"),
                &remix_hint,
                &|| false,
            )
            .await
            .expect("live Gemini image remix failed");
        let (w, h, remix_jpg, _, _) =
            crate::sounds_pipeline::validate_and_compact_visual(&remix_asset.bytes)
                .expect("remix visual validation failed");
        assert!(w >= 640 && h >= 400, "unexpected remix dims {w}x{h}");
        assert_ne!(
            base_jpg, remix_jpg,
            "remixed image bytes must differ from reference image"
        );

        if let Ok(out_dir) = std::env::var("QUACK_EVAL_OUT_DIR") {
            let out_path = Path::new(&out_dir);
            let _ = std::fs::create_dir_all(out_path);
            std::fs::write(out_path.join("phase4-remix-before.jpg"), &base_jpg).unwrap();
            std::fs::write(out_path.join("phase4-remix-after.jpg"), &remix_jpg).unwrap();
        }
        eprintln!(
            "LIVE_PHASE4_REMIX_OK provenance={} dims={}x{} base_bytes={} remix_bytes={}",
            remix_asset.provenance,
            w,
            h,
            base_jpg.len(),
            remix_jpg.len()
        );
    }

    #[test]
    fn audio_query_normalization_broadens_portuguese_water_dog_neigh_and_engine() {
        let pwd = build_audio_search_queries("Portuguese Water Dog", None, None);
        assert_eq!(pwd[0], "Portuguese Water Dog");
        assert!(
            pwd.iter().any(|q| q == "dog bark"),
            "Portuguese Water Dog must fall back to 'dog bark': {pwd:?}"
        );
        assert!(
            pwd.iter().any(|q| q == "dog"),
            "Portuguese Water Dog must fall back to 'dog': {pwd:?}"
        );

        let neigh = build_audio_search_queries("neigh", None, None);
        assert_eq!(neigh[0], "neigh");
        assert!(
            neigh.iter().any(|q| q == "horse neigh"),
            "neigh must expand to 'horse neigh': {neigh:?}"
        );
        assert!(
            neigh.iter().any(|q| q == "horse"),
            "neigh must fall back to 'horse': {neigh:?}"
        );

        let engine = build_audio_search_queries("engine", None, None);
        assert_eq!(engine[0], "engine");
        assert!(
            engine.iter().any(|q| q == "car engine"),
            "engine must expand to 'car engine': {engine:?}"
        );
        assert!(
            engine.iter().any(|q| q == "motor"),
            "engine must fall back to 'motor': {engine:?}"
        );

        // Openverse/Wikimedia candidate matching accepts fallback recordings and ranks OGG/WAV before MP3/FLAC.
        let dog_openverse = json!({
            "results": [
                { "title": "Dog barking outdoors", "duration": 2400, "url": "https://example.org/dog_bark.mp3" },
                { "title": "Excited dog bark field recording", "duration": 2200, "url": "https://example.org/dog_bark.ogg" }
            ]
        });
        let dog_urls = pick_openverse_audio_urls(&dog_openverse, "dog bark", 5, &|| false).unwrap();
        assert_eq!(
            dog_urls,
            vec![
                "https://example.org/dog_bark.ogg".to_string(),
                "https://example.org/dog_bark.mp3".to_string()
            ]
        );

        let horse_wiki = json!({
            "query": {
                "pages": {
                    "1": {
                        "title": "File:Horse_neigh_whinny.flac",
                        "imageinfo": [{ "mime": "audio/flac", "size": 120000, "url": "https://upload.wikimedia.org/horse.flac" }]
                    },
                    "2": {
                        "title": "File:Horse_neigh.ogg",
                        "imageinfo": [{ "mime": "audio/ogg", "size": 90000, "url": "https://upload.wikimedia.org/horse.ogg" }]
                    }
                }
            }
        });
        let horse_urls = pick_wikimedia_audio_urls(&horse_wiki, 6 * 1024 * 1024, "horse neigh", 5, &|| false).unwrap();
        assert_eq!(
            horse_urls,
            vec![
                "https://upload.wikimedia.org/horse.ogg".to_string(),
                "https://upload.wikimedia.org/horse.flac".to_string()
            ]
        );

        let engine_openverse = json!({
            "results": [
                { "title": "Car engine revving closeup", "duration": 3500, "url": "https://example.org/engine.wav" }
            ]
        });
        assert_eq!(
            pick_openverse_audio_url(&engine_openverse, "car engine").as_deref(),
            Some("https://example.org/engine.wav")
        );
    }

    #[test]
    fn audio_container_detection_and_8bit_wav_decode_work() {
        assert_eq!(detect_audio_container(b"OggS\x00\x02"), Some(AudioContainerKind::Ogg));
        assert_eq!(detect_audio_container(b"fLaC\x00\x00"), Some(AudioContainerKind::Flac));
        assert_eq!(detect_audio_container(b"ID3\x03\x00\x00"), Some(AudioContainerKind::Mp3));
        assert_eq!(detect_audio_container(&[0xFF, 0xFB, 0x90, 0x00]), Some(AudioContainerKind::Mp3));
        assert_eq!(detect_audio_container(b"NOTAUDIO"), None);

        // Build a minimal 8-bit unsigned mono PCM WAV (1.2 s at 16 kHz) and verify mastering succeeds.
        let sr = 16_000u32;
        let n = 19_200usize;
        let mut data = Vec::with_capacity(n);
        for i in 0..n {
            let s = (2.0 * std::f32::consts::PI * 330.0 * i as f32 / sr as f32).sin();
            data.push(((s * 90.0) + 128.0).round().clamp(0.0, 255.0) as u8);
        }
        let mut wav = Vec::with_capacity(44 + n);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + n) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&sr.to_le_bytes()); // byte rate
        wav.extend_from_slice(&1u16.to_le_bytes()); // block align
        wav.extend_from_slice(&8u16.to_le_bytes()); // 8-bit unsigned
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(n as u32).to_le_bytes());
        wav.extend_from_slice(&data);

        assert_eq!(detect_audio_container(&wav), Some(AudioContainerKind::Wav));
        let mastered = normalize_audio_to_nest_pcm16_wav(wav, Some(1.5)).unwrap();
        let info = crate::sounds_pipeline::validate_wav_bytes(&mastered).unwrap();
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.channels, 1);
    }

    #[tokio::test]
    async fn audio_chain_readiness_diagnostics_flags_gemini_only_kitchen_units() {
        let free_only = ChainedAudioProvider::from_resolved_keys(None, None, None).unwrap();
        let readiness = free_only.readiness();
        assert!(!readiness.has_generative_sfx);
        assert!(!readiness.has_freesound);
        assert_eq!(
            readiness.missing_recommended_keys,
            vec!["FREESOUND_API_KEY", "ELEVENLABS_API_KEY", "FAL_KEY"]
        );
        let summary = readiness.summary();
        assert!(summary.contains("openverse-audio"));
        assert!(summary.contains("wikimedia-audio"));
        assert!(summary.contains("FREESOUND_API_KEY"));
        assert!(summary.contains("ELEVENLABS_API_KEY"));
        assert!(summary.contains("FAL_KEY"));
        assert_eq!(free_only.readiness_diagnostics().as_deref(), Some(summary.as_str()));

        let with_fal = ChainedAudioProvider::from_resolved_keys(
            None,
            None,
            Some("test-fal-key".into()),
        )
        .unwrap();
        assert!(with_fal.readiness().has_generative_sfx);
        assert!(!with_fal.readiness().summary().contains("free Openverse/Wikimedia search only"));
    }
}
