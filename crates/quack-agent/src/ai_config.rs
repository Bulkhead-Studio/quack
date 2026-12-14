// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Runtime AI configuration store (`<state_dir>/ai-config.json`), System 2 hot-reload compiler,
//! and SSRF-guarded live server probe (`GET /health` + `GET /v1/models`).
//!
//! Cleanly separates:
//! - **Local AI Server Profile** (shared base URL + LAN/loopback/Tailscale policy),
//! - **Voice · System 1** (`local_realtime` WS `/v1/realtime`, `local_modular` ASR→LLM→TTS,
//!   or cloud providers), and
//! - **Brain · System 2** (Boards, Creative Canvas, Repair, Sound Packs, History Cleanup,
//!   Deep Reasoning) with per-role overrides and zero-restart `System2Router::reload()`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::family_link::AiAuthFlockRevision;
use crate::system2::{
    System2Config, System2Role, System2SourceConfig, normalize_openai_endpoint,
    provider_ssrf_policy, validate_provider_url_with_policy,
};
use crate::voice::ensure_rustls_crypto_provider;
use crate::voice_modular::{
    DEFAULT_LOCAL_ASR_MODEL, DEFAULT_LOCAL_BRAIN_MODEL, DEFAULT_LOCAL_TTS_MODEL,
};
use crate::voice_openai_realtime::{
    DEFAULT_LOCAL_REALTIME_MODEL, DEFAULT_LOCAL_SILENCE_MS, DEFAULT_LOCAL_UPLINK_BATCH_MS,
    DEFAULT_LOCAL_VOICE, LOCAL_CANONICAL_VOICES,
};

pub const AI_CONFIG_FILE: &str = "ai-config.json";
const AI_CONFIG_LOCK_FILE: &str = "ai-config.lock";
const MAX_AI_CONFIG_BYTES: usize = 256 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBE_BODY_BYTES: usize = 256 * 1024;
const MAX_URL_LEN: usize = 512;
const MAX_LABEL_LEN: usize = 128;

/// Allowed primary presets for [`RuntimeSystem2Config::preset`].
pub const ALLOWED_SYSTEM2_PRESETS: &[&str] = &[
    "auto",
    "local_server",
    "gemini",
    "openai",
    "anthropic",
    "openrouter",
    "custom_openai",
];

/// Returns `true` if `raw` (trimmed, case-insensitive) is a supported System 2 primary preset.
pub fn is_valid_system2_preset(raw: &str) -> bool {
    let norm = raw.trim().to_ascii_lowercase();
    ALLOWED_SYSTEM2_PRESETS.contains(&norm.as_str())
}

/// Returns `true` if `raw` (trimmed, case-insensitive) is empty (inherit default) or a supported
/// System 2 role-override provider.
pub fn is_valid_override_provider(raw: &str) -> bool {
    let norm = raw.trim().to_ascii_lowercase();
    norm.is_empty()
        || matches!(
            norm.as_str(),
            "local_server" | "gemini" | "openai" | "anthropic" | "openrouter" | "custom_openai"
        )
}

/// Normalize a [`System2RoleOverride`], automatically disabling an enabled override whose
/// `provider`, `model`, and `base_url` are all blank.
pub fn sanitize_role_override(ov: &mut System2RoleOverride) {
    ov.provider = ov.provider.trim().to_ascii_lowercase();
    ov.model = ov.model.trim().to_string();
    ov.base_url = ov.base_url.trim().to_string();
    if ov.enabled && ov.provider.is_empty() && ov.model.is_empty() && ov.base_url.is_empty() {
        ov.enabled = false;
    }
}

