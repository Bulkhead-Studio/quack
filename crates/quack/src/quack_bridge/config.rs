// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Runtime config construction, Home Assistant credential/adapter discovery, and directory resolution.

use super::*;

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

pub(super) fn discover_home_adapter(cfg: &Config) -> Result<Option<Arc<dyn HomeAdapter>>, String> {
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).map_err(|err| err.to_string())?;
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.as_str())
            .unwrap_or("")
    } else {
        cfg.home_assistant.url.trim()
    };
    if url.is_empty() {
        return Ok(None);
    }
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    if !auth.has_token() && env_token.is_none() {
        return Ok(None);
    }
    let provider_auth = Arc::clone(&auth);
    let adapter = HttpHomeAssistantAdapter::with_token_provider_and_refresher(
        url,
        Arc::new(move || {
            if !provider_auth.is_linked()
                && let Some(token) = &env_token
            {
                return Ok(token.clone());
            }
            provider_auth.access_token().map_err(|err| err.to_string())
        }),
        Some(Arc::new(move || {
            auth.force_refresh().map_err(|err| err.to_string())
        })),
        None,
    )?;
    Ok(Some(Arc::new(adapter)))
}

pub(super) fn discover_ha_camera_auth(cfg: &Config) -> Option<quack_agent::cameras::HaCameraAuth> {
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.as_str())
            .unwrap_or("")
    } else {
        cfg.home_assistant.url.trim()
    };
    if url.is_empty() {
        return None;
    }
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    if !auth.has_token() && env_token.is_none() {
        return None;
    }
    let provider_auth = Arc::clone(&auth);
    Some(quack_agent::cameras::HaCameraAuth {
        base_url: url.to_string(),
        token_provider: Arc::new(move || {
            if !provider_auth.is_linked()
                && let Some(token) = &env_token
            {
                return Ok(token.clone());
            }
            provider_auth.access_token().map_err(|err| err.to_string())
        }),
        token_refresher: Some(Arc::new(move || {
            auth.force_refresh().map_err(|err| err.to_string())
        })),
    })
}

pub(super) fn discover_ha_weather_credentials(cfg: &Config) -> (Option<String>, Option<String>) {
    let auth = cfg.ha_auth();
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.trim().to_string())
            .filter(|u| !u.is_empty())
    } else {
        Some(cfg.home_assistant.url.trim().to_string())
    };
    let Some(ha_url) = url else {
        return (None, None);
    };
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if !auth.has_token() && env_token.is_none() {
        return (Some(ha_url), None);
    }
    let token = if !auth.is_linked() {
        env_token.or_else(|| auth.access_token().ok())
    } else {
        auth.access_token().ok().or(env_token)
    };
    let ha_token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    (Some(ha_url), ha_token)
}

pub(super) fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir);
    rt_cfg.characters_dir = Some(characters_dir.to_path_buf());
    rt_cfg.locale = cfg.quack.locale.to_agent_locale();
    rt_cfg.packs_dir = Some(resolve_packs_dir(cfg));
    rt_cfg.strict_disk_packs = true;
    rt_cfg.cameras_config = cfg.quack.cameras.clone();
    rt_cfg.music_config = cfg.quack.music.clone();
    rt_cfg.weather = cfg.quack.weather.clone();
    rt_cfg.screensaver_config = cfg.quack.screensaver.clone();
    rt_cfg.screensaver_cache_dir = Some(cfg.state_dir().join("photos-cache"));
    let qa_fixtures_env = std::env::var_os("QUACK_QA_FIXTURES").is_some()
        || std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some();
    rt_cfg.screensaver_demo_fixtures = qa_fixtures_env;
    let decisions = quack_agent::decisions::DecisionSelector::from_config(&cfg.quack.decisions)
        .map(Arc::new);
    rt_cfg.visual_provider = Some(Arc::new(
        ChainedVisualProvider::from_env()?.with_decisions(decisions.clone()),
    ));
    rt_cfg.audio_provider = Some(Arc::new(
        ChainedAudioProvider::from_env()?.with_decisions(decisions.clone()),
    ));
    rt_cfg.decisions = decisions;
    rt_cfg.system2_config = cfg.quack.system2.clone();
    if rt_cfg.system2_config.enabled
        && rt_cfg.system2_config.sources.is_empty()
        && std::env::var("GEMINI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    {
        let model = std::env::var("QUACK_SYSTEM2_GEMINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gemini-flash-lite-latest".to_string());
        rt_cfg.system2_config.sources.push(
            quack_agent::system2::System2SourceConfig {
                id: "gemini-env-default".into(),
                kind: "gemini".into(),
                model,
                base_url: None,
                api_key_env: Some("GEMINI_API_KEY".into()),
                roles: vec![
                    quack_agent::system2::System2Role::SoundAuthor,
                    quack_agent::system2::System2Role::FastTemplate,
                    quack_agent::system2::System2Role::CreativeCanvas,
                    quack_agent::system2::System2Role::Repair,
                    quack_agent::system2::System2Role::Reasoning,
                ],
                priority: 100,
                timeout_secs: Some(25),
                enabled: true,
                allow_loopback: false,
            },
        );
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
    rt_cfg.allow_loopback_link_http = cfg!(feature = "qa") || qa_fixtures_env;

    // Optional read-only iCal Calendar service (hidden cleanly when URL is empty).
    if !cfg.quack.calendar_ics_url.trim().is_empty() {
        let cal = CalendarService::from_feed_url(&cfg.quack.calendar_ics_url, None)?;
        rt_cfg.calendar_service = Some(Arc::new(cal));
    }

    // YouTube TV viewer backend (`wpe_tv` | `cattube` | `mpv_ytdlp`).
    let viewer_backend = match cfg
        .quack
        .youtube_viewer
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "cattube" => YouTubeViewerBackend::CatTube,
        "mpv_ytdlp" => YouTubeViewerBackend::MpvYtDlp,
        _ => YouTubeViewerBackend::WpeTv,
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
    let yt = YouTubeService::with_backend(
        Arc::new(FixtureYouTubeProvider::default()),
        viewer_backend,
        device_flow,
    )?;
    rt_cfg.youtube_service = Some(Arc::new(yt));

    Ok(rt_cfg)
}
