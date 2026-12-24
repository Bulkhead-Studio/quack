// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Runtime config construction, Home Assistant credential/adapter discovery, and directory resolution.

use super::*;

pub(super) fn qa_fixtures_enabled() -> bool {
    cfg!(feature = "qa")
        && ["QUACK_QA_FIXTURES", "HOME_COMPANION_QA_FIXTURES"].iter().any(|key| {
            std::env::var(key).is_ok_and(|value| {
                matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            })
        })
}

pub(super) fn resolve_packs_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.packs_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.packs_dir);
    }
    cfg.state_dir().join("packs")
}

pub(super) fn resolve_characters_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.characters_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.characters_dir);
    }
    if let Some(parent) = Path::new(&cfg.character.dir)
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
    {
        return parent.to_path_buf();
    }
    character::repo_characters()
}

/// Discovered smart-home provider stack: one unified [`CompositeHomeAdapter`]
/// plus the live push-stream handles (Keel SSE adapters and optional Home Assistant WS creds),
/// keyed by provider ID so real-time events honor composite ownership.
pub(super) struct DiscoveredHomeStack {
    pub(super) adapter: Arc<dyn HomeAdapter>,
    pub(super) composite: Arc<quack_agent::CompositeHomeAdapter>,
    pub(super) keel_adapters: Vec<(String, Arc<quack_agent::KeelHomeAdapter>)>,
    pub(super) ha_ws: Option<(String, String, quack_agent::home_ha::HaTokenProvider)>,
}

fn read_secret_from_env_or_file(token_env: &str, token_file: &str) -> Result<String, String> {
    let env_name = token_env.trim();
    if !env_name.is_empty()
        && let Ok(val) = std::env::var(env_name)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let file_path = token_file.trim();
    if !file_path.is_empty() {
        match std::fs::read_to_string(file_path) {
            Ok(raw) if !raw.trim().is_empty() => return Ok(raw.trim().to_string()),
            Ok(_) => return Err(format!("token file {file_path:?} is empty")),
            Err(err) => return Err(format!("read token file {file_path:?}: {err}")),
        }
    }
    if !env_name.is_empty() {
        Err(format!("environment variable {env_name} is not set or empty"))
    } else {
        Err("neither token_env nor token_file is configured".into())
    }
}

fn build_ha_provider_adapter(
    cfg: &Config,
    provider: &quack_agent::HomeProviderConfig,
    is_primary_ha: bool,
) -> Result<
    Option<(
        Arc<dyn HomeAdapter>,
        (String, quack_agent::home_ha::HaTokenProvider),
    )>,
    String,