fn check_bounded_text(label: &str, value: &str, max_len: usize) -> Result<(), String> {
    if value.len() > max_len {
        return Err(format!("{label} exceeds maximum length ({max_len})"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{label} contains control characters"));
    }
    Ok(())
}

/// Validate a [`RuntimeAiConfig`] before persisting or applying a SameHome Flock sync payload.
///
/// Checks:
/// - `revision` validity (valid UUID, non-zero, not > 1h in the future),
/// - empty `api_key_env` on both runtime local voice configs (`api_key_env` is `quack.toml`-only),
/// - SSRF validation on all non-empty URLs,
/// - allowed System 2 presets and role-override providers,
/// - string/control-character and numeric bounds.
pub fn validate_runtime_ai_config(cfg: &RuntimeAiConfig) -> Result<(), String> {
    if let Some(ref rev) = cfg.revision {
        let valid_rev = uuid::Uuid::parse_str(&rev.unit_id).is_ok()
            && rev.timestamp_ms > 0
            && rev.timestamp_ms <= now_epoch_ms().saturating_add(3_600_000);
        if !valid_rev {
            return Err("invalid ai_config revision".into());
        }
    }

    if !cfg.local_realtime.api_key_env.trim().is_empty()
        || !cfg.local_modular.api_key_env.trim().is_empty()
    {
        return Err("api_key_env is not permitted in runtime ai_config".into());
    }

    check_bounded_text("local_server.base_url", &cfg.local_server.base_url, MAX_URL_LEN)?;
    check_bounded_text("local_realtime.base_url", &cfg.local_realtime.base_url, MAX_URL_LEN)?;
    check_bounded_text("local_realtime.model", &cfg.local_realtime.model, MAX_LABEL_LEN)?;
    check_bounded_text("local_realtime.voice", &cfg.local_realtime.voice, MAX_LABEL_LEN)?;
    check_bounded_text("local_modular.asr_base_url", &cfg.local_modular.asr_base_url, MAX_URL_LEN)?;
    check_bounded_text("local_modular.asr_model", &cfg.local_modular.asr_model, MAX_LABEL_LEN)?;
    check_bounded_text("local_modular.llm_base_url", &cfg.local_modular.llm_base_url, MAX_URL_LEN)?;
    check_bounded_text("local_modular.llm_model", &cfg.local_modular.llm_model, MAX_LABEL_LEN)?;
    check_bounded_text("local_modular.tts_base_url", &cfg.local_modular.tts_base_url, MAX_URL_LEN)?;
    check_bounded_text("local_modular.tts_model", &cfg.local_modular.tts_model, MAX_LABEL_LEN)?;
    check_bounded_text("local_modular.tts_voice", &cfg.local_modular.tts_voice, MAX_LABEL_LEN)?;
    check_bounded_text(
        "local_modular.tts_style_mode",
        &cfg.local_modular.tts_style_mode,
        MAX_LABEL_LEN,
    )?;
    check_bounded_text("system2.preset", &cfg.system2.preset, MAX_LABEL_LEN)?;
    check_bounded_text("system2.model", &cfg.system2.model, MAX_LABEL_LEN)?;
    check_bounded_text(
        "system2.custom_base_url",
        &cfg.system2.custom_base_url,
        MAX_URL_LEN,
    )?;
    check_bounded_text("gemini_voice", &cfg.gemini_voice, MAX_LABEL_LEN)?;

    if cfg.local_realtime.silence_duration_ms < 100 || cfg.local_realtime.silence_duration_ms > 5_000
    {
        return Err("local_realtime.silence_duration_ms out of bounds (100..=5000)".into());
    }
    if cfg.local_realtime.uplink_batch_ms < 10 || cfg.local_realtime.uplink_batch_ms > 1_000 {
        return Err("local_realtime.uplink_batch_ms out of bounds (10..=1000)".into());
    }
    if cfg.local_modular.silence_duration_ms < 100 || cfg.local_modular.silence_duration_ms > 5_000 {
        return Err("local_modular.silence_duration_ms out of bounds (100..=5000)".into());
    }

    if !cfg.local_server.base_url.trim().is_empty() {
        validate_provider_url_with_policy(
            &cfg.local_server.base_url,
            cfg.local_server.allow_loopback,
            cfg.local_server.allow_lan_http,
            cfg.local_server.allow_tailscale,
        )
        .map_err(|e| format!("invalid local_server.base_url: {e}"))?;
    }

    if !cfg.local_realtime.base_url.trim().is_empty() {
        let rt_policy = provider_ssrf_policy(
            cfg.local_realtime.allow_loopback,
            cfg.local_realtime.allow_lan_http,
            cfg.local_realtime.allow_tailscale,
        );
        crate::security::validate_ws_or_http_ssrf_url(&cfg.local_realtime.base_url, rt_policy)
            .map_err(|e| format!("invalid local_realtime.base_url: {e}"))?;
    }

    for (name, raw_url) in [
        ("local_modular.asr_base_url", &cfg.local_modular.asr_base_url),
        ("local_modular.llm_base_url", &cfg.local_modular.llm_base_url),
        ("local_modular.tts_base_url", &cfg.local_modular.tts_base_url),
    ] {
        if !raw_url.trim().is_empty() {
            validate_provider_url_with_policy(
                raw_url,
                cfg.local_modular.allow_loopback,
                cfg.local_modular.allow_lan_http,
                cfg.local_modular.allow_tailscale,
            )
            .map_err(|e| format!("invalid {name}: {e}"))?;
        }
    }

    let preset = cfg.system2.preset.trim();
    if !preset.is_empty() && !is_valid_system2_preset(preset) {
        return Err(format!("unsupported system2.preset: '{preset}'"));
    }

    if !cfg.system2.custom_base_url.trim().is_empty() {
        validate_provider_url_with_policy(
            &cfg.system2.custom_base_url,
            cfg.system2.allow_loopback,
            cfg.system2.allow_lan_http,
            cfg.system2.allow_tailscale,
        )
        .map_err(|e| format!("invalid system2.custom_base_url: {e}"))?;
    }

    for (name, ov) in [
        ("system2.boards_override", &cfg.system2.boards_override),
        ("system2.canvas_override", &cfg.system2.canvas_override),
        ("system2.reasoning_override", &cfg.system2.reasoning_override),
    ] {
        check_bounded_text(&format!("{name}.provider"), &ov.provider, MAX_LABEL_LEN)?;
        check_bounded_text(&format!("{name}.model"), &ov.model, MAX_LABEL_LEN)?;
        check_bounded_text(&format!("{name}.base_url"), &ov.base_url, MAX_URL_LEN)?;
        if !is_valid_override_provider(&ov.provider) {
            return Err(format!("unsupported {name}.provider: '{}'", ov.provider));
        }
        if !ov.base_url.trim().is_empty() {
            let effective_ov_provider = if ov.provider.trim().is_empty() {
                cfg.system2.preset.trim()
            } else {
                ov.provider.trim()
            };
            let (allow_loopback, allow_lan_http, allow_tailscale) =
                if effective_ov_provider.eq_ignore_ascii_case("local_server") {
                    (
                        cfg.local_server.allow_loopback,
                        cfg.local_server.allow_lan_http,
                        cfg.local_server.allow_tailscale,
                    )
                } else {
                    (
                        cfg.system2.allow_loopback,
                        cfg.system2.allow_lan_http,
                        cfg.system2.allow_tailscale,
                    )
                };
            validate_provider_url_with_policy(
                &ov.base_url,
                allow_loopback,
                allow_lan_http,
                allow_tailscale,
            )
            .map_err(|e| format!("invalid {name}.base_url: {e}"))?;
        }
    }

    Ok(())
}

fn default_true() -> bool {
    true
}

fn default_realtime_model() -> String {
    DEFAULT_LOCAL_REALTIME_MODEL.to_string()
}

fn default_local_voice() -> String {
    DEFAULT_LOCAL_VOICE.to_string()
}

fn default_asr_model() -> String {
    DEFAULT_LOCAL_ASR_MODEL.to_string()
}

fn default_brain_model() -> String {
    DEFAULT_LOCAL_BRAIN_MODEL.to_string()
}

fn default_tts_model() -> String {
    DEFAULT_LOCAL_TTS_MODEL.to_string()
}

fn default_tts_style_mode() -> String {
    "auto".to_string()
}

fn default_realtime_silence_ms() -> u32 {
    DEFAULT_LOCAL_SILENCE_MS
}

fn default_modular_silence_ms() -> u32 {
    500
}

fn default_uplink_batch_ms() -> u32 {
    DEFAULT_LOCAL_UPLINK_BATCH_MS
}

fn default_system2_preset() -> String {
    "auto".to_string()
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Shared Local / Custom OpenAI-compatible AI server profile (e.g., Jetson AGX Orin on LAN).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalServerProfile {
    pub base_url: String,
    #[serde(default = "default_true")]
    pub allow_lan_http: bool,
    pub allow_loopback: bool,
    #[serde(default = "default_true")]
    pub allow_tailscale: bool,
}

impl Default for LocalServerProfile {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
        }
    }
}

/// Runtime configuration for OpenAI-Standard Realtime WebSocket voice (`WS /v1/realtime`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalRealtimeVoiceConfig {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub use_shared_server: bool,
    pub base_url: String,
    #[serde(default = "default_realtime_model")]
    pub model: String,
    #[serde(default = "default_local_voice")]
    pub voice: String,
    pub api_key_env: String,
    #[serde(default = "default_true")]
    pub allow_lan_http: bool,
    pub allow_loopback: bool,
    #[serde(default = "default_true")]
    pub allow_tailscale: bool,
    #[serde(default = "default_realtime_silence_ms")]
    pub silence_duration_ms: u32,
    #[serde(default = "default_uplink_batch_ms")]
    pub uplink_batch_ms: u32,
}

