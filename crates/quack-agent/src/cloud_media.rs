// SPDX-License-Identifier: GPL-3.0-or-later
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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use crate::decisions::{DecisionChoice, DecisionRequest, DecisionSelector};
use crate::sounds_pipeline::{
    AudioAsset, AudioProvider, VisualAsset, VisualProvider, encode_pcm16_wav, validate_audio_bytes,
    validate_visual_bytes,
};
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_CLOUD_MEDIA_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_VISUAL_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
pub const MAX_AUDIO_BODY_BYTES: usize = 6 * 1024 * 1024; // 6 MiB
pub const DEFAULT_WIKIMEDIA_API_ENDPOINT: &str = "https://commons.wikimedia.org/w/api.php";
pub const DEFAULT_INATURALIST_TAXA_ENDPOINT: &str = "https://api.inaturalist.org/v1/taxa";
pub const DEFAULT_FREESOUND_SEARCH_ENDPOINT: &str = "https://freesound.org/apiv2/search/text/";
pub const DEFAULT_ELEVENLABS_SFX_ENDPOINT: &str = "https://api.elevenlabs.io/v1/sound-generation";
pub const DEFAULT_GEMINI_IMAGEN_MODEL: &str = "imagen-3.0-generate-002";
const QUACK_MEDIA_USER_AGENT: &str = "ProjectQuack/1.0 (https://github.com/quack-ops/quack)";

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

fn ipv6_to_ipv4_mapped(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    match v6.segments() {
        [0, 0, 0, 0, 0, 0xffff, hi, lo] => {
            let [a, b] = hi.to_be_bytes();
            let [c, d] = lo.to_be_bytes();
            Some(std::net::Ipv4Addr::new(a, b, c, d))
        }
        _ => None,
    }
}

fn parse_url_host_ip(host: &str) -> Option<std::net::IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<std::net::IpAddr>().ok()
}

fn is_forbidden_cloud_ip(ip: std::net::IpAddr, allow_local_http: bool) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xc0) == 64;
            v4.is_unspecified()
                || oct[0] == 0
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_private()
                || is_cgnat
                || (!allow_local_http && v4.is_loopback())
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = ipv6_to_ipv4_mapped(v6) {
                return is_forbidden_cloud_ip(std::net::IpAddr::V4(v4), allow_local_http);
            }
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            v6.is_unspecified()
                || is_link_local
                || is_ula
                || v6.is_multicast()
                || (!allow_local_http && v6.is_loopback())
        }
    }
}

fn validate_cloud_url(url: &reqwest::Url, allow_local_http: bool) -> Result<(), String> {
    let scheme_ok = if allow_local_http {
        matches!(url.scheme(), "http" | "https")
    } else {
        url.scheme() == "https"
    };
    if !scheme_ok {
        return Err(format!("disallowed cloud download URL scheme '{}'", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("cloud download URL must not embed credentials".into());
    }
    let Some(host) = url.host_str() else {
        return Err("cloud download URL missing host".into());
    };
    if let Some(ip) = parse_url_host_ip(host) {
        if is_forbidden_cloud_ip(ip, allow_local_http) {
            return Err("cloud download URL points to a forbidden IP address".into());
        }
        return Ok(());
    }
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return Err("cloud download URL has an empty host".into());
    }
    if !allow_local_http
        && (lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal"))
    {
        return Err("cloud download URL points to a local/internal host".into());
    }
    Ok(())
}

/// Validate a JSON-extracted cloud media download URL against SSRF targets.
pub fn validate_cloud_download_url(raw: &str, allow_local_http: bool) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| format!("invalid cloud download URL: {e}"))?;
    validate_cloud_url(&url, allow_local_http)?;
    Ok(url)
}

/// Bounded cloud HTTP visual provider (15 s timeout, 10 MiB body cap, cancellation check).
#[derive(Debug)]
pub struct HttpVisualProvider {
    backend: VisualBackend,
    client: reqwest::Client,
    max_bytes: usize,
    cancel_flag: Option<Arc<AtomicBool>>,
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
        })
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

    pub fn gemini_imagen(api_key: impl Into<String>, model: Option<&str>) -> Result<Self, String> {
        let m = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_IMAGEN_MODEL)
            .to_string();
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

