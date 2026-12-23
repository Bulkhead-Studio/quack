// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Resolve the existing media API accounts, independently of voice subscriptions.
//! Reloads replace only credential-backed sources. Operator-selected providers and
//! account cooldowns belong to the chain and survive Companion settings updates.

use super::*;

pub(super) struct VisualConfigSource {
    pub state_dir: std::path::PathBuf,
    pub gemini_key_env: String,
    pub usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
}

fn api_key(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.chars().any(char::is_control)).then(|| value.to_owned())
}

fn key_env(name: &str) -> Option<String> {
    api_key(&std::env::var(name).ok()?)
}

impl VisualConfigSource {
    pub fn load(&self) -> Result<ConfiguredVisuals, String> {
        let store = crate::ai_auth_store::read_ai_auth_readonly(&self.state_dir)
            .map_err(|_| "unable to read configured visual providers")?;
        // ChatGPT sign-in tokens and refresh tokens are not Images API credentials.
        let saved = |name: &str| {
            let entry = store.providers.get(name)?;
            if entry.source.eq_ignore_ascii_case("oauth") || entry.refresh_token.is_some() {
                return None;
            }
            api_key(&entry.credential)
        };
        let gemini = key_env("QUACK_IMAGEN_API_KEY")
            .or_else(|| saved("gemini"))
            .or_else(|| key_env(&self.gemini_key_env));
        let openai = saved("openai").or_else(|| key_env("OPENAI_API_KEY"));
        let pexels = saved("pexels").or_else(|| key_env("PEXELS_API_KEY"));
        let brave = saved("brave")
            .or_else(|| key_env("BRAVE_API_KEY"))
            .or_else(|| key_env("BRAVE_SEARCH_API_KEY"));
        ConfiguredVisuals::new(gemini, openai, pexels, brave, self.usage.clone())
    }
}