impl Default for LocalRealtimeVoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            use_shared_server: true,
            base_url: String::new(),
            model: default_realtime_model(),
            voice: default_local_voice(),
            api_key_env: String::new(),
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
            silence_duration_ms: default_realtime_silence_ms(),
            uplink_batch_ms: default_uplink_batch_ms(),
        }
    }
}

/// Runtime configuration for OpenAI-Standard Modular voice (`ASR → LLM → TTS`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalModularVoiceConfig {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub use_shared_server: bool,
    pub asr_base_url: String,
    #[serde(default = "default_asr_model")]
    pub asr_model: String,
    pub llm_base_url: String,
    #[serde(default = "default_brain_model")]
    pub llm_model: String,
    pub tts_base_url: String,
    #[serde(default = "default_tts_model")]
    pub tts_model: String,
    #[serde(default = "default_local_voice")]
    pub tts_voice: String,
    #[serde(default = "default_tts_style_mode")]
    pub tts_style_mode: String,
    pub api_key_env: String,
    #[serde(default = "default_true")]
    pub allow_lan_http: bool,
    pub allow_loopback: bool,
    #[serde(default = "default_true")]
    pub allow_tailscale: bool,
    #[serde(default = "default_modular_silence_ms")]
    pub silence_duration_ms: u32,
}

impl Default for LocalModularVoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            use_shared_server: true,
            asr_base_url: String::new(),
            asr_model: default_asr_model(),
            llm_base_url: String::new(),
            llm_model: default_brain_model(),
            tts_base_url: String::new(),
            tts_model: default_tts_model(),
            tts_voice: default_local_voice(),
            tts_style_mode: default_tts_style_mode(),
            api_key_env: String::new(),
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
            silence_duration_ms: default_modular_silence_ms(),
        }
    }
}

/// Optional per-role-group override for System 2 tasks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct System2RoleOverride {
    pub enabled: bool,
    /// `""` (inherit default) | `"local_server"` | `"gemini"` | `"openai"` | `"anthropic"` | `"openrouter"` | `"custom_openai"`.
    pub provider: String,
    pub model: String,
    pub base_url: String,
}

/// Runtime System 2 (Brain / Deep Tasks) configuration synced across SameHome Flock peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSystem2Config {
    /// `"auto"` | `"local_server"` | `"gemini"` | `"openai"` | `"anthropic"` | `"openrouter"` | `"custom_openai"`.
    #[serde(default = "default_system2_preset")]
    pub preset: String,
    pub model: String,
    pub custom_base_url: String,
    #[serde(default = "default_true")]
    pub allow_lan_http: bool,
    pub allow_loopback: bool,
    #[serde(default = "default_true")]
    pub allow_tailscale: bool,
    /// Boards & History Cleanup (`FastTemplate`).
    pub boards_override: System2RoleOverride,
    /// Creative Canvas & Repair (`CreativeCanvas`, `Repair`).
    pub canvas_override: System2RoleOverride,
    /// Sound Packs & Deep Reasoning (`SoundAuthor`, `Reasoning`, `RigAuthor`, `HomeAutomation`).
    pub reasoning_override: System2RoleOverride,
}

impl Default for RuntimeSystem2Config {
    fn default() -> Self {
        Self {
            preset: default_system2_preset(),
            model: String::new(),
            custom_base_url: String::new(),
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
            boards_override: System2RoleOverride::default(),
            canvas_override: System2RoleOverride::default(),
            reasoning_override: System2RoleOverride::default(),
        }
    }
}

/// Persisted household runtime AI configuration (`<state_dir>/ai-config.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeAiConfig {
    pub local_server: LocalServerProfile,
    pub local_realtime: LocalRealtimeVoiceConfig,
    pub local_modular: LocalModularVoiceConfig,
    pub system2: RuntimeSystem2Config,
    pub gemini_voice: String,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<AiAuthFlockRevision>,
}

