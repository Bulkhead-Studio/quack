// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Local estimated API usage ledger, per-model pricing table, and monthly credit budget.
//!
//! Google AI Studio / Gemini API keys (`AIza...`) do not expose a Google Billing REST endpoint
//! for remaining Cloud Prepay or Google Developer Program credits. Instead, Quack records real
//! per-turn token and image counts emitted by Gemini Live, grounded search, image generation,
//! visual critic, and System 2 providers into a durable, `0600`, zero-PII local ledger
//! (`api_usage.json`) and computes honest estimated spend against an optional monthly cap.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{Datelike, Duration, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Persisted local API usage ledger filename inside `<state_dir>` (`0600` permissions).
pub const API_USAGE_FILE: &str = "api_usage.json";

/// Default billing cycle reset day of month (`1..=28`).
pub const DEFAULT_BUDGET_RESET_DAY: u8 = 1;

/// Minimum non-zero monthly credit budget in USD (one cent) after rounding.
pub const MIN_MONTHLY_BUDGET_USD: f64 = 0.01;

/// Upper bound on user-configured monthly credit budget USD to guard against runaway inputs.
pub const MAX_MONTHLY_BUDGET_USD: f64 = 100_000.0;

/// Maximum daily buckets retained in `api_usage.json` (`all_time` retains cumulative history).
const MAX_RETAINED_DAYS: i64 = 90;

/// User-facing honesty note explaining that spend figures are local estimates.
pub const PRICING_ESTIMATE_NOTE: &str =
    "Local estimate from tokens, images and audio duration. Subscription turns add no metered spend. The credit cap applies to Gemini.";

/// High-level workload category for structured telemetry and pricing fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageModality {
    VoiceLive,
    GroundedSearch,
    ImageGen,
    Reasoning,
    VisualCritic,
    Decision,
}

impl UsageModality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VoiceLive => "voice_live",
            Self::GroundedSearch => "grounded_search",
            Self::ImageGen => "image_gen",
            Self::Reasoning => "reasoning",
            Self::VisualCritic => "visual_critic",
            Self::Decision => "decision",
        }
    }
}

/// Zero-PII per-turn / per-request token counts parsed from provider usage metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub audio_input_tokens: u64,
    #[serde(default)]
    pub audio_output_tokens: u64,
    #[serde(default)]
    pub text_input_tokens: u64,
    #[serde(default)]
    pub text_output_tokens: u64,
    #[serde(default)]
    pub image_output_tokens: u64,
}

