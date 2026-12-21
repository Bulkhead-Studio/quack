// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Provider selection, provenance and HTTP classification for image requests.
//! Only a trusted transport status and provider-specific machine code can pause a service.
//! Neither a prompt echoed in an error nor free-form provider text reaches Jobs.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageProviderChoice {
    #[default]
    Auto,
    Gemini,
    OpenAi,
    Xai,
}

impl ImageProviderChoice {
    pub(super) fn allows(self, service: &str) -> bool {
        match self {
            Self::Auto => service != "xai-images",
            Self::Gemini => service == "gemini",
            Self::OpenAi => service == "openai-images",
            Self::Xai => service == "xai-images",
        }
    }
}

pub(super) fn generator_service(name: &str) -> Option<&'static str> {
    if name == "gemini-image-fallback" {
        return Some(crate::policy::GeneratedVisualSource::Gemini.service_id());
    }
    crate::policy::GeneratedVisualSource::from_provenance_tag(name).map(|s| s.service_id())
}

pub(crate) fn generated_service(asset: &VisualAsset) -> Option<&'static str> {
    let (name, model) = asset.provenance.split_once(':')?;
    let source = crate::policy::GeneratedVisualSource::from_provenance_tag(name)?;
    if !asset.generated || validate_model_segment(model).ok()? != model {
        return None;
    }
    Some(source.service_id())
}

/// A full endpoint override may name the primary model. Always route each fallback and
/// the structured-output reviewer to its own model on the same validated endpoint.
pub(super) fn gemini_visual_endpoint(base: Option<&str>, model: &str) -> Result<String, String> {
    let model = validate_model_segment(model)?;
    let mut url = validate_direct_endpoint_url(
        base.unwrap_or("https://generativelanguage.googleapis.com/v1beta"),
    )?;
    let path = url.path().trim_end_matches('/');
    let prefix = if path.ends_with(":generateContent") {
        path.rsplit_once("/models/")
            .filter(|(_, tail)| !tail.contains('/'))
            .map(|(prefix, _)| prefix)
            .ok_or("invalid Gemini visual endpoint")?
    } else {
        path.strip_suffix("/models").unwrap_or(path)
    };
    let path = format!("{prefix}/models/{model}:generateContent");
    url.set_path(&path);
    Ok(url.to_string())
}

#[derive(Clone, Copy)]
pub(super) enum VisualApi {
    Gemini,
    OpenAi,
}

pub(super) struct VisualHttpFailure {
    pub reason: SoundCreateFailure,
    pub retry: bool,
    pub omit_image_size: bool,
}

pub(super) fn transport_failure(error: &reqwest::Error) -> SoundCreateFailure {
    if error.is_timeout() {
        SoundCreateFailure::TimedOut
    } else {
        SoundCreateFailure::NetworkError
    }
}

pub(super) async fn visual_http_failure(
    mut resp: reqwest::Response,
    api: VisualApi,
) -> VisualHttpFailure {
    use SoundCreateFailure::*;
    let status = resp.status().as_u16();
    // Do not consume a 402 response body. Its contents can never override the status.
    if status == 402 {
        return VisualHttpFailure {
            reason: VisualCreditsDepleted,
            retry: false,
            omit_image_size: false,
        };
    }
    let wait = resp.headers().get(reqwest::header::RETRY_AFTER).is_some();
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        let Ok(Some(chunk)) = resp.chunk().await else {
            break;
        };
        body.extend_from_slice(&chunk[..chunk.len().min(MAX_ERROR_BODY_BYTES - body.len())]);
    }
    let parsed = serde_json::from_slice::<Value>(&body).ok();
    let field = |path: &str| parsed.as_ref()?.pointer(path)?.as_str();
    let code = field("/error/code")
        .or_else(|| field("/error/type"))
        .unwrap_or_default();
    let reason = match (api, status, code) {
        (VisualApi::OpenAi, 429, "credit_balance_exhausted") => VisualCreditsDepleted,
        (VisualApi::OpenAi, 400 | 429, "billing_hard_limit_reached")
        | (
            VisualApi::OpenAi,
            429,
            "insufficient_quota"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded"
            | "organization_usage_limit_exceeded",
        )
        | (VisualApi::Gemini, 429, "quota_exceeded") => VisualQuotaExceeded,
        (VisualApi::OpenAi, 400 | 403, "content_policy_violation" | "moderation_blocked")
        | (VisualApi::Gemini, 400 | 403, "safety" | "image_safety" | "content_blocked") => {
            PolicyBlocked
        }
        (_, 400 | 401 | 403 | 404 | 422, _) => VisualUnconfigured,
        (_, 429, _) => RateLimited,
        (_, 408 | 504, _) => TimedOut,
        (_, 500 | 502 | 503, _) => VisualBusy,
        _ => VisualUnavailable,
    };
    let omit_image_size = matches!(api, VisualApi::Gemini)
        && status == 400
        && reason == VisualUnconfigured
        && field("/error/message").is_some_and(|s| {
            let msg = s.to_ascii_lowercase();
            msg.contains("unknown name \"imagesize\"")
                || msg.contains("imagesize is not supported")
                || msg.contains("image_size is not supported")
        });
    // Respect a server-directed wait by ending this bounded operation on that provider.
    VisualHttpFailure {
        reason,
        retry: !wait && reason.is_retryable(),
        omit_image_size: !wait && omit_image_size,
    }
}