impl RuntimeAiConfig {
    /// Effective base URL for `local_realtime` (inherits `local_server.base_url` when shared/empty).
    pub fn effective_realtime_base_url(&self) -> String {
        if self.local_realtime.use_shared_server || self.local_realtime.base_url.trim().is_empty() {
            self.local_server.base_url.trim().to_string()
        } else {
            self.local_realtime.base_url.trim().to_string()
        }
    }

    /// Effective `(asr, llm, tts)` base URLs for `local_modular`.
    pub fn effective_modular_urls(&self) -> (String, String, String) {
        let shared = self.local_server.base_url.trim();
        let pick = |raw: &str| {
            if self.local_modular.use_shared_server || raw.trim().is_empty() {
                shared.to_string()
            } else {
                raw.trim().to_string()
            }
        };
        (
            pick(&self.local_modular.asr_base_url),
            pick(&self.local_modular.llm_base_url),
            pick(&self.local_modular.tts_base_url),
        )
    }

    pub fn effective_realtime_lan_policy(&self) -> (bool, bool, bool) {
        if self.local_realtime.use_shared_server || self.local_realtime.base_url.trim().is_empty() {
            (
                self.local_server.allow_lan_http,
                self.local_server.allow_loopback,
                self.local_server.allow_tailscale,
            )
        } else {
            (
                self.local_realtime.allow_lan_http,
                self.local_realtime.allow_loopback,
                self.local_realtime.allow_tailscale,
            )
        }
    }

    pub fn effective_modular_lan_policy(&self) -> (bool, bool, bool) {
        if self.local_modular.use_shared_server {
            (
                self.local_server.allow_lan_http,
                self.local_server.allow_loopback,
                self.local_server.allow_tailscale,
            )
        } else {
            (
                self.local_modular.allow_lan_http,
                self.local_modular.allow_loopback,
                self.local_modular.allow_tailscale,
            )
        }
    }

    pub fn has_local_realtime(&self) -> bool {
        self.local_realtime.enabled && !self.effective_realtime_base_url().is_empty()
    }

    pub fn has_local_modular(&self) -> bool {
        if !self.local_modular.enabled {
            return false;
        }
        let (a, l, t) = self.effective_modular_urls();
        !a.is_empty() && !l.is_empty() && !t.is_empty()
    }