#[async_trait]
impl VisualProvider for HttpVisualProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        self.check_cancelled()?;
        let prompt = build_visual_prompt(subject, qualifier);

        match &self.backend {
            VisualBackend::DirectUrl {
                endpoint,
                api_key,
                generated,
            } => {
                let mut req = self.client.get(endpoint).query(&[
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
                        provenance: format!("http-direct:{endpoint}"),
                    });
                }

                Ok(VisualAsset {
                    extension: detect_image_extension(&body).to_string(),
                    bytes: body,
                    generated: *generated,
                    provenance: format!("http-direct:{endpoint}"),
                })
            }
            VisualBackend::WikimediaSearch { endpoint } => {
                let query = match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                    Some(q) => format!("{subject} {q} filetype:bitmap"),
                    None => format!("{subject} filetype:bitmap"),
                };
                let resp = self
                    .client
                    .get(endpoint)
                    .query(&[
                        ("action", "query"),
                        ("generator", "search"),
                        ("gsrnamespace", "6"),
                        ("gsrsearch", query.as_str()),
                        ("gsrlimit", "8"),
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
                let url = pick_wikimedia_landscape_image_url(&v)
                    .ok_or_else(|| format!("Wikimedia Commons found no >=1280x800 landscape photo for '{subject}'"))?;
                let img_resp = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("Wikimedia image download error: {e}"))?;
                if !img_resp.status().is_success() {
                    return Err(format!("Wikimedia image download HTTP {}", img_resp.status()));
                }
                let bytes =
                    read_bounded_body(img_resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                Ok(VisualAsset {
                    extension: detect_image_extension(&bytes).to_string(),
                    bytes,
                    generated: false,
                    provenance: format!("wikimedia-commons:{url}"),
                })
            }
            VisualBackend::INaturalistSearch { endpoint } => {
                if qualifier.map(str::trim).is_some_and(|q| !q.is_empty()) {
                    return Err("iNaturalist lookup skipped for qualified scene".into());
                }
                let resp = self
                    .client
                    .get(endpoint)
                    .query(&[("q", subject), ("per_page", "5"), ("is_active", "true")])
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
                let url = pick_inaturalist_photo_url(&v)
                    .ok_or_else(|| format!("iNaturalist found no photo for '{subject}'"))?;
                let img_resp = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("iNaturalist image download error: {e}"))?;
                if !img_resp.status().is_success() {
                    return Err(format!("iNaturalist image download HTTP {}", img_resp.status()));
                }
                let bytes =
                    read_bounded_body(img_resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                Ok(VisualAsset {
                    extension: detect_image_extension(&bytes).to_string(),
                    bytes,
                    generated: false,
                    provenance: format!("inaturalist:{url}"),
                })
            }
            VisualBackend::GeminiImagen {
                endpoint,
                api_key,
                model,
            } => {
                let payload = json!({
                    "instances": [{ "prompt": prompt }],
                    "parameters": {
                        "sampleCount": 1,
                        "aspectRatio": "16:10"
                    }
                });
                let resp = self
                    .client
                    .post(endpoint)
                    .header("x-goog-api-key", api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("Gemini Imagen HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Gemini Imagen HTTP status {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("Gemini Imagen JSON decode: {e}"))?;
                let b64 = v
                    .pointer("/predictions/0/bytesBase64Encoded")
                    .or_else(|| v.pointer("/generatedImages/0/image/imageBytes"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Gemini Imagen response missing image base64".to_string())?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| format!("Gemini Imagen base64 decode: {e}"))?;
                if bytes.len() > self.max_bytes {
                    return Err(format!(
                        "Gemini Imagen decoded image exceeds {} bytes cap",
                        self.max_bytes
                    ));
                }
                Ok(VisualAsset {
                    extension: detect_image_extension(&bytes).to_string(),
                    bytes,
                    generated: true,
                    provenance: format!("gemini-imagen:{model}"),
                })
            }
            VisualBackend::OpenAiImages {
                endpoint,
                api_key,
                model,
            } => {
                let payload = json!({
                    "model": model,
                    "prompt": prompt,
                    "size": "1536x1024",
                    "response_format": "b64_json"
                });
                let resp = self
                    .client
                    .post(endpoint)
                    .bearer_auth(api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("OpenAI Images HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("OpenAI Images HTTP status {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("OpenAI Images JSON decode: {e}"))?;
                let bytes = extract_image_bytes_from_json(
                    &self.client,
                    &v,
                    self.max_bytes,
                    self.cancel_flag.as_deref(),
                )
                .await?;
                Ok(VisualAsset {
                    extension: detect_image_extension(&bytes).to_string(),
                    bytes,
                    generated: true,
                    provenance: format!("openai-images:{model}"),
                })
            }
        }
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

#[async_trait]
impl AudioProvider for HttpAudioProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        self.check_cancelled()?;
        let prompt = build_audio_prompt(subject, qualifier);

        match &self.backend {
            AudioBackend::DirectUrl {
                endpoint,
                api_key,
                generated,
            } => {
                let mut req = self.client.get(endpoint).query(&[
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
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;

                if content_type.contains("application/json") {
                    let v: Value = serde_json::from_slice(&body)
                        .map_err(|e| format!("audio JSON decode: {e}"))?;
                    let bytes = extract_audio_bytes_from_json(
                        &self.client,
                        &v,
                        self.max_bytes,
                        self.cancel_flag.as_deref(),
                    )
                    .await?;
                    return Ok(AudioAsset {
                        bytes,
                        generated: *generated,
                        provenance: format!("http-direct:{endpoint}"),
                    });
                }

                Ok(AudioAsset {
                    bytes: body,
                    generated: *generated,
                    provenance: format!("http-direct:{endpoint}"),
                })
            }
            AudioBackend::FreesoundSearch { endpoint, api_key } => {
                let query = match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                    Some(q) => format!("{subject} {q}"),
                    None => subject.to_string(),
                };
                let resp = self
                    .client
                    .get(endpoint)
                    .header(reqwest::header::AUTHORIZATION, format!("Token {api_key}"))
                    .query(&[
                        ("query", query.as_str()),
                        ("fields", "id,name,duration,previews"),
                        ("filter", "duration:[0.4 TO 8.0]"),
                        ("page_size", "5"),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("Freesound HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Freesound HTTP status {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, 1024 * 1024, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("Freesound JSON decode: {e}"))?;
                let preview_url = pick_freesound_ogg_url(&v)
                    .ok_or_else(|| format!("Freesound found no Ogg preview for '{subject}'"))?;
                let audio_resp = self
                    .client
                    .get(&preview_url)
                    .send()
                    .await
                    .map_err(|e| format!("Freesound preview download error: {e}"))?;
                if !audio_resp.status().is_success() {
                    return Err(format!("Freesound preview HTTP {}", audio_resp.status()));
                }
                let bytes =
                    read_bounded_body(audio_resp, self.max_bytes, self.cancel_flag.as_deref())
                        .await?;
                Ok(AudioAsset {
                    bytes,
                    generated: false,
                    provenance: format!("freesound:{preview_url}"),
                })
            }
            AudioBackend::WikimediaAudioSearch { endpoint } => {
                let query = match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                    Some(q) => format!("{subject} {q} filetype:audio"),
                    None => format!("{subject} sound OR call filetype:audio"),
                };
                let resp = self
                    .client
                    .get(endpoint)
                    .query(&[
                        ("action", "query"),
                        ("generator", "search"),
                        ("gsrnamespace", "6"),
                        ("gsrsearch", query.as_str()),
                        ("gsrlimit", "8"),
                        ("prop", "imageinfo"),
                        ("iiprop", "url|mime|size"),
                        ("format", "json"),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("Wikimedia audio search HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Wikimedia audio search HTTP {}", resp.status()));
                }
                let body =
                    read_bounded_body(resp, 1024 * 1024, self.cancel_flag.as_deref()).await?;
                let v: Value = serde_json::from_slice(&body)
                    .map_err(|e| format!("Wikimedia audio JSON decode: {e}"))?;
                let url = pick_wikimedia_audio_url(&v, self.max_bytes as u64)
                    .ok_or_else(|| format!("Wikimedia Commons found no Ogg/WAV audio for '{subject}'"))?;
                let audio_resp = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("Wikimedia audio download error: {e}"))?;
                if !audio_resp.status().is_success() {
                    return Err(format!("Wikimedia audio download HTTP {}", audio_resp.status()));
                }
                let bytes =
                    read_bounded_body(audio_resp, self.max_bytes, self.cancel_flag.as_deref())
                        .await?;
                Ok(AudioAsset {
                    bytes,
                    generated: false,
                    provenance: format!("wikimedia-commons-audio:{url}"),
                })
            }
            AudioBackend::ElevenLabsSfx {
                endpoint,
                api_key,
                duration_seconds,
            } => {
                let payload = json!({
                    "text": prompt,
                    "duration_seconds": duration_seconds.clamp(0.5, 10.0)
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
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                let bytes = wrap_pcm16_as_wav_if_needed(raw, sample_rate)?;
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
                let payload = json!({
                    "prompt": prompt,
                    "duration": duration_seconds.clamp(0.5, 10.0)
                });
                let resp = self
                    .client
                    .post(endpoint)
                    .header(reqwest::header::AUTHORIZATION, format!("Key {api_key}"))
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("fal.ai SFX HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("fal.ai SFX HTTP status {}", resp.status()));
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body =
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
                let bytes = if content_type.contains("application/json") {
                    let v: Value = serde_json::from_slice(&body)
                        .map_err(|e| format!("fal.ai SFX JSON decode: {e}"))?;
                    extract_audio_bytes_from_json(
                        &self.client,
                        &v,
                        self.max_bytes,
                        self.cancel_flag.as_deref(),
                    )
                    .await?
                } else {
                    body
                };
                Ok(AudioAsset {
                    bytes,
                    generated: true,
                    provenance: "fal-ai-sfx".to_string(),
                })
            }
        }
    }
}

fn build_visual_prompt(subject: &str, qualifier: Option<&str>) -> String {
    match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => format!(
            "Full-bleed widescreen 16:10 photographic scene of a {subject} {q}, clear centered subject, natural lighting, family-friendly and safe for all ages, no nudity, violence, gore, text, or watermarks"
        ),
        None => format!(
            "Full-bleed widescreen 16:10 photographic scene of a {subject}, clear centered subject, natural lighting, family-friendly and safe for all ages, no nudity, violence, gore, text, or watermarks"
        ),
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

async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!(
            "HTTP response Content-Length {len} exceeds cap {max_bytes} bytes"
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("HTTP body chunk error: {e}"))?
    {
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("cancelled".into());
        }
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "HTTP response body exceeds cap {max_bytes} bytes"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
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
    cancel_flag: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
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
        return read_bounded_body(resp, max_bytes, cancel_flag).await;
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

fn pick_wikimedia_landscape_image_url(v: &Value) -> Option<String> {
    let pages = v.pointer("/query/pages")?.as_object()?;
    for page in pages.values() {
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
        if w < 1280 || h < 800 {
            continue;
        }
        let ratio = w as f64 / h as f64;
        if !(1.45..=1.85).contains(&ratio) {
            continue;
        }
        if let Some(url) = info.get("url").and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            return Some(url.to_string());
        }
    }
    None
}

fn pick_inaturalist_photo_url(v: &Value) -> Option<String> {
    let results = v.get("results")?.as_array()?;
    for item in results {
        let Some(photo) = item.get("default_photo") else {
            continue;
        };
        if let Some(orig) = photo.get("original_url").and_then(Value::as_str)
            && !orig.trim().is_empty()
        {
            return Some(orig.to_string());
        }
        if let Some(med) = photo.get("medium_url").and_then(Value::as_str)
            && !med.trim().is_empty()
        {
            return Some(med.replace("/medium.", "/original."));
        }
    }
    None
}

fn pick_freesound_ogg_url(v: &Value) -> Option<String> {
    let results = v.get("results")?.as_array()?;
    for item in results {
        let Some(previews) = item.get("previews") else {
            continue;
        };
        if let Some(url) = previews
            .get("preview-hq-ogg")
            .or_else(|| previews.get("preview-lq-ogg"))
            .and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            return Some(url.to_string());
        }
    }
    None
}

fn pick_wikimedia_audio_url(v: &Value, max_bytes: u64) -> Option<String> {
    let pages = v.pointer("/query/pages")?.as_object()?;
    for page in pages.values() {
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
        let ok_mime = mime.contains("ogg") || mime.contains("wav");
        let size = info.get("size").and_then(Value::as_u64).unwrap_or(0);
        if !ok_mime || size > max_bytes {
            continue;
        }
        if let Some(url) = info.get("url").and_then(Value::as_str)
            && !url.trim().is_empty()
        {
            return Some(url.to_string());
        }
    }
    None
}

/// Ordered fallback chain of real `VisualProvider`s (e.g. Wikimedia Commons / iNaturalist
/// real photo lookup -> Gemini Imagen fallback). Never silently emits a black JPEG fixture.
pub struct ChainedVisualProvider {
    providers: Vec<(String, Arc<dyn VisualProvider>)>,
    decisions: Option<Arc<DecisionSelector>>,
}

impl ChainedVisualProvider {
    pub fn new(providers: Vec<(String, Arc<dyn VisualProvider>)>) -> Self {
        Self { providers, decisions: None }
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    /// Build the default production visual chain from environment credentials:
    /// 1. Wikimedia Commons real landscape photo search
    /// 2. iNaturalist wildlife/nature photo lookup
    /// 3. Gemini Imagen fallback (when `GEMINI_API_KEY` or `QUACK_IMAGEN_API_KEY` is set)
    /// 4. OpenAI Images fallback (when `OPENAI_API_KEY` is set)
    /// 5. Optional direct endpoint (`QUACK_VISUAL_ENDPOINT`)
    pub fn from_env() -> Result<Self, String> {
        let mut chain: Vec<(String, Arc<dyn VisualProvider>)> = Vec::new();
        chain.push((
            "wikimedia".to_string(),
            Arc::new(HttpVisualProvider::wikimedia_default()?),
        ));
        chain.push((
            "inaturalist".to_string(),
            Arc::new(HttpVisualProvider::inaturalist_default()?),
        ));
        if let Some(key) = env_non_empty("QUACK_IMAGEN_API_KEY").or_else(|| env_non_empty("GEMINI_API_KEY")) {
            let model = env_non_empty("QUACK_IMAGEN_MODEL");
            chain.push((
                "gemini-imagen".to_string(),
                Arc::new(HttpVisualProvider::gemini_imagen(key, model.as_deref())?),
            ));
        }
        if let Some(key) = env_non_empty("OPENAI_API_KEY") {
            let model = env_non_empty("QUACK_OPENAI_IMAGE_MODEL")
                .unwrap_or_else(|| "gpt-image-1".to_string());
            chain.push((
                "openai-images".to_string(),
                Arc::new(HttpVisualProvider::new(
                    VisualBackend::OpenAiImages {
                        endpoint: "https://api.openai.com/v1/images/generations".to_string(),
                        api_key: key,
                        model,
                    },
                    None,
                    None,
                    None,
                )?),
            ));
        }
        if let Some(url) = env_non_empty("QUACK_VISUAL_ENDPOINT") {
            chain.push((
                "direct-url".to_string(),
                Arc::new(HttpVisualProvider::direct_url(url)?),
            ));
        }
        Ok(Self::new(chain))
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.iter().map(|(n, _)| n.as_str()).collect()
    }
}

#[async_trait]
impl VisualProvider for ChainedVisualProvider {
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
        let mut errors = Vec::new();
        let mut order: Vec<_> = (0..self.providers.len()).collect();
        for attempt in 0..order.len() {
            if cancelled() {
                return Err("cancelled".into());
            }
            let (name, provider) = &self.providers[order[attempt]];
            let failure = match provider.fetch_visual_for_job(subject, qualifier, cancelled).await {
                Ok(asset) => match validate_visual_bytes(&asset.bytes) {
                    Ok(_) => return Ok(asset),
                    Err(err) => {
                        tracing::debug!(provider = %name, subject, error = %err, "visual provider asset failed validation; trying next");
                        errors.push(format!("{name}: {err}"));
                        "invalid_asset"
                    }
                },
                Err(err) if err == "cancelled" => return Err(err),
                Err(err) => {
                    tracing::debug!(provider = %name, subject, error = %err, "visual provider failed; trying next");
                    errors.push(format!("{name}: {err}"));
                    "fetch_failed"
                }
            };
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
        Err(format!(
            "all visual providers failed for '{subject}': {}",
            errors.join("; ")
        ))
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

    /// Build the default production audio chain from environment credentials:
    /// 1. Freesound.org API v2 real recordings (when `FREESOUND_API_KEY` is set)
    /// 2. Wikimedia Commons real Ogg/WAV field recordings
    /// 3. ElevenLabs SFX PCM16-wrapped-in-WAV fallback (when `ELEVENLABS_API_KEY` is set)
    /// 4. fal.ai SFX fallback (when `FAL_KEY` is set)
    /// 5. Optional direct endpoint (`QUACK_AUDIO_ENDPOINT`)
    pub fn from_env() -> Result<Self, String> {
        let mut chain: Vec<(String, Arc<dyn AudioProvider>)> = Vec::new();
        if let Some(key) = env_non_empty("FREESOUND_API_KEY") {
            chain.push((
                "freesound".to_string(),
                Arc::new(HttpAudioProvider::freesound(key)?),
            ));
        }
        chain.push((
            "wikimedia-audio".to_string(),
            Arc::new(HttpAudioProvider::wikimedia_audio_default()?),
        ));
        if let Some(key) = env_non_empty("ELEVENLABS_API_KEY") {
            chain.push((
                "elevenlabs-sfx".to_string(),
                Arc::new(HttpAudioProvider::elevenlabs_sfx(key, 3.0)?),
            ));
        }
        if let Some(key) = env_non_empty("FAL_KEY") {
            let endpoint = env_non_empty("QUACK_FAL_SFX_ENDPOINT")
                .unwrap_or_else(|| "https://fal.run/fal-ai/stable-audio".to_string());
            chain.push((
                "fal-ai-sfx".to_string(),
                Arc::new(HttpAudioProvider::new(
                    AudioBackend::FalAiSfx {
                        endpoint,
                        api_key: key,
                        duration_seconds: 3.0,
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
        Ok(Self::new(chain))
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.iter().map(|(n, _)| n.as_str()).collect()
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
        let mut errors = Vec::new();
        let mut order: Vec<_> = (0..self.providers.len()).collect();
        for attempt in 0..order.len() {
            if cancelled() {
                return Err("cancelled".into());
            }
            let (name, provider) = &self.providers[order[attempt]];
            let failure = match provider.fetch_audio_for_job(subject, qualifier, cancelled).await {
                Ok(asset) => match validate_audio_bytes(&asset.bytes) {
                    Ok(_) => return Ok(asset),
                    Err(err) => {
                        tracing::debug!(provider = %name, subject, error = %err, "audio provider asset failed validation; trying next");
                        errors.push(format!("{name}: {err}"));
                        "invalid_asset"
                    }
                },
                Err(err) if err == "cancelled" => return Err(err),
                Err(err) => {
                    tracing::debug!(provider = %name, subject, error = %err, "audio provider failed; trying next");
                    errors.push(format!("{name}: {err}"));
                    "fetch_failed"
                }
            };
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
        Err(format!(
            "all audio providers failed for '{subject}': {}",
            errors.join("; ")
        ))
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
                "gemini-imagen" | "openai-images" => "Generate a new image from the subject and scene.",
                "freesound" | "wikimedia-audio" => "Search a library of existing sound recordings.",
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
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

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
}
