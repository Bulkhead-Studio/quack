// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::{RuntimeContext, VoiceRuntimeStatus};
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};

impl RuntimeContext {

    /// Atomically rebuild and hot-reload [`System2Router`] from `<state_dir>/ai-config.json`,
    /// saved credentials in `ai-auth.json`, and the static `quack.toml` System 2 base config.
    pub fn reload_system2_from_disk(&self) -> Result<u64, String> {
        self.sounds_pipeline.reload_visual_config();
        let runtime_ai = crate::ai_config::load_ai_config_readonly(&self.data_dir);
        let effective = runtime_ai.build_effective_system2_config(
            &self.system2_base_config,
            &self.data_dir,
            &self.default_gemini_api_key_env,
        );
        self.system2
            .reload(&effective, Some(&self.data_dir))
            .map_err(|e| e.to_string())
    }

    /// Record the most recently connected live voice backend and clear any active cooldown for it.
    pub fn record_voice_provider_connected(&self, provider: &str, model: &str) {
        if let Ok(mut guard) = self.voice_runtime_status.write() {
            guard.active_provider = Some(provider.to_string());
            guard.active_model = Some(model.to_string());
            guard.cooldowns_until.remove(provider);
        }
        let _ = self.api_usage.clear_provider_billing_depleted(provider);
    }

    /// Record a failover cooldown window for a live voice provider.
    pub fn record_voice_provider_cooldown(&self, provider: &str, cooldown_secs: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Ok(mut guard) = self.voice_runtime_status.write() {
            guard
                .cooldowns_until
                .insert(provider.to_string(), now.saturating_add(cooldown_secs));
        }
    }

    /// Record a failover cooldown caused by provider billing/credit depletion and persist the alert.
    pub fn record_voice_provider_billing_cooldown(
        &self,
        provider: &str,
        reason: &str,
        cooldown_secs: u64,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let until = now.saturating_add(cooldown_secs);
        if let Ok(mut guard) = self.voice_runtime_status.write() {
            guard.cooldowns_until.insert(provider.to_string(), until);
        }
        let _ = self
            .api_usage
            .record_provider_billing_depleted(provider, reason, until);
    }

    /// Snapshot live voice provider telemetry with expired cooldowns pruned.
    pub fn voice_runtime_status(&self) -> VoiceRuntimeStatus {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut snap = self
            .voice_runtime_status
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        snap.cooldowns_until.retain(|_, until| *until > now);
        snap
    }

    /// Wire Companion's UI-dirty + Flock sync callback so maintainer MCP `ai.configure` edits
    /// propagate live to the display, Web Companion, iOS Companion, and linked Flock peers.
    pub fn set_ai_flock_sync_hook(&self, hook: Arc<dyn Fn(bool) + Send + Sync>) {
        if let Ok(mut guard) = self.ai_flock_sync_hook.write() {
            *guard = Some(hook);
        }
    }

    /// Notify runtime subscribers (and Companion/Flock when attached) that AI routing/config changed.
    pub fn notify_ai_config_changed(&self, trigger_flock: bool, summary: Value) {
        self.events.publish(crate::events::QuackEvent::Custom {
            topic: "ai_config_changed".to_string(),
            payload: summary,
        });
        let hook = self
            .ai_flock_sync_hook
            .read()
            .ok()
            .and_then(|g| g.clone());
        if let Some(cb) = hook {
            cb(trigger_flock);
        }
    }