    /// Compile an effective [`System2Config`] combining runtime Companion preferences, saved
    /// credentials, and static `quack.toml` defaults for zero-restart `System2Router::reload()`.
    pub fn build_effective_system2_config(
        &self,
        toml_base: &System2Config,
        state_dir: &Path,
        default_gemini_env: &str,
    ) -> System2Config {
        if !toml_base.enabled {
            return toml_base.clone();
        }
        let all_roles = vec![
            System2Role::FastTemplate,
            System2Role::CreativeCanvas,
            System2Role::Repair,
            System2Role::SoundAuthor,
            System2Role::Reasoning,
            System2Role::RigAuthor,
            System2Role::HomeAutomation,
        ];
        let mut sources: Vec<System2SourceConfig> = Vec::new();
        let preset = self.system2.preset.trim().to_ascii_lowercase();

        // 1. Per-role-group explicit overrides (highest priority = 5).
        let role_groups: [(&str, &System2RoleOverride, Vec<System2Role>); 3] = [
            (
                "s2-override-boards",
                &self.system2.boards_override,
                vec![System2Role::FastTemplate],
            ),
            (
                "s2-override-canvas",
                &self.system2.canvas_override,
                vec![System2Role::CreativeCanvas, System2Role::Repair],
            ),
            (
                "s2-override-reasoning",
                &self.system2.reasoning_override,
                vec![
                    System2Role::SoundAuthor,
                    System2Role::Reasoning,
                    System2Role::RigAuthor,
                    System2Role::HomeAutomation,
                ],
            ),
        ];
        for (slot_id, ov, roles) in role_groups {
            if !ov.enabled
                || (ov.provider.trim().is_empty()
                    && ov.model.trim().is_empty()
                    && ov.base_url.trim().is_empty())
            {
                continue;
            }
            let prov = if ov.provider.trim().is_empty() {
                preset.as_str()
            } else {
                ov.provider.trim()
            };
            if let Some(src) = self.build_source_for_provider(
                slot_id,
                prov,
                &ov.model,
                &ov.base_url,
                roles,
                5,
                state_dir,
                default_gemini_env,
            ) {
                sources.push(src);
            }
        }

        // 2. Primary System 2 engine from preset (priority = 10).
        if preset != "auto" && !preset.is_empty() {
            if let Some(src) = self.build_source_for_provider(
                &format!("s2-primary-{preset}"),
                &preset,
                &self.system2.model,
                &self.system2.custom_base_url,
                all_roles.clone(),
                10,
                state_dir,
                default_gemini_env,
            ) {
                sources.push(src);
            }
        } else {
            // Auto mode: prefer configured Local Server -> static toml_base -> any connected cloud key!
            if !self.local_server.base_url.trim().is_empty()
                && let Some(src) = self.build_source_for_provider(
                    "local_server",
                    "local_server",
                    &self.system2.model,
                    "",
                    all_roles.clone(),
                    10,
                    state_dir,
                    default_gemini_env,
                )
            {
                sources.push(src);
            }
        }

        // 3. Static `quack.toml` sources kept as lower-priority fallbacks (priority + 50),
        //    skipping sources whose required `api_key_env` is currently unresolvable in both
        //    `ai-auth.json` and the process environment so disconnecting a cloud key never wedges
        //    System 2 hot-reload or leaves a disconnected key live in memory.
        for mut base_src in toml_base.sources.clone() {
            if let Some(ref env_spec) = base_src.api_key_env
                && !env_spec.trim().is_empty()
            {
                let auth_provider_id = match base_src.kind.trim().to_ascii_lowercase().as_str() {
                    "gemini" => "gemini",
                    "anthropic" => "anthropic",
                    "openrouter" => "openrouter",
                    "local_openai" => "local_server",
                    "openai" | "openai_compatible" => {
                        if base_src.id.eq_ignore_ascii_case("local_server")
                            || base_src.id.starts_with("local")
                        {
                            "local_server"
                        } else {
                            "openai"
                        }
                    }
                    _ => "",
                };
                let trimmed_env = env_spec.trim();
                let env_var = trimmed_env
                    .strip_prefix("${")
                    .and_then(|s| s.strip_suffix('}'))
                    .map(str::trim)
                    .unwrap_or(trimmed_env);
                if crate::companion::resolve_provider_api_key(state_dir, auth_provider_id, env_var)
                    .is_none()
                {
                    continue;
                }
            }
            base_src.priority = base_src.priority.saturating_add(50);
            sources.push(base_src);
        }

        // 4. Connected cloud credentials fallback so saving OpenAI / Anthropic / OpenRouter /
        // Gemini API keys in Companion immediately powers System 2 without editing `quack.toml`.
        let auto_fallbacks: [(&str, &str, &str, i32); 4] = [
            ("gemini", default_gemini_env, "gemini-3.8-flash", 100),
            ("openai", "OPENAI_API_KEY", "gpt-6-luna", 110),
            ("anthropic", "ANTHROPIC_API_KEY", "claude-haiku-5-5", 120),
            ("openrouter", "OPENROUTER_API_KEY", "openai/gpt-4o-mini", 130),
        ];
        for (prov, env_name, def_model, prio) in auto_fallbacks {
            let already_present = sources.iter().any(|s| {
                !s.id.starts_with("s2-override-")
                    && (s.kind.eq_ignore_ascii_case(prov)
                        || (prov == "openai" && s.id == "s2-primary-openai"))
            });
            if already_present {
                continue;
            }
            if crate::companion::resolve_provider_api_key(state_dir, prov, env_name).is_some()
                && let Some(src) = self.build_source_for_provider(
                    &format!("auto-{prov}"),
                    prov,
                    def_model,
                    "",
                    all_roles.clone(),
                    prio,
                    state_dir,
                    default_gemini_env,
                )
            {
                sources.push(src);
            }
        }

        System2Config {
            enabled: true,
            max_concurrent_jobs: toml_base.max_concurrent_jobs,
            default_timeout_secs: toml_base.default_timeout_secs,
            sources,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_source_for_provider(
        &self,
        id: &str,
        provider: &str,
        model_override: &str,
        base_url_override: &str,
        roles: Vec<System2Role>,
        priority: i32,
        state_dir: &Path,
        default_gemini_env: &str,
    ) -> Option<System2SourceConfig> {
        let norm_prov = provider.trim().to_ascii_lowercase();
        let pick_model = |fallback: &str| {
            let trimmed = model_override.trim();
            if trimmed.is_empty() {
                fallback.to_string()
            } else {
                trimmed.to_string()
            }
        };
        match norm_prov.as_str() {
            "local_server" | "local" | "local_openai" | "orin" => {
                let url = if !base_url_override.trim().is_empty() {
                    base_url_override.trim().to_string()
                } else {
                    self.local_server.base_url.trim().to_string()
                };
                if url.is_empty() {
                    return None;
                }
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "local_openai".to_string(),
                    model: pick_model(DEFAULT_LOCAL_BRAIN_MODEL),
                    base_url: Some(url),
                    api_key_env: None,
                    roles,
                    priority,
                    timeout_secs: Some(45),
                    enabled: true,
                    allow_loopback: self.local_server.allow_loopback,
                    allow_lan_http: self.local_server.allow_lan_http,
                    allow_tailscale: self.local_server.allow_tailscale,
                })
            }
            "custom_openai" | "openai_compatible" => {
                let url = if !base_url_override.trim().is_empty() {
                    base_url_override.trim().to_string()
                } else {
                    self.system2.custom_base_url.trim().to_string()
                };
                if url.is_empty() {
                    return None;
                }
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "local_openai".to_string(),
                    model: pick_model(DEFAULT_LOCAL_BRAIN_MODEL),
                    base_url: Some(url),
                    api_key_env: None,
                    roles,
                    priority,
                    timeout_secs: Some(45),
                    enabled: true,
                    allow_loopback: self.system2.allow_loopback,
                    allow_lan_http: self.system2.allow_lan_http,
                    allow_tailscale: self.system2.allow_tailscale,
                })
            }
            "gemini" => {
                let env_name = if default_gemini_env.trim().is_empty() {
                    "GEMINI_API_KEY"
                } else {
                    default_gemini_env.trim()
                };
                crate::companion::resolve_provider_api_key(state_dir, "gemini", env_name)?;
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "gemini".to_string(),
                    model: pick_model("gemini-3.8-flash"),
                    base_url: None,
                    api_key_env: Some(env_name.to_string()),
                    roles,
                    priority,
                    timeout_secs: Some(25),
                    enabled: true,
                    ..Default::default()
                })
            }
            "openai" => {
                crate::companion::resolve_provider_api_key(state_dir, "openai", "OPENAI_API_KEY")?;
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "openai".to_string(),
                    model: pick_model("gpt-6-luna"),
                    base_url: None,
                    api_key_env: Some("OPENAI_API_KEY".to_string()),
                    roles,
                    priority,
                    timeout_secs: Some(30),
                    enabled: true,
                    ..Default::default()
                })
            }
            "anthropic" => {
                crate::companion::resolve_provider_api_key(
                    state_dir,
                    "anthropic",
                    "ANTHROPIC_API_KEY",
                )?;
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "anthropic".to_string(),
                    model: pick_model("claude-haiku-5-5"),
                    base_url: None,
                    api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
                    roles,
                    priority,
                    timeout_secs: Some(30),
                    enabled: true,
                    ..Default::default()
                })
            }
            "openrouter" => {
                crate::companion::resolve_provider_api_key(
                    state_dir,
                    "openrouter",
                    "OPENROUTER_API_KEY",
                )?;
                Some(System2SourceConfig {
                    id: id.to_string(),
                    kind: "openrouter".to_string(),
                    model: pick_model("openai/gpt-4o-mini"),
                    base_url: Some("https://openrouter.ai/api/v1".to_string()),
                    api_key_env: Some("OPENROUTER_API_KEY".to_string()),
                    roles,
                    priority,
                    timeout_secs: Some(30),
                    enabled: true,
                    ..Default::default()
                })
            }
            _ => None,
        }
    }
}

