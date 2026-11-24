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

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use crate::sounds_pipeline::{AudioAsset, AudioProvider, VisualAsset, VisualProvider};
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_CLOUD_MEDIA_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_VISUAL_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
pub const MAX_AUDIO_BODY_BYTES: usize = 6 * 1024 * 1024; // 6 MiB

/// Visual backend configuration for `HttpVisualProvider`.
#[derive(Clone)]
pub enum VisualBackend {
    /// GET `{endpoint}?subject=...&qualifier=...` returning raw image bytes or JSON `{url|b64_json}`.
    DirectUrl {
        endpoint: String,
        api_key: Option<String>,
        generated: bool,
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
        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(timeout.unwrap_or(DEFAULT_CLOUD_MEDIA_TIMEOUT))
            .build()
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
    /// POST ElevenLabs Sound Effects `/v1/sound-generation` with `xi-api-key`.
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
        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(timeout.unwrap_or(DEFAULT_CLOUD_MEDIA_TIMEOUT))
            .build()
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
            AudioBackend::ElevenLabsSfx {
                endpoint,
                api_key,
                duration_seconds,
            } => {
                let payload = json!({
                    "text": prompt,
                    "duration_seconds": duration_seconds.clamp(0.5, 10.0)
                });
                let resp = self
                    .client
                    .post(endpoint)
                    .header("xi-api-key", api_key)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("ElevenLabs SFX HTTP error: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("ElevenLabs SFX HTTP status {}", resp.status()));
                }
                let bytes =
                    read_bounded_body(resp, self.max_bytes, self.cancel_flag.as_deref()).await?;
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
            "Full-bleed widescreen 16:10 photographic scene of a {subject} {q}, clear centered subject, natural lighting, no text or watermarks"
        ),
        None => format!(
            "Full-bleed widescreen 16:10 photographic scene of a {subject}, clear centered subject, natural lighting, no text or watermarks"
        ),
    }
}

fn build_audio_prompt(subject: &str, qualifier: Option<&str>) -> String {
    match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => format!("Clear realistic sound effect of a {subject} {q}, no speech or music"),
        None => format!("Clear realistic sound effect of a {subject}, no speech or music"),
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
        let resp = client
            .get(url)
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
        let resp = client
            .get(url)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