    /// Redacted AI voice, credential-readiness, local-server, and System 2 status shared by
    /// maintainer MCP (`ai.status` / `ai.configure`) and diagnostics. Never returns raw secrets.
    pub fn build_ai_status_value(&self) -> Value {
        let cfg = crate::ai_config::load_ai_config_readonly(&self.data_dir);
        let saved_auth = crate::ai_auth_store::read_ai_auth_readonly(&self.data_dir)
            .unwrap_or_default();
        let settings = self.settings.get();
        let voice_runtime = self.voice_runtime_status();
        let readiness = crate::state::evaluate_voice_readiness(
            &settings,
            &cfg,
            &saved_auth,
            voice_runtime.active_provider.as_deref(),
        );
        let local_key_entry = saved_auth.providers.get("local_server");
        let providers: Vec<Value> = crate::companion::ai_provider_catalog()
            .into_iter()
            .map(|(id, label, env_var)| {
                if let Some(entry) = saved_auth.providers.get(id) {
                    json!({
                        "id": id,
                        "label": label,
                        "configured": true,
                        "source": entry.source,
                        "hint": crate::companion::redact_secret_hint(&entry.credential),
                        "updated_at": entry.updated_at,
                    })
                } else if !env_var.is_empty()
                    && let Ok(env_val) = std::env::var(env_var)
                    && !env_val.trim().is_empty()
                {
                    json!({
                        "id": id,
                        "label": label,
                        "configured": true,
                        "source": "env",
                        "hint": crate::companion::redact_secret_hint(env_val.trim()),
                        "updated_at": Value::Null,
                    })
                } else {
                    json!({
                        "id": id,
                        "label": label,
                        "configured": false,
                        "source": Value::Null,
                        "hint": Value::Null,
                        "updated_at": Value::Null,
                    })
                }
            })
            .collect();
        let mut home_overrides: Vec<String> = settings.home_overrides.iter().cloned().collect();
        home_overrides.sort();
        let system2_active: Vec<Value> = self
            .system2
            .active_providers_summary()
            .into_iter()
            .map(|(id, roles)| json!({ "id": id, "roles": roles }))
            .collect();
        json!({
            "voice_provider": readiness.voice_provider,
            "voice_provider_explicit": readiness.voice_provider_explicit,
            "effective_voice_provider": readiness.effective_voice_provider,
            "following_home_voice": readiness.following_home_voice,
            "home_overrides": home_overrides,
            "voice_ready": readiness.ready,
            "voice_unready_reason": readiness.unready_reason,
            "has_local_realtime": readiness.has_local_realtime,
            "has_local_modular": readiness.has_local_modular,
            "voices": {
                "codex": settings.codex_voice,
                "xai": settings.xai_voice,
                "gemini": cfg.gemini_voice,
            },
            "providers": providers,
            "local_server": {
                "base_url": cfg.local_server.base_url,
                "allow_lan_http": cfg.local_server.allow_lan_http,
                "allow_loopback": cfg.local_server.allow_loopback,
                "allow_tailscale": cfg.local_server.allow_tailscale,
                "has_api_key": local_key_entry.is_some(),
                "api_key_hint": local_key_entry.map(|e| crate::companion::redact_secret_hint(&e.credential)),
            },
            "local_realtime": cfg.local_realtime,
            "local_modular": cfg.local_modular,
            "system2": cfg.system2,
            "system2_active": system2_active,
            "system2_revision": self.system2.config_revision(),
            "voice_runtime": {
                "active_provider": voice_runtime.active_provider,
                "active_model": voice_runtime.active_model,
                "effective_voice_provider": readiness.effective_voice_provider,
                "voice_ready": readiness.ready,
                "voice_unready_reason": readiness.unready_reason,
                "cooldowns_until": voice_runtime.cooldowns_until,
            },
        })
    }
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // ai.status (maintainer-only: MCP / CLI)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "ai.status",
            "Inspect this display's AI voice routing, credential readiness (redacted hints only, never raw keys), room override state, Local AI server/Realtime/Modular endpoints, and System 2 router status.",
            move |_tctx, _args| {
                let c = c.clone();
                async move { Ok(c.build_ai_status_value()) }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // ai.configure (maintainer-only: MCP / CLI)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "ai.configure",
            "Configure this display's voice AI provider, room-level Home AI override, voice selection, Local AI server/Realtime/Modular settings, and System 2 Brain preset/model. Never accepts raw API keys; hot-reloads System 2 and syncs changes across Web/iOS/Flock.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let Some(obj) = args.as_object() else {
                        return Err(tool_err("ai.configure expects a JSON object"));
                    };
                    if obj.contains_key("api_key") || obj.contains_key("api_key_env") {
                        return Err(tool_err(
                            "ai.configure never accepts raw api_key or api_key_env; configure credentials via Companion OAuth/API key endpoints or environment",
                        ));
                    }