pub fn ai_config_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AI_CONFIG_FILE)
}

fn ai_config_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AI_CONFIG_LOCK_FILE)
}

fn in_process_config_lock(state_dir: &Path) -> Arc<StdMutex<()>> {
    static LOCKS: OnceLock<StdMutex<BTreeMap<PathBuf, Arc<StdMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let key = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let mut guard = map.lock().unwrap();
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(StdMutex::new(()))),
    )
}

fn acquire_cross_process_config_lock(state_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create state_dir failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));
    }
    let lock_path = ai_config_lock_path(state_dir);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
    }
    file.lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    Ok(file)
}

fn load_ai_config_unlocked(state_dir: &Path) -> RuntimeAiConfig {
    let path = ai_config_path(state_dir);
    let Ok(Some(bytes)) = crate::backup::read_private_regular_file(&path, MAX_AI_CONFIG_BYTES)
    else {
        return RuntimeAiConfig::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_ai_config_unlocked(state_dir: &Path, cfg: &RuntimeAiConfig) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(cfg)
        .map_err(|e| format!("serialize ai-config.json failed: {e}"))?;
    crate::backup::write_file_atomic_durable(&ai_config_path(state_dir), &json, 0o600)
        .map_err(|e| format!("write ai-config.json failed: {e}"))
}

/// Read `<state_dir>/ai-config.json` cleanly under the cross-process lock, returning defaults if
/// absent or unreadable.
pub fn load_ai_config_readonly(state_dir: &Path) -> RuntimeAiConfig {
    let path = ai_config_path(state_dir);
    if !path.exists() {
        return RuntimeAiConfig::default();
    }
    let in_proc = in_process_config_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_config_lock(state_dir).ok();
    load_ai_config_unlocked(state_dir)
}

/// Atomically persist `<state_dir>/ai-config.json` (`0600` on Unix) under the two-tier lock.
pub fn save_ai_config(state_dir: &Path, cfg: &RuntimeAiConfig) -> Result<(), String> {
    let in_proc = in_process_config_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_config_lock(state_dir)?;
    save_ai_config_unlocked(state_dir, cfg)
}

/// Mutate `<state_dir>/ai-config.json` with monotonic Lamport revision stamping for Flock sync.
pub fn update_ai_config<F>(
    state_dir: &Path,
    unit_id: Option<&str>,
    f: F,
) -> Result<RuntimeAiConfig, String>
where
    F: FnOnce(&mut RuntimeAiConfig) -> Result<(), String>,
{
    let in_proc = in_process_config_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_config_lock(state_dir)?;
    let mut cfg = load_ai_config_unlocked(state_dir);
    f(&mut cfg)?;
    let author = unit_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && uuid::Uuid::parse_str(s).is_ok())
        .map(str::to_string)
        .unwrap_or_else(|| crate::ai_auth_store::resolve_local_unit_id(state_dir));
    let prev_ms = cfg.revision.as_ref().map(|r| r.timestamp_ms).unwrap_or(0);
    cfg.revision = Some(AiAuthFlockRevision {
        timestamp_ms: now_epoch_ms().max(prev_ms.saturating_add(1)),
        unit_id: author,
    });
    cfg.updated_at = now_epoch_secs();
    save_ai_config_unlocked(state_dir, &cfg)?;
    Ok(cfg)
}

/// Mutate `<state_dir>/ai-config.json` locally under the two-tier lock WITHOUT advancing the
/// shared Flock Lamport `revision` (used for room-local voice overrides).
pub fn update_ai_config_local_only<F>(
    state_dir: &Path,
    f: F,
) -> Result<RuntimeAiConfig, String>
where
    F: FnOnce(&mut RuntimeAiConfig) -> Result<(), String>,
{
    let in_proc = in_process_config_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_config_lock(state_dir)?;
    let mut cfg = load_ai_config_unlocked(state_dir);
    f(&mut cfg)?;
    cfg.updated_at = now_epoch_secs();
    save_ai_config_unlocked(state_dir, &cfg)?;
    Ok(cfg)
}