> {
    let disabled_path = cfg.state_dir().join(quack_agent::home_ha::HA_DISABLED_FILE);
    if disabled_path.exists() {
        return Ok(None);
    }
    let provider_url = {
        let u = provider.url.trim();
        if !u.is_empty() {
            u
        } else if is_primary_ha {
            cfg.home_assistant.url.trim()
        } else {
            ""
        }
    };
    let provider_token_file = {
        let f = provider.token_file.trim();
        if !f.is_empty() {
            f
        } else if is_primary_ha {
            cfg.home_assistant.token_file.trim()
        } else {
            ""
        }
    };
    let token_env_name = if !provider.token_env.trim().is_empty() {
        provider.token_env.trim().to_string()
    } else if is_primary_ha {
        "QUACK_HA_TOKEN".to_string()
    } else {
        String::new()
    };

    let auth = Arc::new(crate::ha::auth::Auth::new(
        provider_url,
        Path::new(provider_token_file),
        &cfg.state_dir(),
    ));
    let linked = crate::ha::auth::load(auth.auth_file()).map_err(|err| err.to_string())?;
    // For the primary/legacy HA provider, Companion-linked `ha-auth.json` ALWAYS wins even when
    // the linked address differs from the static config URL (preserving QR/OAuth re-linking).
    // For additional secondary HA providers, only bind `ha-auth.json` when origins match;
    // otherwise authenticate independently from `token_env` / `token_file` ignoring `ha-auth.json`.
    let use_linked = linked.as_ref().is_some_and(|tokens| {
        let lu = tokens.hass_url.trim();
        if lu.is_empty() {
            return false;
        }
        is_primary_ha
            || (!provider_url.is_empty()
                && crate::ha::auth::Auth::matches_origin(lu, provider_url))
    });

    if use_linked {
        let url = linked
            .as_ref()
            .map(|tokens| tokens.hass_url.trim())
            .unwrap_or(provider_url)
            .to_string();
        let expected_origin = url.trim_end_matches('/').to_string();
        let provider_auth = Arc::clone(&auth);
        let provider_origin = expected_origin.clone();
        let provider_disabled = disabled_path.clone();
        let token_provider: quack_agent::home_ha::HaTokenProvider = Arc::new(move || {
            if provider_disabled.exists() {
                return Err("Home Assistant was disconnected".into());
            }
            provider_auth
                .access_token_for_origin(&provider_origin)
                .map_err(|err| err.to_string())
        });
        let refresher_origin = expected_origin;
        let timeout = provider.timeout_secs.map(Duration::from_secs);
        let adapter = HttpHomeAssistantAdapter::with_token_provider_refresher_checked(
            &url,
            Arc::clone(&token_provider),
            Some(Arc::new(move || {
                auth.force_refresh_for_origin(&refresher_origin)
                    .map_err(|err| err.to_string())
            })),
            timeout,
            qa_fixtures_enabled(),
        )?;
        return Ok(Some((Arc::new(adapter), (url, token_provider))));
    }

    let url = provider_url.to_string();
    if url.is_empty() {
        return Ok(None);
    }
    if read_secret_from_env_or_file(&token_env_name, provider_token_file).is_err() {
        return Ok(None);
    }
    let tok_env = token_env_name;
    let tok_file = provider_token_file.to_string();
    let provider_disabled = disabled_path;
    let timeout = provider.timeout_secs.map(Duration::from_secs);
    if is_primary_ha {
        // Primary/legacy HA always re-checks `ha-auth.json` dynamically on every call so an
        // on-device QR link or Companion OAuth link immediately takes over from static env/file
        // credentials (with OAuth token refresh), even if the static token is later revoked.
        let expected_origin = url.trim_end_matches('/').to_string();
        let provider_auth = Arc::clone(&auth);
        let provider_origin = expected_origin.clone();
        let token_provider: quack_agent::home_ha::HaTokenProvider = Arc::new(move || {
            if provider_disabled.exists() {
                return Err("Home Assistant was disconnected".into());
            }
            if provider_auth.is_linked() {
                return provider_auth
                    .access_token_for_origin(&provider_origin)
                    .map_err(|err| err.to_string());
            }
            read_secret_from_env_or_file(&tok_env, &tok_file)
        });
        let refresher_auth = Arc::clone(&auth);
        let refresher_origin = expected_origin;
        let adapter = HttpHomeAssistantAdapter::with_token_provider_refresher_checked(
            &url,
            Arc::clone(&token_provider),
            Some(Arc::new(move || {
                if !refresher_auth.is_linked() {
                    return Err("Home Assistant static token has no refresh token".into());
                }
                refresher_auth
                    .force_refresh_for_origin(&refresher_origin)
                    .map_err(|err| err.to_string())
            })),
            timeout,
            qa_fixtures_enabled(),
        )?;
        return Ok(Some((Arc::new(adapter), (url, token_provider))));
    }
    let token_provider: quack_agent::home_ha::HaTokenProvider = Arc::new(move || {
        if provider_disabled.exists() {
            return Err("Home Assistant was disconnected".into());
        }
        read_secret_from_env_or_file(&tok_env, &tok_file)
    });
    let adapter = HttpHomeAssistantAdapter::with_token_provider_refresher_checked(
        &url,
        Arc::clone(&token_provider),
        None,
        timeout,
        qa_fixtures_enabled(),
    )?;
    Ok(Some((Arc::new(adapter), (url, token_provider))))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HaAuthIdentity {
    Absent,
    Linked(String),
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HomeAuthFingerprint {
    ha_auth: HaAuthIdentity,
    ha_disabled: Option<(u64, u128)>,
    token_files: Vec<(std::path::PathBuf, Option<(u64, u128)>)>,
}

fn file_metadata_stamp(path: &Path) -> Option<(u64, u128)> {
    std::fs::metadata(path).ok().map(|m| {
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        (m.len(), mtime_ns)
    })
}

/// Fingerprint of on-disk Home provider credential state (`ha-auth.json` link identity,
/// `ha-disabled`, and configured provider `token_file` metadata) so the refresh loop
/// detects late QR OAuth links, origin/grant replacements, disconnects, or late Keel token
/// files while staying **stable across routine ~29-minute OAuth access-token refreshes**.
///
/// For `ha-auth.json`, reads the file locally to compute `StoredHaAuth::flock_identity`
/// (SHA-256 of `hass_url`, `client_id`, and grant — ignoring `access_token`/`expires_at` on
/// OAuth records); raw token bytes are never stored or logged.
pub(super) fn home_auth_fingerprint(cfg: &Config) -> HomeAuthFingerprint {
    let ha_auth_path = cfg.state_dir().join(quack_agent::home_ha::HA_AUTH_FILE);
    let ha_auth = match std::fs::read(&ha_auth_path) {
        Ok(bytes) => match serde_json::from_slice::<quack_agent::home_ha::StoredHaAuth>(&bytes) {
            Ok(stored) => HaAuthIdentity::Linked(stored.flock_identity()),
            Err(_) => HaAuthIdentity::Unreadable,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => HaAuthIdentity::Absent,
        Err(_) => HaAuthIdentity::Unreadable,
    };
    let ha_disabled = file_metadata_stamp(
        &cfg.state_dir()
            .join(quack_agent::home_ha::HA_DISABLED_FILE),
    );
    let mut token_paths = Vec::new();
    let legacy_tok = cfg.home_assistant.token_file.trim();
    if !legacy_tok.is_empty() {
        token_paths.push(std::path::PathBuf::from(legacy_tok));
    }
    for provider in cfg.effective_home_providers() {
        let tf = provider.token_file.trim();
        if !tf.is_empty() {
            let pb = std::path::PathBuf::from(tf);
            if !token_paths.contains(&pb) {
                token_paths.push(pb);
            }
        }
    }
    let token_files = token_paths
        .into_iter()
        .map(|path| {
            let stamp = file_metadata_stamp(&path);
            (path, stamp)
        })
        .collect();
    HomeAuthFingerprint {
        ha_auth,
        ha_disabled,
        token_files,
    }
}

pub(super) fn discover_home_stack(cfg: &Config) -> Result<Option<DiscoveredHomeStack>, String> {
    let mut entries = Vec::new();
    let mut keel_adapters = Vec::new();
    let mut ha_ws: Option<(String, String, quack_agent::home_ha::HaTokenProvider)> = None;
    let mut init_errors: Vec<String> = Vec::new();
    let allow_loopback = qa_fixtures_enabled();

    let mut seen_primary_ha = false;

    for provider in cfg.effective_home_providers() {
        let provider_id = provider.effective_id();
        match provider.kind {
            quack_agent::HomeProviderKind::Homekit => {
                // Native HMHomeManager is bridged on Apple platforms via `quack-mobile-ffi`;
                // on Linux appliances skip cleanly and let lower-priority providers (`keel` / `ha`) serve.
                log::debug!(
                    event = "home_provider_skipped",
                    provider_id = provider_id.as_str(),
                    kind = "homekit";
                    "native HomeKit provider unavailable on this platform; falling through"
                );
            }
            quack_agent::HomeProviderKind::Keel => {
                let url = provider.url.trim().to_string();
                if url.is_empty() {
                    continue;
                }
                let token_env = provider.token_env.trim().to_string();
                let token_file = provider.token_file.trim().to_string();
                if let Err(err) = read_secret_from_env_or_file(&token_env, &token_file) {
                    log::warn!(
                        event = "keel_provider_unconfigured",
                        provider_id = provider_id.as_str();
                        "keel provider skipped: {err}"
                    );
                    continue;
                }
                let token_provider: quack_agent::KeelTokenProvider = Arc::new(move || {
                    read_secret_from_env_or_file(&token_env, &token_file)
                });
                let pin = (!provider.tls_pin_sha256.trim().is_empty())
                    .then(|| provider.tls_pin_sha256.trim().to_string());
                let timeout = provider.timeout_secs.map(Duration::from_secs);
                match quack_agent::KeelHomeAdapter::with_token_provider(
                    url,
                    token_provider,
                    pin,
                    timeout,
                    allow_loopback,
                ) {
                    Ok(keel) => {
                        let adapter = Arc::new(keel);
                        keel_adapters.push((provider_id.clone(), Arc::clone(&adapter)));
                        entries.push(quack_agent::HomeProviderEntry {
                            id: provider_id,
                            kind: quack_agent::HomeProviderKind::Keel,
                            priority: provider.priority,
                            adapter,
                        });
                    }
                    Err(err) => {
                        log::warn!(
                            event = "home_provider_init_failed",
                            provider_id = provider_id.as_str(),
                            kind = "keel";
                            "keel provider init failed (continuing with remaining providers): {err}"
                        );
                        init_errors.push(format!("{provider_id}: {err}"));
                    }
                }
            }
            quack_agent::HomeProviderKind::HomeAssistant => {
                let is_primary_ha = !seen_primary_ha;
                seen_primary_ha = true;
                match build_ha_provider_adapter(cfg, &provider, is_primary_ha) {
                    Ok(Some((adapter, (ws_url, ws_tok)))) => {
                        if ha_ws.is_none() {
                            ha_ws = Some((provider_id.clone(), ws_url, ws_tok));
                        }
                        entries.push(quack_agent::HomeProviderEntry {
                            id: provider_id,
                            kind: quack_agent::HomeProviderKind::HomeAssistant,
                            priority: provider.priority,
                            adapter,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!(
                            event = "home_provider_init_failed",
                            provider_id = provider_id.as_str(),
                            kind = "home_assistant";
                            "home_assistant provider init failed (continuing with remaining providers): {err}"
                        );
                        init_errors.push(format!("{provider_id}: {err}"));
                    }
                }
            }
        }
    }

    if entries.is_empty() {
        if !init_errors.is_empty() {
            return Err(format!(
                "all home providers failed to initialize: {}",
                init_errors.join("; ")
            ));
        }
        return Ok(None);
    }
    let composite = Arc::new(quack_agent::CompositeHomeAdapter::new(entries));
    let adapter: Arc<dyn HomeAdapter> = Arc::clone(&composite) as Arc<dyn HomeAdapter>;
    Ok(Some(DiscoveredHomeStack {
        adapter,
        composite,
        keel_adapters,
        ha_ws,
    }))
}

pub(super) fn discover_ha_camera_auth(cfg: &Config) -> Option<quack_agent::cameras::HaCameraAuth> {
    let ha_provider = cfg.enabled_ha_provider()?;
    let disabled_path = cfg.state_dir().join(quack_agent::home_ha::HA_DISABLED_FILE);
    if disabled_path.exists() {
        return None;
    }
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = linked
        .as_ref()
        .map(|tokens| tokens.hass_url.trim())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            let u = ha_provider.url.trim();
            (!u.is_empty()).then_some(u)
        })
        .unwrap_or_else(|| cfg.home_assistant.url.trim());
    if url.is_empty() {
        return None;
    }
    let token_env_name = if ha_provider.token_env.trim().is_empty() {
        "QUACK_HA_TOKEN"
    } else {
        ha_provider.token_env.trim()
    };
    let env_token = if linked.is_none() {
        std::env::var(token_env_name)
            .ok()
            .filter(|token| !token.trim().is_empty())
    } else {
        None
    };
    if !auth.has_token() && env_token.is_none() {
        return None;
    }
    let expected_origin = url.trim_end_matches('/').to_string();
    let provider_auth = Arc::clone(&auth);
    let provider_origin = expected_origin.clone();
    let provider_disabled = disabled_path.clone();
    let refresher_origin = expected_origin;
    Some(quack_agent::cameras::HaCameraAuth {
        base_url: url.to_string(),
        token_provider: Arc::new(move || {
            if provider_disabled.exists() {
                return Err("Home Assistant was disconnected".into());
            }
            if !provider_auth.is_linked()
                && let Some(token) = &env_token
            {
                return Ok(token.clone());
            }
            provider_auth
                .access_token_for_origin(&provider_origin)
                .map_err(|err| err.to_string())
        }),
        token_refresher: Some(Arc::new(move || {
            auth.force_refresh_for_origin(&refresher_origin)
                .map_err(|err| err.to_string())
        })),
    })
}

pub(super) fn discover_ha_weather_credentials(cfg: &Config) -> (Option<String>, Option<String>) {
    let Some(ha_provider) = cfg.enabled_ha_provider() else {
        return (None, None);
    };
    if cfg.state_dir().join(quack_agent::home_ha::HA_DISABLED_FILE).exists() {
        return (None, None);
    }
    let auth = cfg.ha_auth();
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = linked
        .as_ref()
        .map(|tokens| tokens.hass_url.trim().to_string())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            let u = ha_provider.url.trim();
            (!u.is_empty()).then(|| u.to_string())
        })
        .or_else(|| {
            let static_url = cfg.home_assistant.url.trim();
            (!static_url.is_empty()).then(|| static_url.to_string())
        });
    let Some(ha_url) = url else {
        return (None, None);
    };
    let token_env_name = if ha_provider.token_env.trim().is_empty() {
        "QUACK_HA_TOKEN"
    } else {
        ha_provider.token_env.trim()
    };
    let env_token = if linked.is_none() {
        std::env::var(token_env_name)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    } else {
        None
    };
    if !auth.has_token() && env_token.is_none() {
        return (Some(ha_url), None);
    }
    let token = if auth.is_linked() {
        auth.access_token_for_origin(&ha_url).ok()
    } else {
        env_token.or_else(|| auth.access_token_for_origin(&ha_url).ok())
    };
    let ha_token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    (Some(ha_url), ha_token)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
fn sanitize_env_api_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c == '\r' || c == '\n' || c == '\0' || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Use the configured Gemini key source for both image generation and review.
pub(super) fn build_visual_provider(
    state_dir: &Path,
    decisions: Option<Arc<quack_agent::decisions::DecisionSelector>>,
    api_usage: Option<Arc<quack_agent::ApiUsageStore>>,
    key_env: &str,
) -> Result<ChainedVisualProvider, String> {
    Ok(
        ChainedVisualProvider::from_state_dir_with_usage_and_env(state_dir, api_usage, key_env)?
            .with_decisions(decisions),
    )
}

pub(super) fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let api_usage = Arc::new(quack_agent::ApiUsageStore::open(&data_dir)?);
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir.clone());
    rt_cfg.api_usage = Some(Arc::clone(&api_usage));
    rt_cfg.characters_dir = Some(characters_dir.to_path_buf());
    rt_cfg.locale = cfg.quack.locale.to_agent_locale();
    rt_cfg.packs_dir = Some(resolve_packs_dir(cfg));
    rt_cfg.strict_disk_packs = true;
    rt_cfg.cameras_config = cfg.quack.cameras.clone();
    rt_cfg.music_config = cfg.quack.music.clone();
    rt_cfg.weather = cfg.quack.weather.clone();
    let mut web_search = cfg.quack.web_search.clone();
    if !cfg.quack.api_key_env.trim().is_empty()
        && (web_search.api_key_env.trim().is_empty()
            || web_search.api_key_env == quack_agent::WebSearchConfig::default().api_key_env)
    {
        web_search.api_key_env = cfg.quack.api_key_env.clone();
    }
    rt_cfg.web_search = web_search;
    rt_cfg.screensaver_config = cfg.quack.screensaver.clone();
    rt_cfg.screensaver_cache_dir = Some(cfg.state_dir().join("photos-cache"));
    let qa_fixtures_env = qa_fixtures_enabled();
    rt_cfg.screensaver_demo_fixtures = qa_fixtures_env;
    let decisions =
        quack_agent::decisions::DecisionSelector::from_config(&cfg.quack.decisions).map(Arc::new);
    let system2_key_env = if cfg.quack.api_key_env.trim().is_empty() {
        "GEMINI_API_KEY".to_string()
    } else {
        cfg.quack.api_key_env.trim().to_string()
    };
    rt_cfg.set_visual_chain(build_visual_provider(
        &data_dir,
        decisions.clone(),
        Some(Arc::clone(&api_usage)),
        &system2_key_env,
    )?)?;
    rt_cfg.audio_provider = Some(Arc::new(
        ChainedAudioProvider::from_state_dir_with_check(&data_dir, Some(super::recording::check))?
            .with_decisions(decisions.clone()),
    ));
    rt_cfg.decisions = decisions;
    rt_cfg.system2_config = cfg.quack.system2.clone();
    rt_cfg.default_gemini_api_key_env = system2_key_env.clone();
    if rt_cfg.system2_config.enabled
        && rt_cfg.system2_config.sources.is_empty()
        && quack_agent::companion::resolve_provider_api_key(&data_dir, "gemini", &system2_key_env)
            .is_some()
    {
        let model_override = std::env::var("QUACK_SYSTEM2_GEMINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        use quack_agent::system2::{System2Role, System2SourceConfig};
        let base = System2SourceConfig {
            id: "gemini-env-default".into(),
            kind: "gemini".into(),
            model: model_override.clone().unwrap_or_else(|| "gemini-3.5-flash-lite".into()),
            base_url: None,
            api_key_env: Some(system2_key_env),
            roles: vec![System2Role::SoundAuthor, System2Role::Reasoning],
            priority: 100,
            timeout_secs: Some(25),
            enabled: true,
            allow_loopback: false,
            ..Default::default()
        };
        rt_cfg.system2_config.sources.push(System2SourceConfig {
            id: "gemini-canvas".into(),
            model: model_override.unwrap_or_else(|| "gemini-3.8-flash".into()),
            roles: vec![
                System2Role::FastTemplate,
                System2Role::CreativeCanvas,
                System2Role::Repair,
            ],
            ..base.clone()
        });
        rt_cfg.system2_config.sources.push(base);
    }
    rt_cfg.canvas_dir = Some(cfg.state_dir().join("canvas"));
    rt_cfg.archive_dir =
        (!cfg.quack.archive_dir.trim().is_empty()).then(|| PathBuf::from(&cfg.quack.archive_dir));

    if !cfg.quack.ha_allowed_entities.is_empty() {
        rt_cfg.safety.allowed_ha_entities = cfg.quack.ha_allowed_entities.iter().cloned().collect();
    }
    rt_cfg.unit_name = Some(if !cfg.quack.companion_name.trim().is_empty() {
        cfg.quack.companion_name.clone()
    } else {
        "Quack".to_string()
    });
    rt_cfg.room = (!cfg.quack.room.trim().is_empty()).then(|| cfg.quack.room.trim().to_string());
    rt_cfg.allow_loopback_link_http = qa_fixtures_env;

    // Optional read-only iCal Calendar service (hidden cleanly when URL is empty).
    if !cfg.quack.calendar_ics_url.trim().is_empty() {
        let cal = CalendarService::from_feed_url(&cfg.quack.calendar_ics_url, None)?;
        rt_cfg.calendar_service = Some(Arc::new(cal));
    }

    // Native GStreamer YouTube player backend (`native_gstreamer` | `wpe_tv` alias | `cattube` | `mpv_ytdlp`).
    let viewer_backend = match cfg
        .quack
        .youtube_viewer
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "cattube" => YouTubeViewerBackend::CatTube,
        "mpv_ytdlp" => YouTubeViewerBackend::MpvYtDlp,
        _ => YouTubeViewerBackend::NativeGStreamer,
    };
    let device_flow = std::env::var("QUACK_YOUTUBE_CLIENT_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .map(|id| {
            YouTubeDeviceFlowConfig::google_default(
                id,
                std::env::var("QUACK_YOUTUBE_CLIENT_SECRET").ok(),
            )
        });
    let yt = if qa_fixtures_env {
        let provider = Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default());
        YouTubeService::with_backend(provider, viewer_backend, device_flow)?
    } else if let Some(invidious_url) = env_non_empty("QUACK_INVIDIOUS_URL") {
        let provider = Arc::new(quack_agent::youtube::HttpInvidiousProvider::new(
            invidious_url,
            None,
        )?);
        YouTubeService::with_backend(provider, viewer_backend, device_flow)?
    } else {
        let provider = Arc::new(quack_agent::youtube::HttpYouTubeInnertubeProvider::default());
        YouTubeService::with_backend(provider, viewer_backend, device_flow)?
    };
    rt_cfg.youtube_service = Some(Arc::new(yt));
    rt_cfg.music_config.innertube_enabled = true;

    Ok(rt_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_visual_provider_loads_gemini_and_openai_keys_from_ai_auth() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_key = ["sounds", "gemini", "key", "5150"].join("-");
        let openai_key = ["sounds", "openai", "key", "6160"].join("-");
        let auth_json = serde_json::json!({
            "providers": {
                "gemini": {
                    "credential": gemini_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                },
                "openai": {
                    "credential": openai_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                }
            }
        });
        let auth_path = dir.path().join("ai-auth.json");
        std::fs::write(&auth_path, serde_json::to_vec(&auth_json).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let chain = build_visual_provider(dir.path(), None, None, "GEMINI_API_KEY").unwrap();
        let names = chain.provider_names();
        assert!(names.contains(&"wikimedia"));
        assert!(names.contains(&"inaturalist"));
        assert!(names.contains(&"gemini-image"));
        assert!(names.contains(&"openai-images"));
    }

    #[test]
    fn sanitize_env_api_key_rejects_control_characters() {
        assert_eq!(
            sanitize_env_api_key("  valid-key-123  ").as_deref(),
            Some("valid-key-123")
        );
        for bad in [
            "",
            "   ",
            "key\r\nX-Injected: 1",
            "key\nvalue",
            "key\rvalue",
            "key\0",
            "key\x1b[31m",
        ] {
            assert!(
                sanitize_env_api_key(bad).is_none(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn build_runtime_config_enables_zero_config_youtube_when_web_or_non_wpe_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let mut cfg_default = Config::default();
        cfg_default.paths.state_dir = dir.path().join("state-default").display().to_string();
        let rt_default = build_runtime_config(&cfg_default, &chars_dir).unwrap();
        let yt_default = rt_default.youtube_service.unwrap();
        assert!(yt_default.is_configured());
        assert_eq!(
            yt_default.viewer_backend(),
            YouTubeViewerBackend::NativeGStreamer
        );
        assert!(rt_default.music_config.innertube_enabled);

        let mut cfg_web = Config::default();
        cfg_web.paths.state_dir = dir.path().join("state-web").display().to_string();
        cfg_web.web.enabled = true;
        let rt_web = build_runtime_config(&cfg_web, &chars_dir).unwrap();
        assert!(rt_web.youtube_service.unwrap().is_configured());
        assert!(rt_web.music_config.innertube_enabled);

        let mut cfg_mpv = Config::default();
        cfg_mpv.paths.state_dir = dir.path().join("state-mpv").display().to_string();
        cfg_mpv.quack.youtube_viewer = "mpv_ytdlp".into();
        let rt_mpv = build_runtime_config(&cfg_mpv, &chars_dir).unwrap();
        assert!(rt_mpv.youtube_service.unwrap().is_configured());
        assert!(rt_mpv.music_config.innertube_enabled);
    }

    #[test]
    fn build_runtime_config_wires_web_search_inheriting_api_key_env() {
        let dir = tempfile::tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().join("state-ws").display().to_string();
        cfg.quack.api_key_env = "CUSTOM_GEMINI_API_KEY".into();
        let rt_cfg = build_runtime_config(&cfg, &chars_dir).unwrap();
        assert!(rt_cfg.web_search.enabled);
        assert_eq!(rt_cfg.web_search.api_key_env, "CUSTOM_GEMINI_API_KEY");

        let mut cfg_override = Config::default();
        cfg_override.paths.state_dir = dir.path().join("state-ws-ovr").display().to_string();
        cfg_override.quack.api_key_env = "CUSTOM_GEMINI_API_KEY".into();
        cfg_override.quack.web_search.api_key_env = "SEARCH_ONLY_KEY".into();
        let rt_ovr = build_runtime_config(&cfg_override, &chars_dir).unwrap();
        assert_eq!(rt_ovr.web_search.api_key_env, "SEARCH_ONLY_KEY");
    }

    #[test]
    fn build_runtime_config_wires_room_into_live_device_state_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().join("state-office").display().to_string();
        cfg.quack.room = " Office ".into();
        let rt_cfg = build_runtime_config(&cfg, &chars_dir).unwrap();
        assert_eq!(rt_cfg.room.as_deref(), Some("Office"));
        let runtime = quack_agent::tools::QuackRuntime::new(rt_cfg).unwrap();
        let prompt = runtime.prompt_preview_cached(None);
        assert!(
            prompt.contains("# Live Device State\n- room: Office\n"),
            "expected `- room: Office` in prompt:\n{prompt}"
        );

        let mut cfg_empty = Config::default();
        cfg_empty.paths.state_dir = dir.path().join("state-empty").display().to_string();
        cfg_empty.quack.room = "   ".into();
        let rt_cfg_empty = build_runtime_config(&cfg_empty, &chars_dir).unwrap();
        assert!(rt_cfg_empty.room.is_none());
        let runtime_empty = quack_agent::tools::QuackRuntime::new(rt_cfg_empty).unwrap();
        assert!(!runtime_empty.prompt_preview_cached(None).contains("- room:"));
    }

    #[test]
    fn discover_home_stack_honors_linked_ha_url_change_and_isolates_secondary_ha_provider() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        // Companion app linked `https://192.0.2.10:8123` while static config still says `https://ha.example:8123`.
        let linked_tok = ["llat", "linked", "primary", "tok"].join("-");
        let linked_json = serde_json::json!({
            "hass_url": "https://192.0.2.10:8123",
            "client_id": "",
            "access_token": linked_tok,
            "refresh_token": "",
            "expires_at": 0u64,
        });
        let auth_path = state_dir.join(quack_agent::home_ha::HA_AUTH_FILE);
        std::fs::write(&auth_path, serde_json::to_vec(&linked_json).unwrap()).unwrap();

        let secondary_tok = ["llat", "secondary", "garage", "tok"].join("-");
        let secondary_tok_path = dir.path().join("ha2-token");
        std::fs::write(&secondary_tok_path, format!("{secondary_tok}\n")).unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = state_dir.display().to_string();
        cfg.home_assistant.url = "https://ha.example:8123".into();
        cfg.home.providers = vec![
            quack_agent::HomeProviderConfig {
                id: "ha-primary".into(),
                kind: quack_agent::HomeProviderKind::HomeAssistant,
                enabled: true,
                priority: 10,
                url: "https://ha.example:8123".into(),
                ..Default::default()
            },
            quack_agent::HomeProviderConfig {
                id: "ha-secondary".into(),
                kind: quack_agent::HomeProviderKind::HomeAssistant,
                enabled: true,
                priority: 20,
                url: "https://192.0.2.20:8123".into(),
                token_file: secondary_tok_path.display().to_string(),
                ..Default::default()
            },
        ];

        let stack = discover_home_stack(&cfg)
            .expect("discover_home_stack")
            .expect("stack present");
        assert_eq!(stack.composite.providers().len(), 2);
        let (ws_id, ws_url, ws_tok_fn) = stack.ha_ws.expect("primary HA WS creds");
        assert_eq!(ws_id, "ha-primary");
        assert_eq!(
            ws_url, "https://192.0.2.10:8123",
            "primary HA must follow linked ha-auth.json URL even when it differs from config URL"
        );
        assert_eq!(ws_tok_fn().expect("linked token"), linked_tok);

        // Verify the secondary HA provider actually resolves its own static token, NOT ha-auth.json.
        let (_, (sec_url, sec_tok_fn)) =
            build_ha_provider_adapter(&cfg, &cfg.home.providers[1], false)
                .expect("secondary HA build")
                .expect("secondary HA present");
        assert_eq!(sec_url, "https://192.0.2.20:8123");
        assert_eq!(sec_tok_fn().expect("secondary token"), secondary_tok);
    }

    #[test]
    fn ha_qr_link_trace_a_fingerprint_reloads_stack_when_keel_already_active() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let keel_tok_path = dir.path().join("keel.token");
        std::fs::write(&keel_tok_path, format!("{}\n", ["keel", "trace", "a", "tok"].join("-")))
            .unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = state_dir.display().to_string();
        cfg.home.providers = vec![
            quack_agent::HomeProviderConfig {
                id: "keel".into(),
                kind: quack_agent::HomeProviderKind::Keel,
                enabled: true,
                priority: 10,
                url: "https://192.0.2.10:7421".into(),
                tls_pin_sha256: "a".repeat(64),
                token_file: keel_tok_path.display().to_string(),
                ..Default::default()
            },
            quack_agent::HomeProviderConfig {
                id: "ha".into(),
                kind: quack_agent::HomeProviderKind::HomeAssistant,
                enabled: true,
                priority: 20,
                url: "https://192.0.2.20:8123".into(),
                ..Default::default()
            },
        ];

        // Boot with Keel active and HA unlinked: only Keel is in the stack.
        let fp_before = home_auth_fingerprint(&cfg);
        let stack_before = discover_home_stack(&cfg)
            .expect("initial discover")
            .expect("keel present");
        assert_eq!(stack_before.composite.providers().len(), 1);
        assert!(stack_before.ha_ws.is_none());

        // User completes on-device QR link writing ha-auth.json.
        let qr_tok = ["qr", "oauth", "linked", "tok"].join("-");
        let qr_refresh = ["qr", "refresh", "tok"].join("-");
        let linked_json = serde_json::json!({
            "hass_url": "https://192.0.2.20:8123",
            "client_id": "https://quack.example/",
            "access_token": qr_tok,
            "refresh_token": qr_refresh,
            "expires_at": u64::MAX / 2,
        });
        std::fs::write(
            state_dir.join(quack_agent::home_ha::HA_AUTH_FILE),
            serde_json::to_vec(&linked_json).unwrap(),
        )
        .unwrap();

        // Fingerprint change triggers stack rediscovery, adding HA + HA WS alongside Keel.
        let fp_after = home_auth_fingerprint(&cfg);
        assert_ne!(fp_before, fp_after, "QR link must change home_auth_fingerprint");
        let stack_after = discover_home_stack(&cfg)
            .expect("reloaded discover")
            .expect("both providers present");
        assert_eq!(stack_after.composite.providers().len(), 2);
        let (_, ws_url, ws_tok_fn) = stack_after.ha_ws.expect("HA WS now attached");
        assert_eq!(ws_url, "https://192.0.2.20:8123");
        assert_eq!(ws_tok_fn().expect("QR OAuth token"), qr_tok);
    }

    #[test]
    fn ha_qr_link_trace_b_primary_switches_from_static_token_to_linked_oauth() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let static_tok = ["static", "ha", "env", "tok"].join("-");
        let static_tok_path = dir.path().join("ha.token");
        std::fs::write(&static_tok_path, format!("{static_tok}\n")).unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = state_dir.display().to_string();
        cfg.home_assistant.url = "https://192.0.2.30:8123".into();
        cfg.home_assistant.token_file = static_tok_path.display().to_string();

        let providers = cfg.effective_home_providers();
        let (_, (url, tok_fn)) = build_ha_provider_adapter(&cfg, &providers[0], true)
            .expect("build primary HA")
            .expect("primary HA active");
        assert_eq!(url, "https://192.0.2.30:8123");
        assert_eq!(tok_fn().expect("initial static token"), static_tok);

        // User completes QR OAuth link and later revokes/deletes the static token file.
        let qr_tok = ["qr", "oauth", "primary", "tok"].join("-");
        let qr_refresh = ["qr", "refresh", "primary"].join("-");
        let linked_json = serde_json::json!({
            "hass_url": "https://192.0.2.30:8123",
            "client_id": "https://quack.example/",
            "access_token": qr_tok,
            "refresh_token": qr_refresh,
            "expires_at": u64::MAX / 2,
        });
        std::fs::write(
            state_dir.join(quack_agent::home_ha::HA_AUTH_FILE),
            serde_json::to_vec(&linked_json).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&static_tok_path).unwrap();

        // Primary HA token provider immediately switches to linked OAuth without restart.
        assert_eq!(tok_fn().expect("switched QR OAuth token"), qr_tok);
    }

    #[test]
    fn home_auth_fingerprint_stable_across_oauth_refresh_and_changes_on_new_grant_origin_or_disable()
    {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let auth_path = state_dir.join(quack_agent::home_ha::HA_AUTH_FILE);
        let disabled_path = state_dir.join(quack_agent::home_ha::HA_DISABLED_FILE);

        let mut cfg = Config::default();
        cfg.paths.state_dir = state_dir.display().to_string();

        let fp_absent = home_auth_fingerprint(&cfg);
        assert_eq!(fp_absent.ha_auth, HaAuthIdentity::Absent);

        let refresh_a = ["oauth", "grant", "alpha"].join("-");
        let refresh_b = ["oauth", "grant", "beta"].join("-");
        let access_v1 = ["access", "v1"].join("-");
        let access_v2 = ["access", "v2", "longer", "token"].join("-");
        let access_v3 = ["access", "v3"].join("-");
        let oauth_v1 = serde_json::json!({
            "hass_url": "http://192.0.2.40:8123",
            "client_id": "https://quack.example/",
            "access_token": access_v1,
            "refresh_token": refresh_a,
            "expires_at": 1000u64,
        });
        std::fs::write(&auth_path, serde_json::to_vec(&oauth_v1).unwrap()).unwrap();
        let fp_v1 = home_auth_fingerprint(&cfg);
        assert_ne!(fp_v1, fp_absent);

        // Routine ~29-minute OAuth refresh: different access_token (and length), new expires_at,
        // atomic rename (new mtime). Fingerprint MUST stay identical so Home stack is not rebuilt.
        let oauth_v2 = serde_json::json!({
            "hass_url": "http://192.0.2.40:8123",
            "client_id": "https://quack.example/",
            "access_token": access_v2,
            "refresh_token": refresh_a,
            "expires_at": 2800u64,
        });
        let tmp_path = state_dir.join("ha-auth.json.tmp");
        std::fs::write(&tmp_path, serde_json::to_vec(&oauth_v2).unwrap()).unwrap();
        std::fs::rename(&tmp_path, &auth_path).unwrap();
        let fp_v2 = home_auth_fingerprint(&cfg);
        assert_eq!(
            fp_v2, fp_v1,
            "routine OAuth access_token/expires_at refresh must not trigger a Home stack reload"
        );

        // Replacement refresh grant MUST change fingerprint.
        let oauth_new_grant = serde_json::json!({
            "hass_url": "http://192.0.2.40:8123",
            "client_id": "https://quack.example/",
            "access_token": access_v3,
            "refresh_token": refresh_b,
            "expires_at": 4600u64,
        });
        std::fs::write(&auth_path, serde_json::to_vec(&oauth_new_grant).unwrap()).unwrap();
        let fp_new_grant = home_auth_fingerprint(&cfg);
        assert_ne!(fp_new_grant, fp_v1, "new refresh grant must change fingerprint");

        // Origin change MUST change fingerprint.
        let oauth_new_origin = serde_json::json!({
            "hass_url": "http://192.0.2.41:8123",
            "client_id": "https://quack.example/",
            "access_token": access_v3,
            "refresh_token": refresh_b,
            "expires_at": 4600u64,
        });
        std::fs::write(&auth_path, serde_json::to_vec(&oauth_new_origin).unwrap()).unwrap();
        let fp_new_origin = home_auth_fingerprint(&cfg);
        assert_ne!(fp_new_origin, fp_new_grant, "origin change must change fingerprint");

        // Unreadable / corrupt ha-auth.json gets distinct Unreadable marker.
        std::fs::write(&auth_path, b"{not-json").unwrap();
        let fp_corrupt = home_auth_fingerprint(&cfg);
        assert_eq!(fp_corrupt.ha_auth, HaAuthIdentity::Unreadable);
        assert_ne!(fp_corrupt, fp_new_origin);

        // Unlinking returns to Absent.
        std::fs::remove_file(&auth_path).unwrap();
        assert_eq!(home_auth_fingerprint(&cfg), fp_absent);

        // Toggling ha-disabled changes fingerprint in both directions.
        std::fs::write(&disabled_path, b"1").unwrap();
        let fp_disabled = home_auth_fingerprint(&cfg);
        assert_ne!(fp_disabled, fp_absent);
        std::fs::remove_file(&disabled_path).unwrap();
        assert_eq!(home_auth_fingerprint(&cfg), fp_absent);
    }
}
