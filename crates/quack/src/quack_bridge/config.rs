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

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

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

/// Build the production visual provider chain, resolving Gemini and OpenAI keys from
/// `<state_dir>/ai-auth.json` (Phone Companion) with process environment fallback.
pub(super) fn build_visual_provider(
    state_dir: &Path,
    decisions: Option<Arc<quack_agent::decisions::DecisionSelector>>,
) -> Result<ChainedVisualProvider, String> {
    use quack_agent::cloud_media::{HttpVisualProvider, VisualBackend};
    use quack_agent::sounds_pipeline::VisualProvider;

    let mut chain: Vec<(String, Arc<dyn VisualProvider>)> = Vec::new();
    chain.push((
        "wikimedia".to_string(),
        Arc::new(HttpVisualProvider::wikimedia_default()?),
    ));
    chain.push((
        "inaturalist".to_string(),
        Arc::new(HttpVisualProvider::inaturalist_default()?),
    ));
    if let Some(key) = std::env::var("QUACK_IMAGEN_API_KEY")
        .ok()
        .and_then(|v| sanitize_env_api_key(&v))
        .or_else(|| {
            quack_agent::companion::resolve_provider_api_key(state_dir, "gemini", "GEMINI_API_KEY")
        })
    {
        let model = env_non_empty("QUACK_GEMINI_IMAGE_MODEL")
            .or_else(|| env_non_empty("QUACK_IMAGEN_MODEL"));
        chain.push((
            "gemini-image".to_string(),
            Arc::new(HttpVisualProvider::gemini_generate_image(
                key,
                model.as_deref(),
            )?),
        ));
    }
    if let Some(key) =
        quack_agent::companion::resolve_provider_api_key(state_dir, "openai", "OPENAI_API_KEY")
    {
        let model = env_non_empty("QUACK_OPENAI_IMAGE_MODEL")
            .unwrap_or_else(|| "gpt-image-2.6-flare".to_string());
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
    Ok(ChainedVisualProvider::new(chain).with_decisions(decisions))
}

pub(super) fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir.clone());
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
    let decisions = quack_agent::decisions::DecisionSelector::from_config(&cfg.quack.decisions)
        .map(Arc::new);
    rt_cfg.visual_provider = Some(Arc::new(build_visual_provider(
        &data_dir,
        decisions.clone(),
    )?));
    rt_cfg.audio_provider = Some(Arc::new(
        ChainedAudioProvider::from_state_dir(&data_dir)?.with_decisions(decisions.clone()),
    ));
    rt_cfg.decisions = decisions;
    rt_cfg.system2_config = cfg.quack.system2.clone();
    let system2_key_env = if cfg.quack.api_key_env.trim().is_empty() {
        "GEMINI_API_KEY".to_string()
    } else {
        cfg.quack.api_key_env.trim().to_string()
    };
    if rt_cfg.system2_config.enabled
        && rt_cfg.system2_config.sources.is_empty()
        && quack_agent::companion::resolve_provider_api_key(&data_dir, "gemini", &system2_key_env)
            .is_some()
    {
        let model = std::env::var("QUACK_SYSTEM2_GEMINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gemini-3.5-flash-lite".to_string());
        rt_cfg.system2_config.sources.push(
            quack_agent::system2::System2SourceConfig {
                id: "gemini-env-default".into(),
                kind: "gemini".into(),
                model,
                base_url: None,
                api_key_env: Some(system2_key_env),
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

        let chain = build_visual_provider(dir.path(), None).unwrap();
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
}