                    let voice_provider = match obj.get("voice_provider") {
                        Some(v) if !v.is_null() => {
                            let raw = v.as_str().ok_or_else(|| tool_err("voice_provider must be a string"))?;
                            let parsed = crate::voice_openai_codex::VoiceProviderPreference::parse(raw)
                                .ok_or_else(|| tool_err(format!("unsupported voice_provider: '{raw}'")))?;
                            Some(parsed.as_str().to_string())
                        }
                        _ => None,
                    };
                    let room_override_opt = match obj.get("room_override") {
                        Some(v) if !v.is_null() => Some(
                            v.as_bool()
                                .ok_or_else(|| tool_err("room_override must be a boolean"))?,
                        ),
                        _ => None,
                    };
                    let skip_flock_broadcast = obj
                        .get("skip_flock_broadcast")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let codex_voice = obj
                        .get("codex_voice")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let xai_voice = obj
                        .get("xai_voice")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let gemini_voice = obj
                        .get("gemini_voice")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());

                    let local_server_url = obj
                        .get("local_server_url")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let allow_lan_http = obj.get("allow_lan_http").and_then(Value::as_bool);
                    let allow_loopback = obj.get("allow_loopback").and_then(Value::as_bool);
                    let allow_tailscale = obj.get("allow_tailscale").and_then(Value::as_bool);

                    let local_realtime_enabled =
                        obj.get("local_realtime_enabled").and_then(Value::as_bool);
                    let local_realtime_use_shared_server = obj
                        .get("local_realtime_use_shared_server")
                        .and_then(Value::as_bool);
                    let local_realtime_base_url = obj
                        .get("local_realtime_base_url")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let local_realtime_model = obj
                        .get("local_realtime_model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let local_realtime_voice = obj
                        .get("local_realtime_voice")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    let local_modular_enabled =
                        obj.get("local_modular_enabled").and_then(Value::as_bool);
                    let local_modular_use_shared_server = obj
                        .get("local_modular_use_shared_server")
                        .and_then(Value::as_bool);
                    let local_modular_asr_model = obj
                        .get("local_modular_asr_model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let local_modular_llm_model = obj
                        .get("local_modular_llm_model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let local_modular_tts_model = obj
                        .get("local_modular_tts_model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let local_modular_tts_voice = obj
                        .get("local_modular_tts_voice")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    let system2_preset = match obj.get("system2_preset") {
                        Some(v) if !v.is_null() => {
                            let raw = v
                                .as_str()
                                .ok_or_else(|| tool_err("system2_preset must be a string"))?
                                .trim()
                                .to_ascii_lowercase();
                            let norm = if raw.is_empty() { "auto".to_string() } else { raw };
                            if !crate::ai_config::is_valid_system2_preset(&norm) {
                                return Err(tool_err(format!(
                                    "unsupported system2_preset: '{norm}'"
                                )));
                            }
                            Some(norm)
                        }
                        _ => None,
                    };
                    let system2_model = obj
                        .get("system2_model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    let system2_custom_base_url = obj
                        .get("system2_custom_base_url")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());

                    let modifies_shared_ai_fields = gemini_voice.is_some()
                        || local_server_url.is_some()
                        || allow_lan_http.is_some()
                        || allow_loopback.is_some()
                        || allow_tailscale.is_some()
                        || local_realtime_enabled.is_some()
                        || local_realtime_use_shared_server.is_some()
                        || local_realtime_base_url.is_some()
                        || local_realtime_model.is_some()
                        || local_realtime_voice.is_some()
                        || local_modular_enabled.is_some()
                        || local_modular_use_shared_server.is_some()
                        || local_modular_asr_model.is_some()
                        || local_modular_llm_model.is_some()
                        || local_modular_tts_model.is_some()
                        || local_modular_tts_voice.is_some()
                        || system2_preset.is_some()
                        || system2_model.is_some()
                        || system2_custom_base_url.is_some();

                    let modifies_voice_settings = voice_provider.is_some()
                        || room_override_opt.is_some()
                        || codex_voice.is_some()
                        || xai_voice.is_some();

                    if !modifies_shared_ai_fields && !modifies_voice_settings {
                        return Err(tool_err(
                            "ai.configure requires at least one configuration field to update",
                        ));
                    }

                    let current_settings = c.settings.get();
                    let mut next_overrides = current_settings.home_overrides.clone();
                    let overrides_changed = match room_override_opt {
                        Some(true) => next_overrides.insert("voice_provider".to_string()),
                        Some(false) => next_overrides.remove("voice_provider"),
                        None => false,
                    };
                    let effective_room_override = next_overrides.contains("voice_provider");

                    let enable_realtime_from_mode =
                        voice_provider.as_deref() == Some("local_realtime");
                    let enable_modular_from_mode =
                        voice_provider.as_deref() == Some("local_modular");
                    let needs_shared_ai_write = modifies_shared_ai_fields
                        || (!effective_room_override
                            && (enable_realtime_from_mode || enable_modular_from_mode));

                    // Build & validate candidate RuntimeAiConfig BEFORE mutating settings or disk.
                    let prev_ai = crate::ai_config::load_ai_config_readonly(&c.data_dir);
                    let mut candidate_ai = prev_ai.clone();
                    let apply_ai_mutations = |cfg: &mut crate::ai_config::RuntimeAiConfig| -> Result<(), String> {
                        if let Some(ref url) = local_server_url {
                            cfg.local_server.base_url = url.clone();
                        }
                        if let Some(v) = allow_lan_http {
                            cfg.local_server.allow_lan_http = v;
                        }
                        if let Some(v) = allow_loopback {
                            cfg.local_server.allow_loopback = v;
                        }
                        if let Some(v) = allow_tailscale {
                            cfg.local_server.allow_tailscale = v;
                        }
                        if !cfg.local_server.base_url.is_empty() {
                            crate::system2::validate_provider_url_with_policy(
                                &cfg.local_server.base_url,
                                cfg.local_server.allow_loopback,
                                cfg.local_server.allow_lan_http,
                                cfg.local_server.allow_tailscale,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        if let Some(v) = local_realtime_enabled {
                            cfg.local_realtime.enabled = v;
                        }
                        if let Some(v) = local_realtime_use_shared_server {
                            cfg.local_realtime.use_shared_server = v;
                        }
                        if let Some(ref url) = local_realtime_base_url {
                            cfg.local_realtime.base_url = url.clone();
                        }
                        if let Some(ref m) = local_realtime_model {
                            cfg.local_realtime.model = m.clone();
                        }
                        if let Some(ref v) = local_realtime_voice {
                            cfg.local_realtime.voice =
                                crate::voice_openai_realtime::resolve_local_voice(v);
                        }
                        if !cfg.local_realtime.use_shared_server
                            && !cfg.local_realtime.base_url.trim().is_empty()
                        {
                            let opts = crate::voice_openai_realtime::LocalRealtimeConnectOptions {
                                base_url: cfg.local_realtime.base_url.clone(),
                                allow_lan_http: cfg.local_realtime.allow_lan_http,
                                allow_loopback: cfg.local_realtime.allow_loopback,
                                allow_tailscale: cfg.local_realtime.allow_tailscale,
                                ..Default::default()
                            };
                            crate::voice_openai_realtime::build_local_realtime_ws_url(
                                &opts,
                                &cfg.local_realtime.model,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        if let Some(v) = local_modular_enabled {
                            cfg.local_modular.enabled = v;
                        }
                        if let Some(v) = local_modular_use_shared_server {
                            cfg.local_modular.use_shared_server = v;
                        }
                        if let Some(ref m) = local_modular_asr_model {
                            cfg.local_modular.asr_model = m.clone();
                        }
                        if let Some(ref m) = local_modular_llm_model {
                            cfg.local_modular.llm_model = m.clone();
                        }
                        if let Some(ref m) = local_modular_tts_model {
                            cfg.local_modular.tts_model = m.clone();
                        }
                        if let Some(ref v) = local_modular_tts_voice {
                            cfg.local_modular.tts_voice =
                                crate::voice_openai_realtime::resolve_local_voice(v);
                        }
                        if let Some(ref gv) = gemini_voice {
                            cfg.gemini_voice = gv.clone();
                        }
                        if enable_realtime_from_mode && local_realtime_enabled.is_none() {
                            cfg.local_realtime.enabled = true;
                        }
                        if enable_modular_from_mode && local_modular_enabled.is_none() {
                            cfg.local_modular.enabled = true;
                        }
                        let prev_preset = cfg.system2.preset.trim().to_ascii_lowercase();
                        if let Some(ref preset) = system2_preset {
                            let preset_changed = *preset != prev_preset;
                            cfg.system2.preset = preset.clone();
                            if preset_changed && system2_model.is_none() {
                                cfg.system2.model.clear();
                            }
                        }
                        if let Some(ref model) = system2_model {
                            cfg.system2.model = model.clone();
                        }
                        if let Some(ref url) = system2_custom_base_url {
                            cfg.system2.custom_base_url = url.clone();
                        }
                        if !cfg.system2.custom_base_url.is_empty() {
                            crate::system2::validate_provider_url_with_policy(
                                &cfg.system2.custom_base_url,
                                cfg.system2.allow_loopback,
                                cfg.system2.allow_lan_http,
                                cfg.system2.allow_tailscale,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        crate::ai_config::validate_runtime_ai_config(cfg)?;
                        Ok(())
                    };

                    if needs_shared_ai_write {
                        apply_ai_mutations(&mut candidate_ai).map_err(tool_err)?;
                        if system2_preset.is_some()
                            || system2_model.is_some()
                            || system2_custom_base_url.is_some()
                            || local_server_url.is_some()
                        {
                            let effective_candidate = candidate_ai.build_effective_system2_config(
                                &c.system2_base_config,
                                &c.data_dir,
                                &c.default_gemini_api_key_env,
                            );
                            crate::system2::System2Router::from_config_with_state_dir(
                                &effective_candidate,
                                Some(&c.data_dir),
                            )
                            .map_err(|e| tool_err(e.to_string()))?;
                        }
                    }

                    let unit_id = c.family_link.unit_id();
                    let mut trigger_flock = false;

                    if needs_shared_ai_write {
                        crate::ai_config::update_ai_config(
                            &c.data_dir,
                            Some(&unit_id),
                            |cfg| apply_ai_mutations(cfg),
                        )
                        .map_err(tool_err)?;
                        trigger_flock = true;
                    } else if effective_room_override
                        && (enable_realtime_from_mode || enable_modular_from_mode)
                    {
                        let need_rt = enable_realtime_from_mode && !prev_ai.local_realtime.enabled;
                        let need_md = enable_modular_from_mode && !prev_ai.local_modular.enabled;
                        if need_rt || need_md {
                            crate::ai_config::update_ai_config_local_only(&c.data_dir, |cfg| {
                                if need_rt {
                                    cfg.local_realtime.enabled = true;
                                }
                                if need_md {
                                    cfg.local_modular.enabled = true;
                                }
                                Ok(())
                            })
                            .map_err(tool_err)?;
                        }
                    }

                    if modifies_voice_settings {
                        let patch = crate::state::SettingsPatch {
                            voice_provider: voice_provider.clone(),
                            codex_voice,
                            xai_voice,
                            home_overrides: overrides_changed.then_some(next_overrides),
                            ..Default::default()
                        };
                        c.settings.patch(patch).map_err(tool_err)?;
                        if !effective_room_override {
                            let _ = crate::ai_auth_store::bump_voice_prefs_revision(
                                &c.data_dir,
                                &unit_id,
                            );
                            trigger_flock = true;
                        }
                    }

                    if needs_shared_ai_write {
                        c.reload_system2_from_disk().map_err(tool_err)?;
                    }

                    let status = c.build_ai_status_value();
                    c.notify_ai_config_changed(
                        trigger_flock && !skip_flock_broadcast,
                        json!({
                            "source": "mcp_ai_configure",
                            "voice_provider": status["voice_provider"],
                            "effective_voice_provider": status["effective_voice_provider"],
                            "following_home_voice": status["following_home_voice"],
                            "voice_ready": status["voice_ready"],
                            "system2_revision": status["system2_revision"],
                        }),
                    );
                    Ok(status)
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "voice_provider": {
                    "type": "string",
                    "enum": ["auto", "local_realtime", "local_modular", "openai_codex", "xai_grok", "gemini"],
                    "description": "Voice AI backend preference for this display."
                },
                "room_override": {
                    "type": "boolean",
                    "description": "True to override Home AI on this display only (adds voice_provider to home_overrides without broadcasting); false to follow Home AI."
                },
                "skip_flock_broadcast": {
                    "type": "boolean",
                    "description": "Optional: skip peer Flock broadcast after saving."
                },
                "codex_voice": { "type": "string", "description": "ChatGPT voice ID." },
                "xai_voice": { "type": "string", "description": "xAI Grok voice ID." },
                "gemini_voice": { "type": "string", "description": "Gemini Live voice ID." },
                "local_server_url": { "type": "string", "description": "Shared Local AI Server base URL (validated against SSRF policy)." },
                "allow_lan_http": { "type": "boolean", "description": "Allow plain HTTP to RFC1918 LAN Local AI servers." },
                "allow_loopback": { "type": "boolean", "description": "Allow loopback Local AI server URLs." },
                "allow_tailscale": { "type": "boolean", "description": "Allow Tailscale 100.64.0.0/10 Local AI server URLs." },
                "local_realtime_enabled": { "type": "boolean", "description": "Enable Local Realtime voice." },
                "local_realtime_use_shared_server": { "type": "boolean", "description": "Use shared local_server_url for Local Realtime." },
                "local_realtime_base_url": { "type": "string", "description": "Custom Local Realtime base URL when use_shared_server is false." },
                "local_realtime_model": { "type": "string", "description": "Local Realtime model ID." },
                "local_realtime_voice": { "type": "string", "description": "Local Realtime voice ID." },
                "local_modular_enabled": { "type": "boolean", "description": "Enable Local Modular voice (ASR+LLM+TTS)." },
                "local_modular_use_shared_server": { "type": "boolean", "description": "Use shared local_server_url for Local Modular." },
                "local_modular_asr_model": { "type": "string", "description": "Local Modular ASR model ID." },
                "local_modular_llm_model": { "type": "string", "description": "Local Modular LLM model ID." },
                "local_modular_tts_model": { "type": "string", "description": "Local Modular TTS model ID." },
                "local_modular_tts_voice": { "type": "string", "description": "Local Modular TTS voice ID." },
                "system2_preset": {
                    "type": "string",
                    "enum": ["auto", "local_server", "gemini", "openai", "anthropic", "openrouter", "custom"],
                    "description": "System 2 Brain provider preset."
                },
                "system2_model": { "type": "string", "description": "System 2 Brain model ID (empty uses preset default)." },
                "system2_custom_base_url": { "type": "string", "description": "Custom OpenAI-compatible System 2 base URL." }
            }
        })));
    }

}