impl TurnTokenUsage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_tokens == 0
            && self.audio_input_tokens == 0
            && self.audio_output_tokens == 0
            && self.text_input_tokens == 0
            && self.text_output_tokens == 0
            && self.image_output_tokens == 0
    }

    /// Accumulate another sub-turn or response usage payload into this turn.
    pub fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(other.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(other.audio_output_tokens);
        self.text_input_tokens = self
            .text_input_tokens
            .saturating_add(other.text_input_tokens);
        self.text_output_tokens = self
            .text_output_tokens
            .saturating_add(other.text_output_tokens);
        self.image_output_tokens = self
            .image_output_tokens
            .saturating_add(other.image_output_tokens);
    }

    /// Absorb a cumulative streaming `usageMetadata` update within the same model forward pass.
    ///
    /// Gemini Live can emit multiple `usageMetadata` frames while streaming a single generation
    /// whose counts are cumulative for that forward pass rather than per-chunk deltas. Using a
    /// component-wise max prevents multiplying prompt tokens or triangularly overcounting
    /// streaming output tokens while preserving modality breakdowns if a later frame omits them.
    pub fn absorb_cumulative(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.cached_tokens = self.cached_tokens.max(other.cached_tokens);
        self.audio_input_tokens = self.audio_input_tokens.max(other.audio_input_tokens);
        self.audio_output_tokens = self.audio_output_tokens.max(other.audio_output_tokens);
        self.text_input_tokens = self.text_input_tokens.max(other.text_input_tokens);
        self.text_output_tokens = self.text_output_tokens.max(other.text_output_tokens);
        self.image_output_tokens = self.image_output_tokens.max(other.image_output_tokens);
    }

    /// Parse Gemini REST (`generateContent`) or Gemini Live (`BidiGenerateContent`) `usageMetadata`.
    pub fn from_gemini_usage_metadata(meta: &Value) -> Option<Self> {
        let obj = meta.as_object()?;
        let prompt = read_u64_any(obj, &["promptTokenCount", "prompt_token_count"]);
        let tool_use_prompt =
            read_u64_any(obj, &["toolUsePromptTokenCount", "tool_use_prompt_token_count"]);
        let candidates = read_u64_any(
            obj,
            &[
                "candidatesTokenCount",
                "candidates_token_count",
                "responseTokenCount",
                "response_token_count",
            ],
        );
        let thoughts = read_u64_any(obj, &["thoughtsTokenCount", "thoughts_token_count"]);
        let mut cached = read_u64_any(
            obj,
            &["cachedContentTokenCount", "cached_content_token_count"],
        );
        if cached == 0 {
            for key in ["cacheTokensDetails", "cache_tokens_details"] {
                if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                    for entry in arr {
                        let count = entry
                            .get("tokenCount")
                            .or_else(|| entry.get("token_count"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        cached = cached.saturating_add(count);
                    }
                }
            }
        }

        let mut audio_in = 0u64;
        let mut text_in = 0u64;
        for key in ["promptTokensDetails", "prompt_tokens_details"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for entry in arr {
                    let count = entry
                        .get("tokenCount")
                        .or_else(|| entry.get("token_count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    match entry
                        .get("modality")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str()
                    {
                        "AUDIO" => audio_in = audio_in.saturating_add(count),
                        "TEXT" => text_in = text_in.saturating_add(count),
                        _ => {}
                    }
                }
            }
        }

        let mut audio_out = 0u64;
        let mut text_out = 0u64;
        let mut image_out = 0u64;
        for key in [
            "responseTokensDetails",
            "response_tokens_details",
            "candidatesTokensDetails",
            "candidates_tokens_details",
        ] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for entry in arr {
                    let count = entry
                        .get("tokenCount")
                        .or_else(|| entry.get("token_count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    match entry
                        .get("modality")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str()
                    {
                        "AUDIO" => audio_out = audio_out.saturating_add(count),
                        "TEXT" => text_out = text_out.saturating_add(count),
                        "IMAGE" => image_out = image_out.saturating_add(count),
                        _ => {}
                    }
                }
            }
        }

        let input_tokens = prompt.saturating_add(tool_use_prompt);
        let output_tokens = candidates.saturating_add(thoughts);
        let usage = Self {
            input_tokens,
            output_tokens,
            cached_tokens: cached,
            audio_input_tokens: audio_in,
            audio_output_tokens: audio_out,
            text_input_tokens: text_in,
            text_output_tokens: text_out,
            image_output_tokens: image_out,
        };
        if usage.is_empty() { None } else { Some(usage) }
    }

    /// Parse OpenAI `/v1/chat/completions` or `/v1/images/generations` `usage` payload.
    pub fn from_openai_usage(usage_val: &Value) -> Option<Self> {
        let obj = usage_val.as_object()?;
        let input_tokens = read_u64_any(obj, &["prompt_tokens", "input_tokens"]);
        let output_tokens = read_u64_any(obj, &["completion_tokens", "output_tokens"]);
        let cached_tokens = usage_val
            .pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| usage_val.pointer("/input_tokens_details/cached_tokens"))
            .or_else(|| usage_val.pointer("/input_token_details/cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let audio_input_tokens = usage_val
            .pointer("/prompt_tokens_details/audio_tokens")
            .or_else(|| usage_val.pointer("/input_tokens_details/audio_tokens"))
            .or_else(|| usage_val.pointer("/input_token_details/audio_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let audio_output_tokens = usage_val
            .pointer("/completion_tokens_details/audio_tokens")
            .or_else(|| usage_val.pointer("/output_tokens_details/audio_tokens"))
            .or_else(|| usage_val.pointer("/output_token_details/audio_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let image_output_tokens = usage_val
            .pointer("/output_tokens_details/image_tokens")
            .or_else(|| usage_val.pointer("/completion_tokens_details/image_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(output_tokens.saturating_sub(audio_output_tokens));
        let usage = Self {
            input_tokens,
            output_tokens,
            cached_tokens,
            audio_input_tokens,
            audio_output_tokens,
            text_input_tokens: input_tokens.saturating_sub(audio_input_tokens),
            text_output_tokens: output_tokens
                .saturating_sub(audio_output_tokens)
                .saturating_sub(image_output_tokens),
            image_output_tokens,
        };
        if usage.is_empty() { None } else { Some(usage) }
    }

    /// Parse OpenAI `/v1/images/generations` `usage` payload.
    ///
    /// `gpt-image-*` responses report generated image tokens in `output_tokens` without an
    /// `output_tokens_details` breakdown; classify those output tokens as `image_output_tokens`
    /// so estimation prices them once via `image_output_per_1m` rather than billing both
    /// `text_output_per_1m` and `per_image_usd`.
    pub fn from_openai_image_usage(usage_val: &Value) -> Option<Self> {
        let mut usage = Self::from_openai_usage(usage_val)?;
        if usage.image_output_tokens == 0
            && usage.output_tokens > 0
            && usage.audio_output_tokens == 0
        {
            usage.image_output_tokens = usage.output_tokens;
            usage.text_output_tokens = 0;
        }
        Some(usage)
    }

    /// Parse Anthropic `/v1/messages` `usage` payload.
    pub fn from_anthropic_usage(usage_val: &Value) -> Option<Self> {
        let obj = usage_val.as_object()?;
        let input_tokens = read_u64_any(obj, &["input_tokens"]);
        let output_tokens = read_u64_any(obj, &["output_tokens"]);
        let cache_read = read_u64_any(obj, &["cache_read_input_tokens"]);
        let cache_create = read_u64_any(obj, &["cache_creation_input_tokens"]);
        let total_in = input_tokens
            .saturating_add(cache_read)
            .saturating_add(cache_create);
        let usage = Self {
            input_tokens: total_in,
            output_tokens,
            cached_tokens: cache_read,
            audio_input_tokens: 0,
            audio_output_tokens: 0,
            text_input_tokens: total_in,
            text_output_tokens: output_tokens,
            image_output_tokens: 0,
        };
        if usage.is_empty() { None } else { Some(usage) }
    }
}

fn read_u64_any(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> u64 {
    for k in keys {
        if let Some(v) = obj.get(*k).and_then(Value::as_u64) {
            return v;
        }
    }
    0
}

/// Billing follows the credential used for the request, independently of model name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    #[default]
    Metered,
    SubscriptionIncluded,
}

impl BillingMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Metered => "metered",
            Self::SubscriptionIncluded => "subscription_included",
        }
    }
}

fn provider_group(provider: &str) -> &str {
    match provider {
        "google" | "gemini_live" => "gemini",
        "openai" | "codex" | "chatgpt" => "openai_codex",
        "xai" | "grok" => "xai_grok",
        other => other,
    }
}

/// One recorded API usage event (voice turn, grounded search, image generation, or reasoning call).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiUsageEvent {
    pub billing_mode: BillingMode,
    pub audio_seconds: f64,
    pub provider: String,
    pub model: String,
    pub modality: UsageModality,
    pub tokens: TurnTokenUsage,
    pub turns: u64,
    pub image_generations: u64,
}

impl ApiUsageEvent {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        modality: UsageModality,
        tokens: TurnTokenUsage,
        turns: u64,
        image_generations: u64,
    ) -> Self {
        let provider = normalize_provider(&provider.into());
        // These are the signed-in bridge identifiers. API-key clients use openai/xai
        // or select Metered explicitly via record_turn_event.
        let billing_mode = match provider.as_str() {
            "openai_codex" | "codex" | "chatgpt" | "xai_grok" => BillingMode::SubscriptionIncluded,
            _ => BillingMode::Metered,
        };
        Self {
            billing_mode,
            audio_seconds: 0.0,
            provider,
            model: normalize_model_id(&model.into()),
            modality,
            tokens,
            turns,
            image_generations,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty() && self.turns == 0 && self.image_generations == 0
            && !(self.audio_seconds.is_finite() && self.audio_seconds > 0.0)
    }
}

/// Pinned estimated pricing entry (USD per 1M tokens and per generated image).
///
/// Pricing table reviewed: 2026-12. All rates are local estimates for budgeting visibility
/// and do not represent official provider invoices.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    /// Exact or prefix model identifier (lowercase, without `models/` prefix).
    pub model_prefix: &'static str,
    pub text_input_per_1m: f64,
    pub audio_input_per_1m: f64,
    pub cached_input_per_1m: f64,
    pub text_output_per_1m: f64,
    pub audio_output_per_1m: f64,
    pub image_output_per_1m: f64,
    pub per_image_usd: f64,
}

const fn token_rates(model: &'static str, input: f64, cached: f64, output: f64) -> ModelPricing {
    ModelPricing {
        model_prefix: model,
        text_input_per_1m: input,
        audio_input_per_1m: input,
        cached_input_per_1m: cached,
        text_output_per_1m: output,
        audio_output_per_1m: output,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    }
}

impl ModelPricing {
    /// Live sessions are duration-priced. Use family rates for signed-in aliases
    /// only when an API-key caller explicitly selects metered billing.
    pub fn audio_usd_per_minute(self) -> Option<f64> {
        match self.model_prefix {
            "gpt-live-1.2-codex" | "gpt-live-1.1-codex" | "gpt-live-1.2" | "codex" => Some(0.05),
            "grok-voice-latest" | "xai_grok" => Some(0.08),
            _ => None,
        }
    }
}

/// Pinned per-model estimated pricing table (ordered most-specific prefix first).
pub const MODEL_PRICING: &[ModelPricing] = &[
    // Standard short-context rates and speech-to-speech minutes (December 2026).
    // https://developers.openai.com/api/docs/pricing/ and https://docs.grok.com/developers/pricing
    token_rates("gpt-live-1.2-codex", 0.0, 0.0, 0.0),
    token_rates("gpt-live-1.1-codex", 0.0, 0.0, 0.0),
    token_rates("gpt-live-1.2", 0.0, 0.0, 0.0),
    token_rates("gpt-6-luna", 0.10, 0.01, 0.50),
    token_rates("gpt-6.2-sol", 2.00, 0.10, 10.00),
    token_rates("gpt-6.3-astra", 8.00, 0.40, 40.00),
    token_rates("codex", 0.0, 0.0, 0.0),
    token_rates("grok-voice-latest", 0.0, 0.0, 0.0),
    token_rates("grok-4.3", 1.25, 0.20, 2.50),
    // Historical estimates for retired aliases, which have no current listed tariff.
    token_rates("grok-4-fast", 0.20, 0.05, 0.50),
    token_rates("grok-2-vision", 2.00, 2.00, 10.00),
    token_rates("xai_grok", 0.0, 0.0, 0.0),
    // --- Gemini Live native audio ---
    ModelPricing {
        model_prefix: "gemini-4-live",
        text_input_per_1m: 0.50,
        audio_input_per_1m: 3.00,
        cached_input_per_1m: 0.125,
        text_output_per_1m: 2.00,
        audio_output_per_1m: 12.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-3.8-live",
        text_input_per_1m: 0.50,
        audio_input_per_1m: 3.00,
        cached_input_per_1m: 0.125,
        text_output_per_1m: 2.00,
        audio_output_per_1m: 12.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-3.1-flash-live",
        text_input_per_1m: 0.50,
        audio_input_per_1m: 3.00,
        cached_input_per_1m: 0.125,
        text_output_per_1m: 2.00,
        audio_output_per_1m: 12.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-2.5-flash-native-audio",
        text_input_per_1m: 0.50,
        audio_input_per_1m: 3.00,
        cached_input_per_1m: 0.125,
        text_output_per_1m: 2.00,
        audio_output_per_1m: 12.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    // --- Gemini Image Generation & Imagen ---
    ModelPricing {
        model_prefix: "gemini-nano-banana-2.1",
        text_input_per_1m: 0.30,
        audio_input_per_1m: 1.00,
        cached_input_per_1m: 0.075,
        text_output_per_1m: 2.50,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 30.00,
        per_image_usd: 0.039,
    },
    ModelPricing {
        model_prefix: "gemini-3.1-flash-lite-image",
        text_input_per_1m: 0.15,
        audio_input_per_1m: 0.50,
        cached_input_per_1m: 0.04,
        text_output_per_1m: 1.00,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 20.00,
        per_image_usd: 0.025,
    },
    ModelPricing {
        model_prefix: "gemini-2.5-flash-image",
        text_input_per_1m: 0.30,
        audio_input_per_1m: 1.00,
        cached_input_per_1m: 0.075,
        text_output_per_1m: 2.50,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 30.00,
        per_image_usd: 0.039,
    },
    ModelPricing {
        model_prefix: "imagen-4",
        text_input_per_1m: 0.0,
        audio_input_per_1m: 0.0,
        cached_input_per_1m: 0.0,
        text_output_per_1m: 0.0,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 0.0,
        per_image_usd: 0.04,
    },
    ModelPricing {
        model_prefix: "imagen-3",
        text_input_per_1m: 0.0,
        audio_input_per_1m: 0.0,
        cached_input_per_1m: 0.0,
        text_output_per_1m: 0.0,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 0.0,
        per_image_usd: 0.03,
    },
    // --- Gemini REST (Grounded Search, System 2, Visual Critic) ---
    ModelPricing {
        model_prefix: "gemini-3.8-flash",
        text_input_per_1m: 0.30,
        audio_input_per_1m: 1.00,
        cached_input_per_1m: 0.075,
        text_output_per_1m: 2.50,
        audio_output_per_1m: 2.50,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-3.5-flash-lite",
        text_input_per_1m: 0.10,
        audio_input_per_1m: 0.30,
        cached_input_per_1m: 0.025,
        text_output_per_1m: 0.40,
        audio_output_per_1m: 0.40,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-2.5-flash-lite",
        text_input_per_1m: 0.10,
        audio_input_per_1m: 0.30,
        cached_input_per_1m: 0.025,
        text_output_per_1m: 0.40,
        audio_output_per_1m: 0.40,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-2.5-flash",
        text_input_per_1m: 0.30,
        audio_input_per_1m: 1.00,
        cached_input_per_1m: 0.075,
        text_output_per_1m: 2.50,
        audio_output_per_1m: 2.50,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gemini-2.5-pro",
        text_input_per_1m: 1.25,
        audio_input_per_1m: 1.25,
        cached_input_per_1m: 0.3125,
        text_output_per_1m: 10.00,
        audio_output_per_1m: 10.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    // --- OpenAI (System 2 & Images) ---
    ModelPricing {
        model_prefix: "gpt-4o-mini",
        text_input_per_1m: 0.15,
        audio_input_per_1m: 0.15,
        cached_input_per_1m: 0.075,
        text_output_per_1m: 0.60,
        audio_output_per_1m: 0.60,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gpt-4o",
        text_input_per_1m: 2.50,
        audio_input_per_1m: 2.50,
        cached_input_per_1m: 1.25,
        text_output_per_1m: 10.00,
        audio_output_per_1m: 10.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "gpt-image-2.6-flare",
        text_input_per_1m: 5.00,
        audio_input_per_1m: 0.0,
        cached_input_per_1m: 1.25,
        text_output_per_1m: 10.00,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 40.00,
        per_image_usd: 0.04,
    },
    ModelPricing {
        model_prefix: "gpt-image-1",
        text_input_per_1m: 5.00,
        audio_input_per_1m: 0.0,
        cached_input_per_1m: 1.25,
        text_output_per_1m: 10.00,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 40.00,
        per_image_usd: 0.04,
    },
    ModelPricing {
        model_prefix: "dall-e-3",
        text_input_per_1m: 0.0,
        audio_input_per_1m: 0.0,
        cached_input_per_1m: 0.0,
        text_output_per_1m: 0.0,
        audio_output_per_1m: 0.0,
        image_output_per_1m: 0.0,
        per_image_usd: 0.04,
    },
    // --- Anthropic (System 2) ---
    ModelPricing {
        model_prefix: "claude-3-5-haiku",
        text_input_per_1m: 0.80,
        audio_input_per_1m: 0.80,
        cached_input_per_1m: 0.08,
        text_output_per_1m: 4.00,
        audio_output_per_1m: 4.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "claude-haiku-4-5",
        text_input_per_1m: 1.00,
        audio_input_per_1m: 1.00,
        cached_input_per_1m: 0.10,
        text_output_per_1m: 5.00,
        audio_output_per_1m: 5.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
    ModelPricing {
        model_prefix: "claude-sonnet-4",
        text_input_per_1m: 3.00,
        audio_input_per_1m: 3.00,
        cached_input_per_1m: 0.30,
        text_output_per_1m: 15.00,
        audio_output_per_1m: 15.00,
        image_output_per_1m: 0.0,
        per_image_usd: 0.0,
    },
];

const FALLBACK_PRICING: ModelPricing = ModelPricing {
    model_prefix: "fallback",
    text_input_per_1m: 0.50,
    audio_input_per_1m: 2.00,
    cached_input_per_1m: 0.125,
    text_output_per_1m: 2.00,
    audio_output_per_1m: 8.00,
    image_output_per_1m: 30.00,
    per_image_usd: 0.04,
};

pub fn normalize_provider(raw: &str) -> String {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

pub fn normalize_model_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("models/")
        .or_else(|| trimmed.strip_prefix("MODELS/"))
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    if stripped.is_empty() {
        "unknown".to_string()
    } else {
        stripped
    }
}

/// Look up pinned estimated pricing for a normalized or raw model identifier.
pub fn lookup_model_pricing(model: &str) -> ModelPricing {
    let norm = normalize_model_id(model);
    for entry in MODEL_PRICING {
        if norm == entry.model_prefix || norm.starts_with(entry.model_prefix) {
            return *entry;
        }
    }
    FALLBACK_PRICING
}

/// Compute estimated USD cost for a single API usage event using [`MODEL_PRICING`].
pub fn estimate_event_cost_usd(event: &ApiUsageEvent) -> f64 {
    if event.billing_mode == BillingMode::SubscriptionIncluded {
        return 0.0;
    }
    let provider = normalize_provider(&event.provider);
    if matches!(
        provider.as_str(),
        "local_openai" | "local_server" | "local_realtime" | "local_modular"
    ) {
        return 0.0;
    }
    let pricing = lookup_model_pricing(&event.model);
    if let Some(rate) = pricing.audio_usd_per_minute() {
        return round_micro_usd(event.audio_seconds * rate / 60.0);
    }
    let t = &event.tokens;

    let cached = t.cached_tokens.min(t.input_tokens);
    let uncached_in = t.input_tokens.saturating_sub(cached);
    let audio_in = t.audio_input_tokens.min(uncached_in);
    let text_in = uncached_in.saturating_sub(audio_in);

    let audio_out = t.audio_output_tokens.min(t.output_tokens);
    let remaining_out = t.output_tokens.saturating_sub(audio_out);
    let mut image_out = t.image_output_tokens.min(remaining_out);
    // Defense-in-depth: for image-generation events whose provider returns raw `output_tokens`
    // without an image-token breakdown (e.g. OpenAI `gpt-image-*`), price them once via
    // `image_output_per_1m` instead of billing both `text_output_per_1m` AND `per_image_usd`.
    if event.modality == UsageModality::ImageGen
        && image_out == 0
        && remaining_out > 0
        && pricing.image_output_per_1m > 0.0
    {
        image_out = remaining_out;
    }
    let text_out = remaining_out.saturating_sub(image_out);

    let mut cost = 0.0;
    cost += (text_in as f64 / 1_000_000.0) * pricing.text_input_per_1m;
    cost += (audio_in as f64 / 1_000_000.0) * pricing.audio_input_per_1m;
    cost += (cached as f64 / 1_000_000.0) * pricing.cached_input_per_1m;
    cost += (text_out as f64 / 1_000_000.0) * pricing.text_output_per_1m;
    cost += (audio_out as f64 / 1_000_000.0) * pricing.audio_output_per_1m;
    if image_out > 0 && pricing.image_output_per_1m > 0.0 {
        cost += (image_out as f64 / 1_000_000.0) * pricing.image_output_per_1m;
    } else if event.image_generations > 0 && pricing.per_image_usd > 0.0 {
        // Avoid double-counting when image output tokens were already priced separately.
        cost += (event.image_generations as f64) * pricing.per_image_usd;
    }

    if cost.is_finite() && cost > 0.0 {
        round_micro_usd(cost)
    } else {
        0.0
    }
}

fn round_micro_usd(v: f64) -> f64 {
    if !v.is_finite() || v <= 0.0 {
        0.0
    } else {
        (v * 1_000_000.0).round() / 1_000_000.0
    }
}

/// Validate an optional monthly credit budget in USD (`>= 0.01` and `<= 100_000.0` after rounding).
pub fn validate_monthly_budget_usd(budget: Option<f64>) -> Result<Option<f64>, String> {
    match budget {
        None => Ok(None),
        Some(v) => {
            if !v.is_finite() {
                return Err(format!(
                    "monthly_budget_usd must be finite and within [{MIN_MONTHLY_BUDGET_USD:.2}, {MAX_MONTHLY_BUDGET_USD}]"
                ));
            }
            // Round to cents BEFORE bounds checks so sub-cent values (e.g. 0.004 -> 0.0)
            // never bypass the > 0 cap check or create a 0.0 split-brain on disk.
            let rounded = (v * 100.0).round() / 100.0;
            if !rounded.is_finite()
                || rounded < MIN_MONTHLY_BUDGET_USD
                || rounded > MAX_MONTHLY_BUDGET_USD
            {
                return Err(format!(
                    "monthly_budget_usd must be finite and within [{MIN_MONTHLY_BUDGET_USD:.2}, {MAX_MONTHLY_BUDGET_USD}]"
                ));
            }
            Ok(Some(rounded))
        }
    }
}

/// Validate a billing cycle reset day (`1..=28`).
pub fn validate_budget_reset_day(day: u8) -> Result<u8, String> {
    if !(1..=28).contains(&day) {
        return Err("budget_reset_day must be within 1..=28".to_string());
    }
    Ok(day)
}

/// Compute inclusive `(cycle_start, cycle_end)` dates for `today` given `reset_day` (`1..=28`).
pub fn billing_cycle_bounds(today: NaiveDate, reset_day: u8) -> (NaiveDate, NaiveDate) {
    let day = u32::from(reset_day.clamp(1, 28));
    let (start_year, start_month, next_year, next_month) = if today.day() >= day {
        let (ny, nm) = if today.month() == 12 {
            (today.year() + 1, 1)
        } else {
            (today.year(), today.month() + 1)
        };
        (today.year(), today.month(), ny, nm)
    } else {
        let (py, pm) = if today.month() == 1 {
            (today.year() - 1, 12)
        } else {
            (today.year(), today.month() - 1)
        };
        (py, pm, today.year(), today.month())
    };
    let start = NaiveDate::from_ymd_opt(start_year, start_month, day).unwrap_or(today);
    let next_start = NaiveDate::from_ymd_opt(next_year, next_month, day).unwrap_or(today);
    let end = next_start
        .checked_sub_signed(Duration::days(1))
        .unwrap_or(today);
    (start, end)
}

/// Per-provider/model usage breakdown within a bucket or billing month.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageStats {
    #[serde(default)]
    pub billing_mode: BillingMode,
    #[serde(default)]
    pub audio_seconds: f64,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub audio_input_tokens: u64,
    #[serde(default)]
    pub audio_output_tokens: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub image_generations: u64,
    #[serde(default)]
    pub estimated_cost_usd: f64,
}

impl ModelUsageStats {
    fn add_event(&mut self, event: &ApiUsageEvent, cost_usd: f64) {
        self.input_tokens = self.input_tokens.saturating_add(event.tokens.input_tokens);
        self.output_tokens = self
            .output_tokens
            .saturating_add(event.tokens.output_tokens);
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(event.tokens.cached_tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(event.tokens.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(event.tokens.audio_output_tokens);
        self.turns = self.turns.saturating_add(event.turns);
        self.audio_seconds += event.audio_seconds;
        self.image_generations = self
            .image_generations
            .saturating_add(event.image_generations);
        self.estimated_cost_usd = round_micro_usd(self.estimated_cost_usd + cost_usd);
    }

    fn merge(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(other.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(other.audio_output_tokens);
        self.turns = self.turns.saturating_add(other.turns);
        self.audio_seconds += other.audio_seconds;
        self.image_generations = self
            .image_generations
            .saturating_add(other.image_generations);
        self.estimated_cost_usd =
            round_micro_usd(self.estimated_cost_usd + other.estimated_cost_usd);
    }
}

/// Summary totals for a single window (today, billing month, or all-time).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotalsSummary {
    #[serde(default)]
    pub audio_seconds: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub audio_input_tokens: u64,
    pub audio_output_tokens: u64,
    pub turns: u64,
    pub image_generations: u64,
    pub estimated_cost_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageBucket {
    #[serde(default)]
    audio_seconds: f64,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    audio_input_tokens: u64,
    #[serde(default)]
    audio_output_tokens: u64,
    #[serde(default)]
    turns: u64,
    #[serde(default)]
    image_generations: u64,
    #[serde(default)]
    estimated_cost_usd: f64,
    #[serde(default)]
    by_model: BTreeMap<String, ModelUsageStats>,
}

impl UsageBucket {
    fn add_event(&mut self, event: &ApiUsageEvent, cost_usd: f64) {
        self.input_tokens = self.input_tokens.saturating_add(event.tokens.input_tokens);
        self.output_tokens = self
            .output_tokens
            .saturating_add(event.tokens.output_tokens);
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(event.tokens.cached_tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(event.tokens.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(event.tokens.audio_output_tokens);
        self.turns = self.turns.saturating_add(event.turns);
        self.audio_seconds += event.audio_seconds;
        self.image_generations = self
            .image_generations
            .saturating_add(event.image_generations);
        self.estimated_cost_usd = round_micro_usd(self.estimated_cost_usd + cost_usd);

        let mut key = format!("{}/{}", event.provider, event.model);
        if event.billing_mode == BillingMode::SubscriptionIncluded {
            key.push_str("/subscription_included");
        }
        let entry = self
            .by_model
            .entry(key)
            .or_insert_with(|| ModelUsageStats {
                billing_mode: event.billing_mode,
                provider: event.provider.clone(),
                model: event.model.clone(),
                ..Default::default()
            });
        entry.add_event(event, cost_usd);
    }

    fn merge(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(other.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(other.audio_output_tokens);
        self.turns = self.turns.saturating_add(other.turns);
        self.audio_seconds += other.audio_seconds;
        self.image_generations = self
            .image_generations
            .saturating_add(other.image_generations);
        self.estimated_cost_usd =
            round_micro_usd(self.estimated_cost_usd + other.estimated_cost_usd);
        for (key, stats) in &other.by_model {
            let entry = self
                .by_model
                .entry(key.clone())
                .or_insert_with(|| ModelUsageStats {
                    billing_mode: stats.billing_mode,
                    provider: stats.provider.clone(),
                    model: stats.model.clone(),
                    ..Default::default()
                });
            entry.merge(stats);
        }
    }

    fn to_totals(&self) -> UsageTotalsSummary {
        UsageTotalsSummary {
            audio_seconds: self.audio_seconds,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
            audio_input_tokens: self.audio_input_tokens,
            audio_output_tokens: self.audio_output_tokens,
            turns: self.turns,
            image_generations: self.image_generations,
            estimated_cost_usd: round_micro_usd(self.estimated_cost_usd),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub turns: u64,
    pub audio_seconds: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub audio_input_tokens: u64,
    pub audio_output_tokens: u64,
    pub estimated_usd: f64,
    pub billing_mode: String,
}

impl ProviderUsage {
    fn add_model(&mut self, model: &ModelUsageStats) {
        self.turns = self.turns.saturating_add(model.turns);
        self.audio_seconds += model.audio_seconds;
        self.input_tokens = self.input_tokens.saturating_add(model.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(model.output_tokens);
        self.audio_input_tokens = self.audio_input_tokens.saturating_add(model.audio_input_tokens);
        self.audio_output_tokens = self.audio_output_tokens.saturating_add(model.audio_output_tokens);
        self.estimated_usd = round_micro_usd(self.estimated_usd + model.estimated_cost_usd);
        let mode = model.billing_mode.as_str();
        if self.billing_mode.is_empty() {
            self.billing_mode = mode.into();
        } else if self.billing_mode != mode {
            self.billing_mode = "mixed".into();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillingDepletion {
    pub depleted_at_unix: u64,
    pub cooldown_until_unix: u64,
    pub cooldown_reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BillingAlerts {
    pub gemini_credits_depleted: bool,
    pub depleted_at_unix: Option<u64>,
    pub cooldown_reason: Option<String>,
    pub cooldown_until_unix: Option<u64>,
    pub by_provider: BTreeMap<String, BillingDepletion>,
}

fn default_schema_version() -> u32 {
    1
}

fn default_budget_reset_day() -> u8 {
    DEFAULT_BUDGET_RESET_DAY
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedApiUsage {
    #[serde(default)]
    depletions: BTreeMap<String, BillingDepletion>,
    #[serde(default = "default_schema_version")]
    version: u32,
    #[serde(default)]
    monthly_budget_usd: Option<f64>,
    #[serde(default = "default_budget_reset_day")]
    budget_reset_day: u8,
    #[serde(default)]
    days: BTreeMap<String, UsageBucket>,
    #[serde(default)]
    all_time: UsageBucket,
    #[serde(default)]
    updated_at_unix: Option<u64>,
}

impl Default for PersistedApiUsage {
    fn default() -> Self {
        Self {
            version: 1,
            depletions: BTreeMap::new(),
            monthly_budget_usd: None,
            budget_reset_day: DEFAULT_BUDGET_RESET_DAY,
            days: BTreeMap::new(),
            all_time: UsageBucket::default(),
            updated_at_unix: None,
        }
    }
}

/// Complete API usage & credit budget snapshot exposed in `/api/state`, `/api/usage`, and `device.diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiUsageSummary {
    #[serde(default)]
    pub by_provider: BTreeMap<String, ProviderUsage>,
    #[serde(default)]
    pub billing_alerts: BillingAlerts,
    #[serde(default)]
    pub budget_spend_usd: f64,
    /// Estimates use tokens, generated images and billable session duration.
    pub estimated: bool,
    pub pricing_note: String,
    pub today_key: String,
    pub billing_cycle_start: String,
    pub billing_cycle_end: String,
    pub monthly_budget_usd: Option<f64>,
    pub budget_reset_day: u8,
    pub today_cost_usd: f64,
    pub month_cost_usd: f64,
    pub all_time_cost_usd: f64,
    pub remaining_budget_usd: Option<f64>,
    pub budget_used_ratio: Option<f64>,
    pub today: UsageTotalsSummary,
    pub month: UsageTotalsSummary,
    pub all_time: UsageTotalsSummary,
    pub models: Vec<ModelUsageStats>,
    pub updated_at_unix: Option<u64>,
}

impl ApiUsageSummary {
    /// Compact read-only usage/remaining line for on-device Quack Settings.
    pub fn format_on_device_line(&self, ui_lang: &str) -> String {
        let lang = crate::state::normalize_lang_tag(ui_lang);
        if self.billing_alerts.gemini_credits_depleted {
            return match lang.as_str() {
                "he" => "הקרדיטים של Gemini אזלו",
                "ru" => "Кредиты Gemini исчерпаны",
                _ => "Gemini credits depleted",
            }.to_owned();
        }
        let spent = format_usd(if self.monthly_budget_usd.is_some() {
            self.budget_spend_usd
        } else {
            self.month_cost_usd
        });
        if let Some(budget) = self.monthly_budget_usd {
            let cap = format_compact_cap_usd(budget);
            if self.budget_spend_usd > budget {
                let over = format_usd(self.budget_spend_usd - budget);
                return match lang.as_str() {
                    "he" => format!("משוער {spent} / {cap} · חריגה {over}"),
                    "ru" => format!("~{spent} / {cap} · +{over}"),
                    _ => format!("Est. {spent} / {cap} · {over} over"),
                };
            }
            let left = format_usd(self.remaining_budget_usd.unwrap_or(0.0));
            return match lang.as_str() {
                "he" => format!("משוער {spent} / {cap} · נותר {left}"),
                "ru" => format!("~{spent} / {cap} · ост. {left}"),
                _ => format!("Est. {spent} / {cap} · {left} left"),
            };
        }
        match lang.as_str() {
            "he" => format!("משוער {spent} החודש"),
            "ru" => format!("~{spent} за месяц"),
            _ => format!("Est. {spent} this month"),
        }
    }

    /// Progress fraction (`0.0..=1.0`) when a monthly cap is configured, or `-1.0` when unset.
    pub fn on_device_budget_progress(&self) -> f32 {
        match self.budget_used_ratio {
            Some(r) if r.is_finite() => r.clamp(0.0, 1.0) as f32,
            _ => -1.0,
        }
    }

    /// Whether current billing-month estimated spend exceeds the configured monthly cap.
    pub fn is_over_budget(&self) -> bool {
        self.monthly_budget_usd
            .is_some_and(|cap| self.budget_spend_usd > cap)
    }
}

fn format_usd(value: f64) -> String {
    let clamped = if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    };
    format!("${clamped:.2}")
}

fn format_compact_cap_usd(value: f64) -> String {
    let clamped = if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    };
    if (clamped - clamped.round()).abs() < 0.005 {
        format!("${:.0}", clamped.round())
    } else {
        format!("${clamped:.2}")
    }
}

fn load_usage_file(path: &Path) -> Result<PersistedApiUsage, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut parsed: PersistedApiUsage =
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    parsed.budget_reset_day = parsed.budget_reset_day.clamp(1, 28);
    if let Some(cap) = parsed.monthly_budget_usd {
        parsed.monthly_budget_usd = validate_monthly_budget_usd(Some(cap)).ok().flatten();
    }
    Ok(parsed)
}

struct ApiUsageState {
    data: PersistedApiUsage,
    rev: u64,
}

struct ApiUsagePersist {
    path: PathBuf,
    inner: Mutex<ApiUsageState>,
    /// Serializes disk persistence and tracks the latest durably flushed revision.
    /// INVARIANT: Always acquire `writes` BEFORE `inner` to prevent deadlocks.
    writes: Mutex<u64>,
}

impl ApiUsagePersist {
    fn write_state(&self, state: &PersistedApiUsage) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        crate::backup::write_file_atomic_durable_with_bak(&self.path, &bytes, 0o600)
            .map_err(|e| format!("persist api_usage: {e}"))
    }

    fn flush_latest(&self) -> Result<(), String> {
        let mut flushed_rev = self.writes.lock().unwrap();
        let (snapshot, rev) = {
            let guard = self.inner.lock().unwrap();
            if guard.rev == *flushed_rev && self.path.exists() {
                return Ok(());
            }
            (guard.data.clone(), guard.rev)
        };
        self.write_state(&snapshot)?;
        *flushed_rev = rev;
        Ok(())
    }
}

/// Thread-safe, atomic `0600` local API usage ledger persisted in `<state_dir>/api_usage.json`.
pub struct ApiUsageStore {
    persist: Arc<ApiUsagePersist>,
}

impl std::fmt::Debug for ApiUsageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiUsageStore")
            .field("path", &self.persist.path)
            .finish_non_exhaustive()
    }
}

impl ApiUsageStore {
    pub fn open(state_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(state_dir).map_err(|e| format!("create api_usage dir: {e}"))?;
        let path = state_dir.join(API_USAGE_FILE);
        let bak_path = crate::backup::backup_sidecar_path(&path).ok();
        let persisted = if path.exists() {
            match load_usage_file(&path) {
                Ok(p) => p,
                Err(primary_err) => {
                    tracing::warn!(error = %primary_err, "api_usage.json unreadable; checking .bak fallback");
                    match bak_path
                        .as_deref()
                        .filter(|p| p.exists())
                        .map(load_usage_file)
                    {
                        Some(Ok(bak)) => bak,
                        _ => PersistedApiUsage::default(),
                    }
                }
            }
        } else if let Some(Ok(bak)) = bak_path
            .as_deref()
            .filter(|p| p.exists())
            .map(load_usage_file)
        {
            bak
        } else {
            PersistedApiUsage::default()
        };

        let store = Self {
            persist: Arc::new(ApiUsagePersist {
                path,
                inner: Mutex::new(ApiUsageState {
                    data: persisted,
                    rev: 0,
                }),
                writes: Mutex::new(0),
            }),
        };
        if !store.persist.path.exists() {
            store.persist.flush_latest()?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.persist.path
    }

    /// Synchronously flush the latest ledger snapshot to disk (useful in shutdown and async tests).
    pub fn flush_sync(&self) -> Result<(), String> {
        self.persist.flush_latest()
    }

    /// Record one usage event at the current local date and return its estimated USD cost.
    pub fn record(&self, event: ApiUsageEvent) -> f64 {
        let today = Local::now().date_naive();
        let now_unix = Utc::now().timestamp().max(0) as u64;
        self.record_at(event, today, now_unix)
    }

    /// Record exactly one completed live turn, including duration-only or count-only turns.
    pub fn record_turn_event(
        &self,
        provider: &str,
        model: &str,
        billing_mode: BillingMode,
        tokens: TurnTokenUsage,
        audio_seconds: f64,
    ) -> f64 {
        self.record_turn_event_with_turns(provider, model, billing_mode, tokens, audio_seconds, 1)
    }

    /// Record live-turn usage with an explicit turn count (`turns = 0` for trailing session
    /// flushes so residual tokens/audio are accounted without inflating turns or clearing a
    /// billing depletion alert).
    pub fn record_turn_event_with_turns(
        &self,
        provider: &str,
        model: &str,
        billing_mode: BillingMode,
        tokens: TurnTokenUsage,
        audio_seconds: f64,
        turns: u64,
    ) -> f64 {
        let mut event = ApiUsageEvent::new(provider, model, UsageModality::VoiceLive, tokens, turns, 0);
        event.billing_mode = billing_mode;
        event.audio_seconds = audio_seconds;
        self.record(event)
    }

    /// Store only a diagnostic code. Provider error bodies can contain credentials or user text.
    pub fn record_provider_billing_depleted(
        &self,
        provider: &str,
        reason: &str,
        cooldown_until_unix: u64,
    ) -> Result<(), String> {
        let now = Utc::now().timestamp().max(0) as u64;
        let code = match reason.trim() {
            "http_402" | "payment_required" | "credits_depleted" | "gemini_credits_depleted"
            | "insufficient_quota" | "billing_depleted" => reason.trim(),
            _ => "billing_depleted",
        };
        self.set_depletion(provider, (cooldown_until_unix > now).then(|| BillingDepletion {
            depleted_at_unix: now,
            cooldown_until_unix,
            cooldown_reason: code.into(),
        }))
    }

    pub fn clear_provider_billing_depleted(&self, provider: &str) -> Result<(), String> {
        self.set_depletion(provider, None)
    }

    fn set_depletion(&self, provider: &str, alert: Option<BillingDepletion>) -> Result<(), String> {
        let normalized = normalize_provider(provider);
        let key = provider_group(&normalized);
        if !matches!(key, "gemini" | "openai_codex" | "xai_grok") {
            return Err("unsupported billing provider".into());
        }
        let depleted = alert.is_some();
        {
            let mut guard = self.persist.inner.lock().unwrap();
            if let Some(value) = alert {
                guard.data.depletions.insert(key.to_owned(), value);
            } else if guard.data.depletions.remove(key).is_none() {
                return Ok(());
            }
            guard.data.updated_at_unix = Some(Utc::now().timestamp().max(0) as u64);
            guard.rev = guard.rev.wrapping_add(1);
        }
        log::info!(event = "api_billing_alert", provider = key, depleted; "updated provider billing alert");
        self.flush_sync()
    }

    /// Deterministic recording entry point for tests across midnight/month boundaries.
    pub fn record_at(&self, event: ApiUsageEvent, today: NaiveDate, now_unix: u64) -> f64 {
        if event.is_empty() {
            return 0.0;
        }
        let event = ApiUsageEvent {
            audio_seconds: if event.audio_seconds.is_finite() && event.audio_seconds > 0.0 {
                event.audio_seconds
            } else {
                0.0
            },
            provider: normalize_provider(&event.provider),
            model: normalize_model_id(&event.model),
            ..event
        };
        let cost_usd = estimate_event_cost_usd(&event);
        let date_key = today.format("%Y-%m-%d").to_string();

        // Commit the updated state to memory immediately so readers observe it right away
        // without blocking Tokio worker threads on fsync / rename disk I/O.
        let month_cost_usd = {
            let mut guard = self.persist.inner.lock().unwrap();
            guard
                .data
                .days
                .entry(date_key)
                .or_default()
                .add_event(&event, cost_usd);
            guard.data.all_time.add_event(&event, cost_usd);
            guard.data.depletions.retain(|key, alert| {
                alert.cooldown_until_unix > now_unix
                    && ((event.turns == 0 && event.image_generations == 0)
                        || key != provider_group(&event.provider))
            });
            guard.data.updated_at_unix = Some(now_unix);

            // Retain bounded recent daily buckets while keeping `all_time` cumulative forever.
            if let Some(cutoff) = today.checked_sub_signed(Duration::days(MAX_RETAINED_DAYS)) {
                let cutoff_key = cutoff.format("%Y-%m-%d").to_string();
                guard
                    .data
                    .days
                    .retain(|k, _| k.as_str() >= cutoff_key.as_str());
            }

            guard.rev = guard.rev.wrapping_add(1);
            compute_summary_from_state(&guard.data, today).month_cost_usd
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let persist = Arc::clone(&self.persist);
            handle.spawn_blocking(move || {
                if let Err(err) = persist.flush_latest() {
                    tracing::warn!(error = %err, "failed persisting api_usage.json");
                }
            });
        } else if let Err(err) = self.persist.flush_latest() {
            tracing::warn!(error = %err, "failed persisting api_usage.json");
        }

        log::info!(
            event = "api_usage_recorded",
            provider = event.provider.as_str(),
            model = event.model.as_str(),
            modality = event.modality.as_str(),
            billing_mode = event.billing_mode.as_str(),
            audio_seconds = event.audio_seconds,
            input_tokens = event.tokens.input_tokens,
            output_tokens = event.tokens.output_tokens,
            cached_tokens = event.tokens.cached_tokens,
            audio_input_tokens = event.tokens.audio_input_tokens,
            audio_output_tokens = event.tokens.audio_output_tokens,
            turns = event.turns,
            image_generations = event.image_generations,
            estimated_cost_usd = cost_usd,
            month_cost_usd = month_cost_usd;
            "recorded estimated API usage"
        );

        cost_usd
    }

    /// Update or clear the optional monthly credit budget cap and reset day (`1..=28`).
    ///
    /// Persists synchronously under the write lock so HTTP 200 guarantees durability on disk.
    pub fn set_budget(
        &self,
        monthly_budget_usd: Option<f64>,
        budget_reset_day: Option<u8>,
    ) -> Result<ApiUsageSummary, String> {
        let validated_budget = validate_monthly_budget_usd(monthly_budget_usd)?;
        let validated_day = match budget_reset_day {
            Some(day) => Some(validate_budget_reset_day(day)?),
            None => None,
        };
        let today = Local::now().date_naive();
        let now_unix = Utc::now().timestamp().max(0) as u64;

        let summary = {
            let mut flushed_rev = self.persist.writes.lock().unwrap();
            let (prev_budget, prev_reset_day, prev_updated_at, snapshot, rev, summary) = {
                let mut guard = self.persist.inner.lock().unwrap();
                let prev_budget = guard.data.monthly_budget_usd;
                let prev_reset_day = guard.data.budget_reset_day;
                let prev_updated_at = guard.data.updated_at_unix;
                guard.data.monthly_budget_usd = validated_budget;
                if let Some(day) = validated_day {
                    guard.data.budget_reset_day = day;
                }
                guard.data.updated_at_unix = Some(now_unix);
                guard.rev = guard.rev.wrapping_add(1);
                let snapshot = guard.data.clone();
                let summary = compute_summary_from_state(&snapshot, today);
                (
                    prev_budget,
                    prev_reset_day,
                    prev_updated_at,
                    snapshot,
                    guard.rev,
                    summary,
                )
            };
            if let Err(err) = self.persist.write_state(&snapshot) {
                let mut guard = self.persist.inner.lock().unwrap();
                guard.data.monthly_budget_usd = prev_budget;
                guard.data.budget_reset_day = prev_reset_day;
                guard.data.updated_at_unix = prev_updated_at;
                return Err(err);
            }
            *flushed_rev = rev;
            summary
        };

        log::info!(
            event = "api_usage_budget_updated",
            budget_configured = summary.monthly_budget_usd.is_some(),
            monthly_budget_usd = summary.monthly_budget_usd.unwrap_or(0.0),
            budget_reset_day = summary.budget_reset_day;
            "updated monthly API credit budget"
        );

        Ok(summary)
    }

    /// Read the currently configured `(monthly_budget_usd, budget_reset_day)`.
    pub fn budget_config(&self) -> (Option<f64>, u8) {
        let g = self.persist.inner.lock().unwrap();
        (g.data.monthly_budget_usd, g.data.budget_reset_day)
    }

    /// Return the current usage summary as of today's local date.
    pub fn summary(&self) -> ApiUsageSummary {
        self.summary_for_date(Local::now().date_naive())
    }

    /// Deterministic summary computation for a given calendar date.
    pub fn summary_for_date(&self, today: NaiveDate) -> ApiUsageSummary {
        let guard = self.persist.inner.lock().unwrap();
        compute_summary_from_state(&guard.data, today)
    }
}

fn compute_summary_from_state(state: &PersistedApiUsage, today: NaiveDate) -> ApiUsageSummary {
    let reset_day = state.budget_reset_day.clamp(1, 28);
    let today_key = today.format("%Y-%m-%d").to_string();
    let (cycle_start, cycle_end) = billing_cycle_bounds(today, reset_day);
    let cycle_start_key = cycle_start.format("%Y-%m-%d").to_string();
    let cycle_end_key = cycle_end.format("%Y-%m-%d").to_string();

    let today_totals = state
        .days
        .get(&today_key)
        .map(UsageBucket::to_totals)
        .unwrap_or_default();

    let mut month_bucket = UsageBucket::default();
    for (date_key, bucket) in &state.days {
        if date_key.as_str() >= cycle_start_key.as_str()
            && date_key.as_str() <= cycle_end_key.as_str()
        {
            month_bucket.merge(bucket);
        }
    }
    let month_totals = month_bucket.to_totals();
    let all_time_totals = state.all_time.to_totals();

    let mut models: Vec<ModelUsageStats> = month_bucket.by_model.into_values().collect();
    models.sort_by(|a, b| {
        b.estimated_cost_usd
            .total_cmp(&a.estimated_cost_usd)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.model.cmp(&b.model))
    });

    let mut by_provider = BTreeMap::<String, ProviderUsage>::new();
    for model in &models {
        by_provider.entry(provider_group(&model.provider).to_owned()).or_default().add_model(model);
    }
    for key in ["gemini", "openai_codex", "xai_grok"] {
        by_provider.entry(key.into()).or_insert_with(|| ProviderUsage {
            billing_mode: "unused".into(),
            ..Default::default()
        });
    }
    let budget_spend_usd = by_provider["gemini"].estimated_usd;
    let now = Utc::now().timestamp().max(0) as u64;
    let mut active = state.depletions.clone();
    active.retain(|_, alert| alert.cooldown_until_unix > now);
    let gemini = active.get("gemini");
    let billing_alerts = BillingAlerts {
        gemini_credits_depleted: gemini.is_some(),
        depleted_at_unix: gemini.map(|a| a.depleted_at_unix),
        cooldown_reason: gemini.map(|a| a.cooldown_reason.clone()),
        cooldown_until_unix: gemini.map(|a| a.cooldown_until_unix),
        by_provider: active,
    };
    let remaining_budget_usd = state
        .monthly_budget_usd
        .map(|cap| round_micro_usd((cap - budget_spend_usd).max(0.0)));
    let budget_used_ratio = state.monthly_budget_usd.and_then(|cap| {
        if cap > 0.0 {
            Some(round_micro_usd(budget_spend_usd / cap))
        } else {
            None
        }
    });

    ApiUsageSummary {
        by_provider,
        budget_spend_usd,
        billing_alerts,
        estimated: true,
        pricing_note: PRICING_ESTIMATE_NOTE.to_string(),
        today_key,
        billing_cycle_start: cycle_start_key,
        billing_cycle_end: cycle_end_key,
        monthly_budget_usd: state.monthly_budget_usd,
        budget_reset_day: reset_day,
        today_cost_usd: today_totals.estimated_cost_usd,
        month_cost_usd: month_totals.estimated_cost_usd,
        all_time_cost_usd: all_time_totals.estimated_cost_usd,
        remaining_budget_usd,
        budget_used_ratio,
        today: today_totals,
        month: month_totals,
        all_time: all_time_totals,
        models,
        updated_at_unix: state.updated_at_unix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn signed_in_live_turns_keep_duration_and_realtime_tokens_without_spend() {
        let dir = tempdir().unwrap();
        let store = ApiUsageStore::open(dir.path()).unwrap();
        store.set_budget(Some(1.0), None).unwrap();
        let tokens = TurnTokenUsage::from_openai_usage(&json!({
            "input_tokens": 300, "output_tokens": 120,
            "input_token_details": {"audio_tokens": 240, "cached_tokens": 10},
            "output_token_details": {"audio_tokens": 100}
        })).unwrap();
        assert_eq!(tokens.cached_tokens, 10);
        assert_eq!(tokens.text_output_tokens, 20);
        for (provider, model) in [("openai_codex", "gpt-live-1.2-codex"), ("xai_grok", "grok-voice-latest")] {
            assert_eq!(store.record_turn_event(provider, model, BillingMode::SubscriptionIncluded,
                tokens.clone(), 3.25), 0.0);
            assert_eq!(store.record_turn_event(provider, model, BillingMode::SubscriptionIncluded,
                TurnTokenUsage::default(), 0.0), 0.0);
            let mut duration_only = ApiUsageEvent::new(provider, model, UsageModality::VoiceLive,
                TurnTokenUsage::default(), 0, 0);
            duration_only.audio_seconds = 1.5;
            assert_eq!(store.record(duration_only), 0.0);
        }
        let summary = ApiUsageStore::open(dir.path()).unwrap().summary();
        assert_eq!(summary.month.turns, 4);
        assert_eq!(summary.month.audio_seconds, 9.5);
        assert_eq!(summary.month_cost_usd, 0.0);
        assert_eq!(summary.remaining_budget_usd, Some(1.0));
        for provider in ["openai_codex", "xai_grok"] {
            let stats = &summary.by_provider[provider];
            assert_eq!(stats.billing_mode, "subscription_included");
            assert_eq!(stats.turns, 2);
            assert_eq!(stats.audio_seconds, 4.75);
            assert_eq!(stats.audio_input_tokens, 240);
            assert_eq!(stats.audio_output_tokens, 100);
            assert_eq!(stats.estimated_usd, 0.0);
        }
    }

    #[test]
    fn metered_live_minutes_do_not_consume_gemini_credits_or_double_bill_tokens() {
        let dir = tempdir().unwrap();
        let store = ApiUsageStore::open(dir.path()).unwrap();
        store.set_budget(Some(0.10), None).unwrap();
        for model in ["gpt-live-1.2-codex", "gpt-live-1.1-codex", "gpt-live-1.2", "codex",
            "gpt-6-luna", "gpt-6.2-sol", "gpt-6.3-astra", "grok-voice-latest", "grok-4.3",
            "grok-4-fast", "grok-2-vision", "xai_grok"] {
            assert_eq!(lookup_model_pricing(model).model_prefix, model);
        }
        let tokens = TurnTokenUsage { input_tokens: 1_000_000, ..Default::default() };
        for (provider, model, price) in [
            ("openai_codex", "gpt-live-1.2", 0.05), ("xai_grok", "grok-voice-latest", 0.08),
        ] {
            assert_eq!(store.record_turn_event(provider, model, BillingMode::Metered, tokens.clone(), 60.0), price);
            assert_eq!(store.record_turn_event(provider, model, BillingMode::SubscriptionIncluded,
                tokens.clone(), 60.0), 0.0);
        }
        let summary = store.summary();
        assert_eq!(summary.by_provider["xai_grok"].billing_mode, "mixed");
        assert_eq!(summary.by_provider["openai_codex"].estimated_usd, 0.05);
        assert_eq!(summary.month_cost_usd, 0.13);
        assert_eq!(summary.budget_used_ratio, Some(0.0));
        assert!(!summary.is_over_budget());
        assert_eq!(summary.remaining_budget_usd, Some(0.10));
        store.record(ApiUsageEvent::new("gemini", "imagen-4.0-generate-001",
            UsageModality::ImageGen, TurnTokenUsage::default(), 0, 1));
        assert_eq!(store.summary().remaining_budget_usd, Some(0.06));
    }

    #[test]
    fn billing_alerts_survive_restart_expire_and_clear_only_on_matching_success() {
        let dir = tempdir().unwrap();
        let open = || ApiUsageStore::open(dir.path()).unwrap();
        let now = Utc::now().timestamp() as u64;
        open().record_provider_billing_depleted("gemini", "http_402", now + 900).unwrap();
        let store = open();
        let alerts = store.summary().billing_alerts;
        assert!(alerts.gemini_credits_depleted);
        assert_eq!(store.summary().format_on_device_line("en"), "Gemini credits depleted");
        assert_eq!(alerts.cooldown_reason.as_deref(), Some("http_402"));
        assert_eq!(alerts.cooldown_until_unix, Some(now + 900));
        assert!(alerts.depleted_at_unix.is_some());
        store.record_turn_event("xai_grok", "grok-voice-latest", BillingMode::SubscriptionIncluded,
            TurnTokenUsage::default(), 2.0);
        assert!(open().summary().billing_alerts.gemini_credits_depleted);
        store.record_turn_event("gemini", "gemini-4-live", BillingMode::Metered,
            TurnTokenUsage::default(), 0.0);
        assert!(!open().summary().billing_alerts.gemini_credits_depleted);
        store.record_provider_billing_depleted("gemini", "untrusted provider body", now + 900).unwrap();
        assert!(!std::fs::read_to_string(store.path()).unwrap().contains("untrusted provider body"));
        store.persist.inner.lock().unwrap().data.depletions.get_mut("gemini").unwrap()
            .cooldown_until_unix = now - 1;
        assert!(!store.summary().billing_alerts.gemini_credits_depleted);
        store.clear_provider_billing_depleted("gemini").unwrap();
        assert!(!open().summary().billing_alerts.gemini_credits_depleted);
    }

    #[test]
    fn parses_gemini_live_and_rest_usage_metadata_with_modalities() {
        let live_meta = json!({
            "promptTokenCount": 1200,
            "responseTokenCount": 450,
            "cachedContentTokenCount": 200,
            "thoughtsTokenCount": 50,
            "promptTokensDetails": [
                { "modality": "TEXT", "tokenCount": 700 },
                { "modality": "AUDIO", "tokenCount": 500 }
            ],
            "responseTokensDetails": [
                { "modality": "AUDIO", "tokenCount": 400 },
                { "modality": "TEXT", "tokenCount": 50 }
            ]
        });
        let parsed = TurnTokenUsage::from_gemini_usage_metadata(&live_meta).unwrap();
        assert_eq!(parsed.input_tokens, 1200);
        assert_eq!(parsed.output_tokens, 500); // 450 + 50 thoughts
        assert_eq!(parsed.cached_tokens, 200);
        assert_eq!(parsed.text_input_tokens, 700);
        assert_eq!(parsed.audio_input_tokens, 500);
        assert_eq!(parsed.audio_output_tokens, 400);
        assert_eq!(parsed.text_output_tokens, 50);

        let event = ApiUsageEvent::new(
            "gemini",
            "models/gemini-4-live",
            UsageModality::VoiceLive,
            parsed,
            1,
            0,
        );
        // uncached_in = 1000 -> audio_in 500 ($3/1M = 0.0015), text_in 500 ($0.5/1M = 0.00025)
        // cached = 200 ($0.125/1M = 0.000025)
        // audio_out = 400 ($12/1M = 0.0048), text_out = 100 ($2/1M = 0.0002)
        // total = 0.006775
        let cost = estimate_event_cost_usd(&event);
        assert!((cost - 0.006775).abs() < 1e-6, "unexpected cost: {cost}");
    }

    #[test]
    fn imagen_flat_image_rate_and_gemini_image_token_rate_avoid_double_counting() {
        let imagen = ApiUsageEvent::new(
            "gemini",
            "imagen-3.0-generate-002",
            UsageModality::ImageGen,
            TurnTokenUsage::default(),
            0,
            1,
        );
        assert!((estimate_event_cost_usd(&imagen) - 0.03).abs() < 1e-6);

        let gemini_img_tokens = ApiUsageEvent::new(
            "gemini",
            "gemini-nano-banana-2.1",
            UsageModality::ImageGen,
            TurnTokenUsage {
                input_tokens: 100,
                output_tokens: 1290,
                image_output_tokens: 1290,
                ..Default::default()
            },
            0,
            1,
        );
        // 100 * 0.30/1M + 1290 * 30/1M = 0.00003 + 0.0387 = 0.03873 (no double-counted +0.039)
        let cost = estimate_event_cost_usd(&gemini_img_tokens);
        assert!((cost - 0.03873).abs() < 1e-5, "unexpected image cost: {cost}");
    }

    #[test]
    fn billing_cycle_bounds_handle_first_mid_month_and_year_wrap() {
        assert_eq!(
            billing_cycle_bounds(NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(), 1),
            (
                NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            )
        );
        assert_eq!(
            billing_cycle_bounds(NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(), 15),
            (
                NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
            )
        );
        assert_eq!(
            billing_cycle_bounds(NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(), 15),
            (
                NaiveDate::from_ymd_opt(2025, 12, 15).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 14).unwrap(),
            )
        );
    }

    #[test]
    fn ledger_persists_0600_survives_reopen_and_tracks_today_month_all_time() {
        let dir = tempdir().unwrap();
        let store = ApiUsageStore::open(dir.path()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "api_usage.json must be 0600");
        }

        let prev_month = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let this_month_earlier = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();

        // Previous month: 100 images @ $0.03 = $3.00
        store.record_at(
            ApiUsageEvent::new(
                "gemini",
                "imagen-3.0-generate-002",
                UsageModality::ImageGen,
                TurnTokenUsage::default(),
                0,
                100,
            ),
            prev_month,
            1_795_000_000,
        );
        // Earlier this month: 50 images @ $0.04 = $2.00
        store.record_at(
            ApiUsageEvent::new(
                "gemini",
                "imagen-4.0-generate-001",
                UsageModality::ImageGen,
                TurnTokenUsage::default(),
                0,
                50,
            ),
            this_month_earlier,
            1_796_000_000,
        );
        // Today: 10 images @ $0.04 = $0.40
        store.record_at(
            ApiUsageEvent::new(
                "gemini",
                "imagen-4.0-generate-001",
                UsageModality::ImageGen,
                TurnTokenUsage::default(),
                0,
                10,
            ),
            today,
            1_796_500_000,
        );
        store.set_budget(Some(10.0), Some(1)).unwrap();

        // Reopen from disk to prove durability.
        drop(store);
        let reopened = ApiUsageStore::open(dir.path()).unwrap();
        let summary = reopened.summary_for_date(today);
        assert!(summary.estimated);
        assert_eq!(summary.monthly_budget_usd, Some(10.0));
        assert_eq!(summary.budget_reset_day, 1);
        assert!((summary.today_cost_usd - 0.40).abs() < 1e-6);
        assert!((summary.month_cost_usd - 2.40).abs() < 1e-6);
        assert!((summary.all_time_cost_usd - 5.40).abs() < 1e-6);
        assert!((summary.remaining_budget_usd.unwrap() - 7.60).abs() < 1e-6);
        assert!((summary.budget_used_ratio.unwrap() - 0.24).abs() < 1e-6);
        assert_eq!(summary.models.len(), 1);
        assert_eq!(summary.models[0].model, "imagen-4.0-generate-001");
        assert_eq!(
            summary.format_on_device_line("en"),
            "Est. $2.40 / $10 · $7.60 left"
        );

        // Changing reset_day to 15 dynamically includes Nov 20 ($3.00) in current cycle ($5.40 total).
        reopened.set_budget(Some(10.0), Some(15)).unwrap();
        let mid_summary = reopened.summary_for_date(today);
        assert!((mid_summary.month_cost_usd - 5.40).abs() < 1e-6);
        assert!((mid_summary.remaining_budget_usd.unwrap() - 4.60).abs() < 1e-6);
    }

    #[test]
    fn budget_validation_rejects_invalid_values() {
        assert!(validate_monthly_budget_usd(Some(0.0)).is_err());
        assert!(validate_monthly_budget_usd(Some(0.004)).is_err());
        assert!(validate_monthly_budget_usd(Some(0.0049)).is_err());
        assert_eq!(validate_monthly_budget_usd(Some(0.005)).unwrap(), Some(0.01));
        assert_eq!(validate_monthly_budget_usd(Some(0.01)).unwrap(), Some(0.01));
        assert!(validate_monthly_budget_usd(Some(-1.0)).is_err());
        assert!(validate_monthly_budget_usd(Some(f64::NAN)).is_err());
        assert!(validate_monthly_budget_usd(Some(f64::INFINITY)).is_err());
        assert!(validate_monthly_budget_usd(Some(f64::NEG_INFINITY)).is_err());
        assert!(validate_monthly_budget_usd(Some(100_000.01)).is_err());
        assert!(validate_monthly_budget_usd(Some(100_001.0)).is_err());
        assert_eq!(
            validate_monthly_budget_usd(Some(100_000.0)).unwrap(),
            Some(100_000.0)
        );
        assert_eq!(validate_monthly_budget_usd(Some(10.0)).unwrap(), Some(10.0));
        assert_eq!(validate_monthly_budget_usd(None).unwrap(), None);
        assert!(validate_budget_reset_day(0).is_err());
        assert!(validate_budget_reset_day(29).is_err());
        assert_eq!(validate_budget_reset_day(1).unwrap(), 1);
        assert_eq!(validate_budget_reset_day(28).unwrap(), 28);
    }

    #[test]
    fn absorb_cumulative_prevents_streaming_double_count_and_add_sums_steps() {
        let mut step = TurnTokenUsage::default();
        step.absorb_cumulative(&TurnTokenUsage {
            input_tokens: 1_000,
            output_tokens: 50,
            cached_tokens: 100,
            audio_input_tokens: 400,
            audio_output_tokens: 50,
            text_input_tokens: 600,
            text_output_tokens: 0,
            image_output_tokens: 0,
        });
        step.absorb_cumulative(&TurnTokenUsage {
            input_tokens: 1_000,
            output_tokens: 120,
            cached_tokens: 100,
            audio_input_tokens: 400,
            audio_output_tokens: 120,
            text_input_tokens: 600,
            text_output_tokens: 0,
            image_output_tokens: 0,
        });
        // Final streaming frame omits prompt details (0) while increasing output totals.
        step.absorb_cumulative(&TurnTokenUsage {
            input_tokens: 1_000,
            output_tokens: 200,
            cached_tokens: 100,
            audio_input_tokens: 0,
            audio_output_tokens: 180,
            text_input_tokens: 0,
            text_output_tokens: 20,
            image_output_tokens: 0,
        });
        assert_eq!(step.input_tokens, 1_000);
        assert_eq!(step.output_tokens, 200);
        assert_eq!(step.cached_tokens, 100);
        assert_eq!(step.audio_input_tokens, 400);
        assert_eq!(step.audio_output_tokens, 180);
        assert_eq!(step.text_input_tokens, 600);
        assert_eq!(step.text_output_tokens, 20);

        let mut turn = TurnTokenUsage::default();
        turn.add(&std::mem::take(&mut step));
        assert!(step.is_empty());

        // Second forward pass after a tool response accumulates cleanly into the turn total.
        step.absorb_cumulative(&TurnTokenUsage {
            input_tokens: 1_300,
            output_tokens: 150,
            cached_tokens: 200,
            audio_input_tokens: 400,
            audio_output_tokens: 130,
            text_input_tokens: 900,
            text_output_tokens: 20,
            image_output_tokens: 0,
        });
        turn.add(&std::mem::take(&mut step));
        assert_eq!(turn.input_tokens, 2_300);
        assert_eq!(turn.output_tokens, 350);
        assert_eq!(turn.cached_tokens, 300);
        assert_eq!(turn.audio_output_tokens, 310);
    }

    #[test]
    fn openai_gpt_image_models_avoid_double_charge_and_price_flare() {
        assert_eq!(
            lookup_model_pricing("gpt-image-2.6-flare").model_prefix,
            "gpt-image-2.6-flare"
        );
        let usage_json = json!({
            "input_tokens": 100,
            "output_tokens": 1_000,
            "total_tokens": 1_100
        });

        for model in ["gpt-image-1", "gpt-image-2.6-flare"] {
            // 1. Using from_openai_image_usage (cloud_media.rs path)
            let img_tokens = TurnTokenUsage::from_openai_image_usage(&usage_json).unwrap();
            assert_eq!(img_tokens.image_output_tokens, 1_000);
            assert_eq!(img_tokens.text_output_tokens, 0);
            let evt = ApiUsageEvent::new(
                "openai",
                model,
                UsageModality::ImageGen,
                img_tokens,
                0,
                1,
            );
            // 100 * $5/1M ($0.0005) + 1000 * $40/1M ($0.04) = $0.0405 (NO double-charged +$0.04).
            let cost = estimate_event_cost_usd(&evt);
            assert!(
                (cost - 0.0405).abs() < 1e-6,
                "{model} double-charged: expected 0.0405, got {cost}"
            );

            // 2. Defense-in-depth: even raw from_openai_usage on ImageGen avoids double charge.
            let raw_tokens = TurnTokenUsage::from_openai_usage(&usage_json).unwrap();
            let evt_raw = ApiUsageEvent::new(
                "openai",
                model,
                UsageModality::ImageGen,
                raw_tokens,
                0,
                1,
            );
            let cost_raw = estimate_event_cost_usd(&evt_raw);
            assert!(
                (cost_raw - 0.0405).abs() < 1e-6,
                "{model} raw usage double-charged: expected 0.0405, got {cost_raw}"
            );

            // 3. When no token usage is reported, fall back cleanly to flat per_image_usd ($0.04).
            let evt_flat = ApiUsageEvent::new(
                "openai",
                model,
                UsageModality::ImageGen,
                TurnTokenUsage::default(),
                0,
                1,
            );
            assert!((estimate_event_cost_usd(&evt_flat) - 0.04).abs() < 1e-6);
        }
    }

    #[tokio::test]
    async fn async_record_at_commits_immediately_and_persists_with_set_budget() {
        let dir = tempdir().unwrap();
        let store = ApiUsageStore::open(dir.path()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();

        let cost = store.record_at(
            ApiUsageEvent::new(
                "gemini",
                "imagen-4.0-generate-001",
                UsageModality::ImageGen,
                TurnTokenUsage::default(),
                0,
                25,
            ),
            today,
            1_796_500_000,
        );
        assert!((cost - 1.0).abs() < 1e-6);
        // Committed to in-memory ledger immediately before any flush/await.
        assert!((store.summary_for_date(today).month_cost_usd - 1.0).abs() < 1e-6);

        // Synchronous durable set_budget must survive alongside offloaded record_at writes.
        store.set_budget(Some(15.0), Some(5)).unwrap();
        store.flush_sync().unwrap();

        drop(store);
        let reopened = ApiUsageStore::open(dir.path()).unwrap();
        let summary = reopened.summary_for_date(today);
        assert_eq!(summary.monthly_budget_usd, Some(15.0));
        assert_eq!(summary.budget_reset_day, 5);
        assert!((summary.month_cost_usd - 1.0).abs() < 1e-6);
        assert_eq!(summary.month.image_generations, 25);
    }

    #[test]
    fn gemini_usage_metadata_parses_cached_content_and_cache_tokens_details_and_discounts_cost() {
        // 1. Standard camelCase `cachedContentTokenCount`.
        let camel = serde_json::json!({
            "promptTokenCount": 4_000,
            "cachedContentTokenCount": 3_000,
            "candidatesTokenCount": 100,
            "promptTokensDetails": [
                { "modality": "TEXT", "tokenCount": 3_500 },
                { "modality": "AUDIO", "tokenCount": 500 }
            ],
            "responseTokensDetails": [
                { "modality": "AUDIO", "tokenCount": 100 }
            ]
        });
        let u_camel = TurnTokenUsage::from_gemini_usage_metadata(&camel).unwrap();
        assert_eq!(u_camel.input_tokens, 4_000);
        assert_eq!(u_camel.cached_tokens, 3_000);
        assert_eq!(u_camel.audio_input_tokens, 500);

        // 2. Snake_case `cached_content_token_count`.
        let snake = serde_json::json!({
            "prompt_token_count": 2_000,
            "cached_content_token_count": 1_500,
            "candidates_token_count": 50
        });
        let u_snake = TurnTokenUsage::from_gemini_usage_metadata(&snake).unwrap();
        assert_eq!(u_snake.cached_tokens, 1_500);

        // 3. Fallback to `cacheTokensDetails` / `cache_tokens_details` when top-level count is omitted.
        let details_only = serde_json::json!({
            "promptTokenCount": 4_000,
            "candidatesTokenCount": 100,
            "cacheTokensDetails": [
                { "modality": "TEXT", "tokenCount": 2_200 },
                { "modality": "AUDIO", "tokenCount": 300 }
            ]
        });
        let u_details = TurnTokenUsage::from_gemini_usage_metadata(&details_only).unwrap();
        assert_eq!(u_details.cached_tokens, 2_500);

        // 4. Cached input tokens receive the discounted `cached_input_per_1m` rate vs uncached text.
        let mut uncached = u_camel.clone();
        uncached.cached_tokens = 0;
        let cost_cached = estimate_event_cost_usd(&ApiUsageEvent::new(
            "gemini",
            "gemini-4-live",
            UsageModality::VoiceLive,
            u_camel,
            1,
            0,
        ));
        let cost_uncached = estimate_event_cost_usd(&ApiUsageEvent::new(
            "gemini",
            "gemini-4-live",
            UsageModality::VoiceLive,
            uncached,
            1,
            0,
        ));
        assert!(
            cost_cached < cost_uncached,
            "cached tokens must reduce estimated cost: cached={cost_cached}, uncached={cost_uncached}"
        );
    }

    #[test]
    fn trailing_zero_turn_flush_preserves_turn_count_and_billing_depletion_alert() {
        let dir = tempdir().unwrap();
        let store = ApiUsageStore::open(dir.path()).unwrap();
        let now = Utc::now().timestamp().max(0) as u64;

        // 1. Completed Codex turn records 1 turn and 4.0 audio seconds.
        store.record_turn_event_with_turns(
            "openai_codex",
            "gpt-live-1.2-codex",
            BillingMode::SubscriptionIncluded,
            TurnTokenUsage::default(),
            4.0,
            1,
        );
        // 2. Post-connect billing depletion is recorded right before session teardown.
        store
            .record_provider_billing_depleted("openai_codex", "insufficient_quota", now + 900)
            .unwrap();
        // 3. Trailing session-close flush carries late `session.usage.updated` tokens/audio with
        //    `turns = 0`: it must record the usage WITHOUT incrementing turns to 2 or erasing the alert.
        let trailing = TurnTokenUsage {
            input_tokens: 120,
            output_tokens: 30,
            ..Default::default()
        };
        store.record_turn_event_with_turns(
            "openai_codex",
            "gpt-live-1.2-codex",
            BillingMode::SubscriptionIncluded,
            trailing,
            1.5,
            0,
        );

        let snap = store.summary();
        let codex = snap
            .by_provider
            .get("openai_codex")
            .expect("openai_codex provider bucket present");
        assert_eq!(codex.turns, 1, "trailing flush must not double-count turns");
        assert!((codex.audio_seconds - 5.5).abs() < 1e-6);
        assert_eq!(codex.input_tokens, 120);
        assert!(
            snap.billing_alerts.by_provider.contains_key("openai_codex"),
            "trailing turns=0 flush must not erase a billing depletion alert"
        );

        // 4. A subsequent completed turn (`turns = 1`) DOES clear the depletion alert.
        store.record_turn_event_with_turns(
            "openai_codex",
            "gpt-live-1.2-codex",
            BillingMode::SubscriptionIncluded,
            TurnTokenUsage::default(),
            2.0,
            1,
        );
        let recovered = store.summary();
        let codex_after = recovered.by_provider.get("openai_codex").unwrap();
        assert_eq!(codex_after.turns, 2);
        assert!(
            !recovered.billing_alerts.by_provider.contains_key("openai_codex"),
            "completed turn must clear prior depletion alert"
        );

        // 5. Successful image generation (`turns = 0, image_generations = 1`) also clears
        //    a provider's depletion alert after top-up.
        store
            .record_provider_billing_depleted("gemini", "http_402", now + 900)
            .unwrap();
        assert!(store.summary().billing_alerts.gemini_credits_depleted);
        store.record(ApiUsageEvent::new(
            "gemini",
            "imagen-4.0-generate-001",
            UsageModality::ImageGen,
            TurnTokenUsage::default(),
            0,
            1,
        ));
        assert!(
            !store.summary().billing_alerts.gemini_credits_depleted,
            "successful image generation must clear prior Gemini depletion alert"
        );
    }
}