/// Merge an incoming `SameHome` Flock [`RuntimeAiConfig`] using its Lamport revision.
/// Returns `Ok(true)` if the incoming config was strictly newer and persisted.
pub fn merge_flock_ai_config(
    state_dir: &Path,
    incoming: &RuntimeAiConfig,
) -> Result<bool, String> {
    let Some(inc_rev) = incoming.revision.as_ref() else {
        return Ok(false);
    };
    let mut sanitized = incoming.clone();
    sanitized.local_realtime.api_key_env.clear();
    sanitized.local_modular.api_key_env.clear();
    validate_runtime_ai_config(&sanitized)?;
    let in_proc = in_process_config_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_config_lock(state_dir)?;
    let local = load_ai_config_unlocked(state_dir);
    if let Some(cur_rev) = local.revision.as_ref()
        && inc_rev <= cur_rev
    {
        return Ok(false);
    }
    save_ai_config_unlocked(state_dir, &sanitized)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Live Server Discovery Probe (`GET /health` + `GET /v1/models`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiServerCapabilities {
    pub chat: bool,
    pub realtime: bool,
    pub asr: bool,
    pub tts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredAiModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecommendedAiModels {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiServerProbeResult {
    pub ok: bool,
    pub base_url: String,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_status: Option<String>,
    pub capabilities: AiServerCapabilities,
    pub models: Vec<DiscoveredAiModel>,
    pub voices: Vec<String>,
    pub languages: Vec<String>,
    pub recommended: RecommendedAiModels,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tj_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_mhz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

async fn read_bounded_json(mut resp: reqwest::Response) -> Result<Value, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read error: {e}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_PROBE_BODY_BYTES {
            return Err("probe response exceeded 256 KiB cap".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid json: {e}"))
}

/// Probe a local or custom OpenAI-compatible AI server (`GET /health` + `GET /v1/models`)
/// under strict SSRF, no-redirect, and 5-second timeout guards.
pub async fn probe_ai_server(
    raw_base_url: &str,
    api_key: Option<&str>,
    allow_lan_http: bool,
    allow_loopback: bool,
    allow_tailscale: bool,
) -> Result<AiServerProbeResult, String> {
    ensure_rustls_crypto_provider();
    let policy = provider_ssrf_policy(allow_loopback, allow_lan_http, allow_tailscale);
    let (parsed_base, resolved_addrs) =
        crate::security::resolve_and_validate_ssrf_url(raw_base_url, policy)
            .await
            .map_err(|e| e.to_string())?;

    let mut client_builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_TIMEOUT);
    if let Some(host) = parsed_base.host_str()
        && crate::security::parse_url_host_ip(host).is_none()
    {
        client_builder = client_builder.resolve_to_addrs(host, &resolved_addrs);
    }
    let client = client_builder
        .build()
        .map_err(|e| format!("probe http client failed: {e}"))?;

    let trimmed = parsed_base.as_str().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let health_url = format!("{root}/health");
    let models_url = normalize_openai_endpoint(&parsed_base, "models");

    let mut auth_headers = HeaderMap::new();
    if let Some(k) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        let mut hv = HeaderValue::from_str(&format!("Bearer {k}"))
            .map_err(|_| "invalid API key header".to_string())?;
        hv.set_sensitive(true);
        auth_headers.insert(AUTHORIZATION, hv);
    }

    let started = Instant::now();
    let (health_res, models_res) = tokio::join!(
        client.get(&health_url).send(),
        client.get(&models_url).headers(auth_headers).send(),
    );
    let latency_ms = started.elapsed().as_millis() as u64;

    let mut capabilities = AiServerCapabilities::default();
    let mut health_status: Option<String> = None;
    let mut voices: Vec<String> = Vec::new();
    let mut languages: Vec<String> = Vec::new();
    let mut recommended = RecommendedAiModels::default();
    let mut tj_c: Option<f64> = None;
    let mut gpu_mhz: Option<f64> = None;
    let mut health_ok = false;

    if let Ok(resp) = health_res
        && resp.status().is_success()
        && let Ok(val) = read_bounded_json(resp).await
    {
        health_ok = true;
        health_status = val
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some("ok".to_string()));
        if let Some(caps) = val.get("capabilities") {
            capabilities.chat |= caps.get("chat").and_then(Value::as_bool).unwrap_or(false);
            capabilities.realtime |= caps
                .get("realtime")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            capabilities.asr |= caps.get("asr").and_then(Value::as_bool).unwrap_or(false);
            capabilities.tts |= caps.get("tts").and_then(Value::as_bool).unwrap_or(false);
        }
        if let Some(m) = val.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            recommended.chat = Some(m.to_string());
        }
        if let Some(voice) = val.get("voice") {
            if let Some(m) = voice.get("realtime_model").and_then(Value::as_str) {
                recommended.realtime = Some(m.to_string());
            }
            if let Some(m) = voice.get("asr_model").and_then(Value::as_str) {
                recommended.asr = Some(m.to_string());
            }
            if let Some(m) = voice.get("tts_model").and_then(Value::as_str) {
                recommended.tts = Some(m.to_string());
            }
            if let Some(vs) = voice.get("voices").and_then(Value::as_array) {
                voices = vs
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
            }
            if let Some(ls) = voice.get("languages").and_then(Value::as_array) {
                languages = ls
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
            }
        }
        tj_c = val.get("tj_c").and_then(Value::as_f64);
        gpu_mhz = val.get("gpu_mhz").and_then(Value::as_f64);
    }

    let mut models: Vec<DiscoveredAiModel> = Vec::new();
    let mut models_err: Option<String> = None;
    let mut models_ok = false;

    match models_res {
        Ok(resp) if resp.status().is_success() => match read_bounded_json(resp).await {
            Ok(val) => {
                models_ok = true;
                if let Some(arr) = val.get("data").and_then(Value::as_array) {
                    for item in arr {
                        let Some(id) = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let role = item
                            .pointer("/meta/role")
                            .or_else(|| item.get("role"))
                            .and_then(Value::as_str)
                            .map(|r| r.trim().to_ascii_lowercase());
                        match role.as_deref() {
                            Some("chat") => {
                                capabilities.chat = true;
                                if recommended.chat.is_none() {
                                    recommended.chat = Some(id.to_string());
                                }
                            }
                            Some("realtime") => {
                                capabilities.realtime = true;
                                if recommended.realtime.is_none() {
                                    recommended.realtime = Some(id.to_string());
                                }
                            }
                            Some("asr") => {
                                capabilities.asr = true;
                                if recommended.asr.is_none() {
                                    recommended.asr = Some(id.to_string());
                                }
                            }
                            Some("tts") => {
                                capabilities.tts = true;
                                if recommended.tts.is_none() {
                                    recommended.tts = Some(id.to_string());
                                }
                            }
                            _ => {}
                        }
                        models.push(DiscoveredAiModel {
                            id: id.to_string(),
                            role,
                        });
                    }
                }
                if !models.is_empty() && !capabilities.chat && !capabilities.realtime {
                    capabilities.chat = true;
                    if recommended.chat.is_none() {
                        recommended.chat = Some(models[0].id.clone());
                    }
                }
            }
            Err(e) => {
                models_err = Some(format!("/v1/models parse error: {e}"));
            }
        },
        Ok(resp) => {
            let status = resp.status();
            models_err = Some(if matches!(status.as_u16(), 401 | 403) {
                format!("HTTP {status} — API key required or refused on /v1/models")
            } else {
                format!("/v1/models returned HTTP {status}")
            });
        }
        Err(e) => {
            models_err = Some(format!("connection failed: {e}"));
        }
    }

    if voices.is_empty() && (capabilities.realtime || capabilities.tts) {
        voices = LOCAL_CANONICAL_VOICES
            .iter()
            .map(|v| (*v).to_string())
            .collect();
    }

    let ok = models_ok || (health_ok && models_err.is_none());
    let error = if ok { None } else { models_err };

    Ok(AiServerProbeResult {
        ok,
        base_url: root.to_string(),
        latency_ms,
        health_status,
        capabilities,
        models,
        voices,
        languages,
        recommended,
        tj_c,
        gpu_mhz,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn runtime_ai_config_persistence_and_flock_merge() {
        let dir = tempfile::tempdir().unwrap();
        let unit_office = uuid::Uuid::new_v4().to_string();
        let unit_kitchen = uuid::Uuid::new_v4().to_string();
        let updated = update_ai_config(dir.path(), Some(&unit_office), |cfg| {
            cfg.local_server.base_url = "http://127.0.0.1:8080".into();
            cfg.local_server.allow_loopback = true;
            cfg.local_realtime.enabled = true;
            cfg.system2.preset = "local_server".into();
            Ok(())
        })
        .unwrap();
        assert!(updated.has_local_realtime());
        assert!(updated.revision.as_ref().unwrap().timestamp_ms > 0);

        let loaded = load_ai_config_readonly(dir.path());
        assert_eq!(loaded, updated);

        // Stale merge is ignored; strictly newer merge wins.
        let mut stale = loaded.clone();
        stale.local_realtime.voice = "ryan".into();
        assert!(!merge_flock_ai_config(dir.path(), &stale).unwrap());

        let mut newer = loaded.clone();
        newer.local_realtime.voice = "vivian".into();
        newer.revision = Some(AiAuthFlockRevision {
            timestamp_ms: updated.revision.as_ref().unwrap().timestamp_ms + 100,
            unit_id: unit_kitchen,
        });
        assert!(merge_flock_ai_config(dir.path(), &newer).unwrap());
        assert_eq!(load_ai_config_readonly(dir.path()).local_realtime.voice, "vivian");
    }

    #[test]
    fn effective_system2_config_maps_local_server_and_role_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = RuntimeAiConfig::default();
        cfg.local_server.base_url = "http://127.0.0.1:8080".into();
        cfg.local_server.allow_loopback = true;
        cfg.system2.preset = "local_server".into();
        cfg.system2.model = "qwen4-35b-a3b".into();
        cfg.system2.boards_override = System2RoleOverride {
            enabled: true,
            provider: "local_server".into(),
            model: "qwen4-fast".into(),
            base_url: String::new(),
        };

        let s2 = cfg.build_effective_system2_config(
            &System2Config::default(),
            dir.path(),
            "GEMINI_API_KEY",
        );
        assert_eq!(s2.sources.len(), 2);
        assert_eq!(s2.sources[0].id, "s2-override-boards");
        assert_eq!(s2.sources[0].model, "qwen4-fast");
        assert_eq!(s2.sources[0].priority, 5);
        assert_eq!(s2.sources[1].id, "s2-primary-local_server");
        assert_eq!(s2.sources[1].model, "qwen4-35b-a3b");
        assert_eq!(s2.sources[1].priority, 10);
    }

    #[tokio::test]
    async fn probe_ai_server_discovers_orin_health_and_models() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path == "/health" {
                    json!({
                        "status": "ok",
                        "model": "qwen4-35b-a3b",
                        "capabilities": {"chat": true, "realtime": true, "asr": true, "tts": true},
                        "voice": {
                            "realtime_model": "orin-voice-trilingual",
                            "asr_model": "whisper-large-v3-turbo-trilingual",
                            "tts_model": "qwen3-tts-trilingual",
                            "voices": ["serena", "ryan", "aiden", "vivian"],
                            "languages": ["en", "he", "ru"]
                        },
                        "tj_c": 48.9,
                        "gpu_mhz": 1300.5
                    })
                    .to_string()
                } else {
                    assert_eq!(path, "/v1/models");
                    json!({
                        "object": "list",
                        "data": [
                            {"id": "qwen4-35b-a3b", "meta": {"role": "chat"}},
                            {"id": "orin-voice-trilingual", "meta": {"role": "realtime"}},
                            {"id": "whisper-large-v3-turbo-trilingual", "meta": {"role": "asr"}},
                            {"id": "qwen3-tts-trilingual", "meta": {"role": "tts"}}
                        ]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let result = probe_ai_server(&format!("http://{addr}"), Some("test-tok"), true, true, true)
            .await
            .unwrap();
        assert!(result.ok);
        assert!(result.capabilities.realtime && result.capabilities.chat && result.capabilities.asr && result.capabilities.tts);
        assert_eq!(result.models.len(), 4);
        assert_eq!(result.recommended.realtime.as_deref(), Some("orin-voice-trilingual"));
        assert_eq!(result.recommended.chat.as_deref(), Some("qwen4-35b-a3b"));
        assert_eq!(result.voices, vec!["serena", "ryan", "aiden", "vivian"]);
        assert_eq!(result.tj_c, Some(48.9));
        srv.await.unwrap();
    }
}