type NamedVisual = (&'static str, Arc<dyn VisualProvider>);

#[derive(Default)]
pub(super) struct ConfiguredVisuals {
    pub providers: Vec<NamedVisual>,
    pub critics: Vec<Arc<dyn VisualCritic>>,
    pub pinned_openai: Option<Arc<dyn VisualCritic>>,
    pub requires_critic: bool,
    pub critic_disabled_by_env: bool,
    pub critic_init_failed: bool,
    pub reload_failed: bool,
    pub account_ids: [Option<String>; 4],
}

fn gemini_model(raw: &str) -> &str {
    let model = raw.trim();
    model.strip_prefix("models/").unwrap_or(model)
}

pub(super) fn gemini_image_model(model: &str) -> bool {
    model.starts_with("gemini-") && (model.contains("-image") || model.contains("-nano-banana"))
}

pub(super) fn gemini_entries(
    key: &str,
    primary_model: Option<&str>,
    usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
) -> Result<Vec<NamedVisual>, String> {
    let primary = primary_model
        .map(gemini_model)
        .filter(|model| !model.is_empty())
        .unwrap_or(DEFAULT_GEMINI_IMAGE_MODEL);
    let configured = env_non_empty("QUACK_GEMINI_IMAGE_FALLBACK_MODEL");
    let fallback = configured
        .as_deref()
        .map(gemini_model)
        .unwrap_or(DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL);
    let mut entries: Vec<NamedVisual> = Vec::new();
    for (name, model) in [
        ("gemini-image", primary),
        ("gemini-image-fallback", fallback),
    ] {
        if name == "gemini-image-fallback" && primary.eq_ignore_ascii_case(fallback) {
            continue;
        }
        // The Gemini API retired Imagen :predict. Do not send text-only model IDs to
        // generateContent with image response modalities either.
        if !gemini_image_model(model) {
            log::warn!(event = "visual_model_unsupported", provider = "gemini";
                "Skipping incompatible image model");
            continue;
        }
        let provider = HttpVisualProvider::gemini_generate_image(key, Some(model))?
            .with_api_usage(usage.clone());
        entries.push((name, Arc::new(provider)));
    }
    Ok(entries)
}

impl ConfiguredVisuals {
    pub fn from_env() -> Result<Self, String> {
        Self::new(
            key_env("QUACK_IMAGEN_API_KEY").or_else(|| key_env("GEMINI_API_KEY")),
            key_env("OPENAI_API_KEY"),
            key_env("PEXELS_API_KEY"),
            key_env("BRAVE_API_KEY").or_else(|| key_env("BRAVE_SEARCH_API_KEY")),
            None,
        )
    }

    fn new(
        gemini: Option<String>,
        openai: Option<String>,
        pexels: Option<String>,
        brave: Option<String>,
        usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Self, String> {
        let digest = |key: &String| crate::sounds_pipeline::sha256_hex(key.as_bytes());
        let review_enabled = !env_non_empty("QUACK_VISUAL_CRITIC").is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        let mut routes = Self {
            account_ids: [
                gemini.as_ref().map(digest),
                openai.as_ref().map(digest),
                pexels.as_ref().map(digest),
                brave.as_ref().map(digest),
            ],
            // Disabling a service never substitutes for approving its output.
            requires_critic: gemini.is_some() || openai.is_some(),
            critic_disabled_by_env: !review_enabled,
            critic_init_failed: false,
            reload_failed: false,
            ..Default::default()
        };
        routes.providers.push((
            "wikipedia",
            Arc::new(HttpVisualProvider::wikipedia_default()?),
        ));
        routes.providers.push((
            "openverse-images",
            Arc::new(HttpVisualProvider::openverse_images_default()?),
        ));
        routes.providers.push((
            "wikimedia",
            Arc::new(HttpVisualProvider::wikimedia_default()?),
        ));
        routes.providers.push((
            "inaturalist",
            Arc::new(HttpVisualProvider::inaturalist_default()?),
        ));
        if let Some(key) = pexels {
            routes.providers.push((
                "pexels",
                Arc::new(HttpVisualProvider::pexels_default(key)?),
            ));
        }
        if let Some(key) = brave {
            routes.providers.push((
                "brave-images",
                Arc::new(HttpVisualProvider::brave_images_default(key)?),
            ));
        }
        if let Some(key) = gemini {
            let primary = env_non_empty("QUACK_GEMINI_IMAGE_MODEL")
                .or_else(|| env_non_empty("QUACK_IMAGEN_MODEL"));
            match gemini_entries(&key, primary.as_deref(), usage.clone()) {
                Ok(entries) => routes.providers.extend(entries),
                Err(_) => log::warn!(event = "visual_generation_unconfigured", provider = "gemini";
                    "Invalid Gemini image provider configuration"),
            }
            if review_enabled {
                let model = env_non_empty("QUACK_VISUAL_CRITIC_MODEL");
                match GeminiVisualCritic::new(&key, model.as_deref()) {
                    Ok(critic) => routes
                        .critics
                        .push(Arc::new(critic.with_api_usage(usage.clone()))),
                    Err(_) => {
                        routes.critic_init_failed = true;
                        log::warn!(event = "visual_critic_unconfigured", provider = "gemini";
                            "Invalid Gemini reviewer configuration");
                    }
                }
            }
        }
        if let Some(key) = openai {
            let model = env_non_empty("QUACK_OPENAI_IMAGE_MODEL")
                .unwrap_or_else(|| "gpt-image-2.6-flare".into());
            let compatible = validate_model_segment(&model).is_ok()
                && ((model.starts_with("gpt-image-") && model != "gpt-image-1")
                    || model == "chatgpt-image-latest");
            if compatible {
                let provider = HttpVisualProvider::new(
                    VisualBackend::OpenAiImages {
                        endpoint: "https://api.openai.com/v1/images/generations".into(),
                        api_key: key.clone(),
                        model,
                    },
                    None,
                    None,
                    None,
                )?
                .with_api_usage(usage.clone());
                routes.providers.push(("openai-images", Arc::new(provider)));
                if review_enabled {
                    // Selecting OpenAI explicitly opts into its separate thumbnail
                    // check. Auto still needs a separately configured reviewer.
                    let configured = env_non_empty("QUACK_OPENAI_VISUAL_CRITIC_MODEL");
                    let model = configured.as_deref().unwrap_or("gpt-4.1-mini-2025-04-14");
                    match OpenAiVisualCritic::new(&key, model, usage) {
                        Ok(critic) if configured.is_none() => {
                            routes.pinned_openai = Some(Arc::new(critic))
                        }
                        Ok(critic) => routes.critics.push(Arc::new(critic)),
                        Err(_) => {
                            routes.critic_init_failed = true;
                            log::warn!(event = "visual_critic_unconfigured", provider = "openai-images";
                            "Invalid OpenAI reviewer configuration");
                        }
                    }
                }
            } else {
                log::warn!(event = "visual_model_unsupported", provider = "openai-images";
                    "Skipping incompatible image model");
            }
        }
        if let Some(url) = env_non_empty("QUACK_VISUAL_ENDPOINT") {
            routes
                .providers
                .push(("direct-url", Arc::new(HttpVisualProvider::direct_url(url)?)));
        }
        Ok(routes)
    }
}
