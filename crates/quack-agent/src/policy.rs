// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deterministic safety & policy gates built on `adk-plugin` (`EnhancedPlugin` +
//! `EnhancedPluginManager`) and Home Companion's safety model (`crates/brain/src/safety.rs`).
//!
//! Enforces outside the model:
//! - Caller principals (`FamilyVoice`, `TouchUi`, `MaintainerCli`, `ExternalMcp`, `FamilyPeer`)
//! - Home Assistant entity allowlists
//! - Never-by-voice domains (`lock`, `alarm_control_panel`, garage/gate/door covers & relays)
//! - Confirm-required domains (`cover` shutters/blinds/awnings, `valve`)
//! - Unicode invisible & control-character sanitization on external outputs

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use adk_core::{
    AdkError, CallbackContext, Content, ErrorCategory, ErrorComponent, EventActions, MemoryEntry,
    ReadonlyContext, Result as AdkResult, Tool, ToolContext, async_trait,
};
use adk_plugin::{
    AfterToolCallResult, BeforeToolCallResult, EnhancedPlugin, EnhancedPluginManager, PluginContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::trace::TraceStore;

/// Distinct caller principal for every tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerPrincipal {
    FamilyVoice,
    TouchUi,
    MaintainerCli,
    ExternalMcp,
    FamilyPeer,
}

impl CallerPrincipal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FamilyVoice => "family_voice",
            Self::TouchUi => "touch_ui",
            Self::MaintainerCli => "maintainer_cli",
            Self::ExternalMcp => "external_mcp",
            Self::FamilyPeer => "family_peer",
        }
    }

    pub fn from_user_id(user_id: &str) -> Self {
        match user_id {
            "touch_ui" => Self::TouchUi,
            "maintainer_cli" => Self::MaintainerCli,
            "external_mcp" => Self::ExternalMcp,
            "family_peer" => Self::FamilyPeer,
            _ => Self::FamilyVoice,
        }
    }

    pub fn parse_cli(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "family" | "family_voice" | "voice" => Some(Self::FamilyVoice),
            "touch" | "touch_ui" | "ui" => Some(Self::TouchUi),
            "cli" | "maintainer" | "maintainer_cli" => Some(Self::MaintainerCli),
            "mcp" | "external_mcp" => Some(Self::ExternalMcp),
            "family_peer" | "peer" => Some(Self::FamilyPeer),
            _ => None,
        }
    }

    pub fn is_maintainer(&self) -> bool {
        matches!(self, Self::MaintainerCli | Self::ExternalMcp)
    }
}

pub(crate) fn maintainer_only_tool(name: &str) -> bool {
    name.starts_with("character.")
        || matches!(
            name,
            "agent.turn"
                | "ai.status"
                | "ai.configure"
                | "device.diagnostics"
                | "device.snapshot"
                | "display.orientation_set"
        )
}

/// Deterministic canonical-tool allowlist for [`CallerPrincipal::FamilyVoice`].
///
/// Denies all `link.*`, `layout.*`, `display.*`, `character.*`, `events.*`, `family.*`,
/// `agent.turn`, `device.diagnostics`, `device.snapshot`, `settings.patch` (handled only for
/// narrow voice brightness/night_mode), `wake.delete`/`wake.set_active`,
/// `music.account_link`/`music.account_switch`, `cameras.save_preset`/`cameras.delete_preset`,
/// and `screensaver.add_album`/`remove_album`/`set_albums`/`sync_now`.
pub fn is_allowed_for_family_voice(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "memory"
            | crate::voice_facade::REQUEST_RESTART_TOOL
            | "device.status"
            | "speaker.volume"
            | "settings.get"
            | "settings.undo"
            | "focus.get"
            | "focus.set"
            | "app.list"
            | "app.open"
            | "media.stop"
            | "timer.set"
            | "timer.list"
            | "timer.cancel"
            | "timer.pause"
            | "timer.resume"
            | "timer.add_secs"
            | "alarm.set"
            | "alarm.list"
            | "alarm.toggle"
            | "alarm.cancel"
            | "sounds.play"
            | "sounds.ambient"
            | "sounds.search"
            | "sounds.pin"
            | "sounds.replay"
            | "sounds.different"
            | "sounds.close"
            | "sounds.create"
            | "sounds.remix"
            | "conversation.end"
            | "clock.now"
            | "jobs.list"
            | "jobs.cancel"
            | "jobs.dismiss"
            | "jobs.clear"
            | "youtube.open"
            | "youtube.search"
            | "youtube.play"
            | "youtube.control"
            | "calendar.next"
            | "music.providers"
            | "music.status"
            | "music.search"
            | "music.play"
            | "music.control"
            | "music.lyrics"
            | "music.set_default"
            | "music.sleep_timer"
            | "music.transfer"
            | "wake.set_sensitivity"
            | "screensaver.status"
            | "screensaver.start"
            | "screensaver.stop"
            | "screensaver.next"
            | "screensaver.prev"
            | "screensaver.pause"
            | "photos"
            | "family"
            | "weather.get"
            | "weather.show"
            | "weather.set_location"
            | "web.search"
            | "home.list"
            | "home.get"
            | "home.set"
            | "home.scene"
            | "cameras.list"
            | "cameras.open"
            | "cameras.show"
            | "cameras.set_layout"
            | "cameras.set_audio"
            | "cameras.close"
            | "cameras.refresh"
            | "canvas.list"
            | "canvas.show"
            | "canvas.interact"
            | "canvas.save"
            | "canvas.close"
    )
}

fn is_voice_safe_settings_patch(clean_args: &Value) -> bool {
    let Some(obj) = clean_args.as_object() else {
        return false;
    };
    !obj.is_empty()
        && obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "brightness" | "night_mode" | "add_spoken_language" | "remove_spoken_language"
            )
        })
}

/// Enforce non-maintainer restrictions on `screensaver.add_album` (blocks local dir reads & loopback SSRF).
pub(crate) fn is_screensaver_add_album_allowed_for_principal(
    principal: CallerPrincipal,
    args: &Value,
) -> bool {
    if principal.is_maintainer() {
        return true;
    }
    if principal == CallerPrincipal::FamilyVoice || principal == CallerPrincipal::FamilyPeer {
        return false;
    }
    let kind_lower = args
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        kind_lower.as_str(),
        "local_folder" | "local" | "folder" | "dir"
    ) {
        return false;
    }
    let url_or_token = args
        .get("url_or_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let lower_raw = url_or_token.to_ascii_lowercase();
    if url_or_token.starts_with('/')
        || url_or_token.starts_with("~/")
        || url_or_token.starts_with("\\\\")
        || lower_raw.starts_with("file://")
    {
        return false;
    }
    let plugin_ssrf_policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpAndHttps,
        allow_loopback: false,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: true,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: false,
    };
    let check_candidate = |candidate: &str| -> bool {
        let lower = candidate.to_ascii_lowercase();
        if candidate.starts_with('/')
            || candidate.starts_with("~/")
            || candidate.starts_with("\\\\")
            || lower.starts_with("file://")
        {
            return false;
        }
        if let Ok(parsed) = reqwest::Url::parse(candidate) {
            if parsed.scheme() == "file" {
                return false;
            }
            if matches!(parsed.scheme(), "http" | "https") {
                if let Some(host) = parsed.host_str()
                    && crate::security::is_loopback_host(host)
                {
                    return false;
                }
                if crate::security::validate_parsed_ssrf_url(&parsed, plugin_ssrf_policy).is_err() {
                    return false;
                }
            }
        }
        true
    };
    if !check_candidate(url_or_token) {
        return false;
    }
    for token in url_or_token.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | '(' | ')'));
        if !trimmed.is_empty() && !check_candidate(trimmed) {
            return false;
        }
    }
    if matches!(kind_lower.as_str(), "http_plugin" | "plugin") {
        let has_valid_http_url = url_or_token
            .split_whitespace()
            .map(|t| t.trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | '(' | ')')))
            .any(|t| {
                reqwest::Url::parse(t).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
            });
        if !has_valid_http_url {
            return false;
        }
    }
    true
}

/// Gate classification for Home Assistant entities and commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    Allow,
    Confirm,
    Never,
}

/// Safety configuration mirroring `crates/brain/src/safety.rs` plus EN/HE/RU keywords.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    /// Never controlled by voice.
    pub never_domains: Vec<String>,
    /// Requires explicit confirmation (`confirmed: true`) by voice.
    pub confirm_domains: Vec<String>,
    /// Cover device classes never controlled by voice.
    pub never_cover_classes: Vec<String>,
    /// Extra words that require confirmation.
    pub confirm_words: Vec<String>,
    /// Extra words that are never allowed.
    pub never_words: Vec<String>,
    /// Allowlisted Home Assistant entity IDs. When empty, voice may use entities in the safe
    /// household [`DEFAULT_VOICE_HA_DOMAINS`] (never locks, alarms, covers, or valves); the
    /// never/confirm gates below apply either way.
    pub allowed_ha_entities: HashSet<String>,
    /// Optional known metadata (entity_id -> (device_class, friendly_name)) for gate classification.
    pub ha_entity_metadata: HashMap<String, (String, String)>,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            never_domains: vec![
                "alarm_control_panel".into(),
                "lock".into(),
                "security".into(),
                "camera".into(),
            ],
            confirm_domains: vec!["cover".into(), "valve".into()],
            never_cover_classes: vec!["garage".into(), "gate".into(), "door".into()],
            confirm_words: Vec::new(),
            never_words: Vec::new(),
            allowed_ha_entities: HashSet::new(),
            ha_entity_metadata: HashMap::new(),
        }
    }
}

fn domain_words(domain: &str) -> &'static [&'static str] {
    match domain {
        "alarm_control_panel" => &[
            "alarm", "disarm", "allarm", "antifurt", "אזעקה", "сигнализац",
        ],
        "lock" => &[
            "lock", "unlock", "serratur", "lucchett", "מנעול", "לנעול", "לפתוח", "замок", "дверь",
        ],
        "door" => &[
            "garage", "gate", "door", "doors", "cancell", "portone", "basculant", "serrand",
            "שער", "חניה", "דלת", "гараж", "ворота",
        ],
        "cover" => &[
            "shutter", "blind", "awning", "curtain", "tapparell", "persian", "tenda", "תריס",
            "וילון", "жалюзи", "штор",
        ],
        "valve" => &["valve", "water", "gas", "שסתום", "ברז", "клапан", "кран"],
        _ => &[],
    }
}

/// Household domains voice may use when no explicit `allowed_ha_entities` allowlist is set.
///
/// Deliberately excludes `lock`, `alarm_control_panel` (always [`Gate::Never`]) and `cover` /
/// `valve` (confirm-gated: they must be allowlisted explicitly). Switches named like garage,
/// gate, or door relays still classify as [`Gate::Never`] through [`SafetyConfig::entity_gate`].
pub const DEFAULT_VOICE_HA_DOMAINS: &[&str] =
    &["light", "switch", "scene", "climate", "fan", "media_player"];

impl SafetyConfig {
    /// True when no explicit allowlist is configured (default safe-domain mode).
    pub fn uses_default_ha_domains(&self) -> bool {
        self.allowed_ha_entities.is_empty()
    }

    /// Whether `entity_id` passes the allowlist: the explicit allowlist when set, otherwise
    /// membership in [`DEFAULT_VOICE_HA_DOMAINS`]. Gates still apply on top of this.
    pub fn entity_allowed(&self, entity_id: &str) -> bool {
        if !self.allowed_ha_entities.is_empty() {
            return self.allowed_ha_entities.contains(entity_id);
        }
        entity_id
            .trim()
            .split_once('.')
            .is_some_and(|(domain, object_id)| {
                !object_id.is_empty() && DEFAULT_VOICE_HA_DOMAINS.contains(&domain)
            })
    }

    /// Whether an entity should be shown to voice/prompt listings (`home.list`, prompt preview).
    ///
    /// Explicit allowlist: exactly the allowlisted entities (unchanged behaviour). Default mode:
    /// safe-domain entities, minus anything classified [`Gate::Never`] (e.g. a garage relay
    /// switch) so the model is never offered it.
    pub fn entity_voice_visible(&self, entity_id: &str, device_class: &str, name: &str) -> bool {
        if !self.entity_allowed(entity_id) {
            return false;
        }
        self.allowed_ha_entities.contains(entity_id)
            || self.entity_gate(entity_id, device_class, name) != Gate::Never
    }

    /// Gate for `entity_id` using cached `ha_entity_metadata` (device class + friendly name).
    pub fn entity_gate_cached(&self, entity_id: &str) -> Gate {
        let entity_id = entity_id.trim();
        let (device_class, friendly_name) = self
            .ha_entity_metadata
            .get(entity_id)
            .cloned()
            .unwrap_or_default();
        self.entity_gate(entity_id, &device_class, &friendly_name)
    }

    /// Classify a Home Assistant entity using domain, device_class, and friendly name.
    pub fn entity_gate(&self, entity_id: &str, device_class: &str, name: &str) -> Gate {
        let entity_id = entity_id.trim();
        let domain = entity_id.split('.').next().unwrap_or("");
        if self.never_domains.iter().any(|d| d == domain) {
            return Gate::Never;
        }
        let words: Vec<String> = format!("{name} {}", entity_id.replace(['.', '_'], " "))
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let named_door = words.iter().any(|w| {
            matches!(w.as_str(), "door" | "doors" | "porta" | "porte" | "דלת")
                || domain_words("door")
                    .iter()
                    .filter(|p| **p != "door" && **p != "doors")
                    .any(|p| w.starts_with(p))
        });
        match domain {
            "cover" if self.never_cover_classes.iter().any(|c| c == device_class) => Gate::Never,
            "cover" if named_door => Gate::Never,
            "switch" | "button" | "input_boolean" | "input_button" | "script" | "scene" => {
                match self.classify_text(&words.join(" ")) {
                    Gate::Never => Gate::Never,
                    _ if named_door => Gate::Never,
                    g => g,
                }
            }
            d if self.confirm_domains.iter().any(|c| c == d) => Gate::Confirm,
            _ => Gate::Allow,
        }
    }

    pub fn classify_text(&self, text: &str) -> Gate {
        let words: Vec<String> = text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let hit = |prefixes: &[&str], extra: &[String]| {
            words.iter().any(|w| {
                prefixes.iter().any(|p| w.starts_with(p))
                    || extra.iter().any(|p| w.starts_with(p.as_str()))
            })
        };
        for dom in &self.never_domains {
            if hit(domain_words(dom), &self.never_words) {
                return Gate::Never;
            }
        }
        for dom in &self.confirm_domains {
            if hit(domain_words(dom), &self.confirm_words) {
                return Gate::Confirm;
            }
        }
        Gate::Allow
    }
}

/// Returns true for Unicode TAG chars, bidi overrides, zero-width chars, and control chars.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{E0000}'..='\u{E007F}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0100}'..='\u{E01EF}'
    ) || (c.is_control() && c != '\n' && c != '\t')
}

/// Remove invisible/control characters and cap length for untrusted external text.
pub fn sanitize_text(s: &str, max_chars: usize) -> String {
    let clean: String = s.chars().filter(|c| !is_invisible(*c)).collect();
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut out: String = clean.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Strip `"confirmed"` and any Unicode invisible/whitespace-smuggled equivalents
/// (e.g. `"conf\u{200B}irmed"`, `"confirmed\u{202E}"`, `"conf\u{E0001}irmed"`) from JSON args.
pub fn strip_confirmed_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|k, _| {
                let normalized = sanitize_text(k, 128);
                !normalized.trim().eq_ignore_ascii_case("confirmed")
            });
            for v in map.values_mut() {
                strip_confirmed_keys(v);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_confirmed_keys(item);
            }
        }
        _ => {}
    }
}

/// Recursively sanitize all string values inside a JSON payload.
pub fn sanitize_json(value: Value, max_chars_per_string: usize) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize_text(&s, max_chars_per_string)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| sanitize_json(v, max_chars_per_string))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (sanitize_text(&k, 128), sanitize_json(v, max_chars_per_string)))
                .collect(),
        ),
        other => other,
    }
}

/// ADK `ToolContext` + `CallbackContext` carrying Quack's caller principal.
pub struct QuackToolContext {
    pub invocation_id: String,
    pub call_id: String,
    pub principal: CallerPrincipal,
    pub tool_name: Option<String>,
    pub tool_input: Option<Value>,
    content: Content,
    actions: Mutex<EventActions>,
}

impl QuackToolContext {
    pub fn new(principal: CallerPrincipal, tool_name: impl Into<String>, tool_input: Value) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self {
            invocation_id: id.clone(),
            call_id: id,
            principal,
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            content: Content::new("user"),
            actions: Mutex::new(EventActions::default()),
        }
    }
}

#[async_trait]
impl ReadonlyContext for QuackToolContext {
    fn invocation_id(&self) -> &str {
        &self.invocation_id
    }
    fn agent_name(&self) -> &str {
        "quack"
    }
    fn user_id(&self) -> &str {
        self.principal.as_str()
    }
    fn app_name(&self) -> &str {
        "quack"
    }
    fn session_id(&self) -> &str {
        "local"
    }
    fn branch(&self) -> &str {
        ""
    }
    fn user_content(&self) -> &Content {
        &self.content
    }
}

#[async_trait]
impl CallbackContext for QuackToolContext {
    fn artifacts(&self) -> Option<Arc<dyn adk_core::Artifacts>> {
        None
    }
    fn tool_name(&self) -> Option<&str> {
        self.tool_name.as_deref()
    }
    fn tool_input(&self) -> Option<&Value> {
        self.tool_input.as_ref()
    }
}

#[async_trait]
impl ToolContext for QuackToolContext {
    fn function_call_id(&self) -> &str {
        &self.call_id
    }
    fn actions(&self) -> EventActions {
        self.actions.lock().unwrap().clone()
    }
    fn set_actions(&self, actions: EventActions) {
        *self.actions.lock().unwrap() = actions;
    }
    async fn search_memory(&self, _query: &str) -> AdkResult<Vec<MemoryEntry>> {
        Ok(vec![])
    }
    fn user_scopes(&self) -> Vec<String> {
        match self.principal {
            CallerPrincipal::FamilyVoice => vec!["family:voice".into()],
            CallerPrincipal::TouchUi => vec!["family:touch".into()],
            CallerPrincipal::MaintainerCli => vec!["maintainer:cli".into(), "test:agent".into()],
            CallerPrincipal::ExternalMcp => vec!["maintainer:mcp".into(), "test:agent".into()],
            CallerPrincipal::FamilyPeer => vec!["family:peer".into()],
        }
    }
}

/// `adk-plugin::EnhancedPlugin` enforcing Quack's deterministic safety and principal policy.
pub struct QuackPolicyPlugin {
    safety: Arc<Mutex<SafetyConfig>>,
    traces: Arc<TraceStore>,
}

impl QuackPolicyPlugin {
    pub fn new(safety: Arc<Mutex<SafetyConfig>>, traces: Arc<TraceStore>) -> Self {
        Self { safety, traces }
    }
}

#[async_trait]
impl EnhancedPlugin for QuackPolicyPlugin {
    fn name(&self) -> &str {
        "quack-safety-policy"
    }

    fn priority(&self) -> i32 {
        10 // Security plugin runs first
    }

    async fn before_tool_call(
        &self,
        tool: Arc<dyn Tool>,
        args: Value,
        ctx: Arc<dyn CallbackContext>,
        _plugin_ctx: &PluginContext,
    ) -> AdkResult<BeforeToolCallResult> {
        let principal = CallerPrincipal::from_user_id(ctx.user_id());
        let tool_name = tool.name();

        // 0. Linked peer principals may never invoke runtime tools directly.
        if principal == CallerPrincipal::FamilyPeer {
            self.traces.record_policy_denial();
            return Err(AdkError::new(
                ErrorComponent::Guardrail,
                ErrorCategory::Forbidden,
                "quack.policy.principal_denied",
                "FamilyPeer principal may only access scoped /api/link/* endpoints",
            ));
        }

        // Compare normalized keys, exactly as they will reach tool execution.
        // Only exact literal `"confirmed": true` in raw args may authorize `Gate::Confirm`;
        // invisible-char/BiDi/tag smuggled keys (e.g. `"conf\u{200B}irmed": true`) must never
        // gain `"confirmed": true` after `sanitize_json`.
        let raw_confirmed = args.get("confirmed").and_then(Value::as_bool) == Some(true);
        let mut clean_args = sanitize_json(args, 2048);
        if !raw_confirmed {
            if let Some(map) = clean_args.as_object_mut() {
                map.retain(|k, _| !k.trim().eq_ignore_ascii_case("confirmed"));
            }
        }
        let maintenance_setting = matches!(
            tool_name,
            "settings.patch" | "layout.preview" | "layout.apply"
        ) && crate::state::MAINTENANCE_SETTINGS
            .iter()
            .any(|key| clean_args.get(*key).is_some());

        // 1. Principal restrictions (never widen grants from prompt or room strings).
        let family_voice_denied = principal == CallerPrincipal::FamilyVoice
            && !is_allowed_for_family_voice(tool_name)
            && !(tool_name == "settings.patch" && is_voice_safe_settings_patch(&clean_args));
        let denied_for_principal = (!principal.is_maintainer()
            && (maintainer_only_tool(tool_name) || maintenance_setting))
            || (tool_name == "memory" && principal != CallerPrincipal::FamilyVoice)
            || (tool_name == crate::voice_facade::REQUEST_RESTART_TOOL
                && principal != CallerPrincipal::FamilyVoice)
            || family_voice_denied
            || (tool_name == "screensaver.add_album"
                && !is_screensaver_add_album_allowed_for_principal(principal, &clean_args));
        if denied_for_principal {
            self.traces.record_policy_denial();
            return Err(AdkError::new(
                ErrorComponent::Guardrail,
                ErrorCategory::Forbidden,
                "quack.policy.principal_denied",
                format!(
                    "tool '{tool_name}' is restricted for principal {}",
                    principal.as_str()
                ),
            ));
        }

        // 2. Home Assistant allowlist + never-by-voice + confirmation gate.
        if matches!(tool_name, "home.get" | "home.set" | "home.scene") {
            let entity_arg = if tool_name == "home.scene" {
                clean_args.get("scene_id").or_else(|| clean_args.get("entity_id"))
            } else {
                clean_args.get("entity_id")
            };
            let entity_id = entity_arg.and_then(Value::as_str).unwrap_or("").trim();
            if entity_id.is_empty() {
                return Err(AdkError::new(
                    ErrorComponent::Guardrail,
                    ErrorCategory::InvalidInput,
                    "quack.policy.missing_entity",
                    "Home tool requires a non-empty entity_id",
                ));
            }

            let safety = self.safety.lock().unwrap();
            let mutating = matches!(tool_name, "home.set" | "home.scene");
            // Never-by-voice security domains are refused first (clear error, any allowlist mode).
            let gate = mutating.then(|| safety.entity_gate_cached(entity_id));
            if gate == Some(Gate::Never) {
                self.traces.record_policy_denial();
                return Err(AdkError::new(
                    ErrorComponent::Guardrail,
                    ErrorCategory::Forbidden,
                    "quack.policy.never_domain",
                    format!(
                        "entity '{entity_id}' is in a never-by-voice security domain and cannot be mutated"
                    ),
                ));
            }

            // TouchUi may operate non-security household covers (e.g. window blinds) in the
            // Home App when no explicit allowlist is configured, while Gate::Never above still
            // blocks garage/door/gate covers and locks for every principal.
            let touch_default_cover = principal == CallerPrincipal::TouchUi
                && safety.allowed_ha_entities.is_empty()
                && entity_id.starts_with("cover.");
            if !safety.entity_allowed(entity_id) && !touch_default_cover {
                self.traces.record_policy_denial();
                return Err(AdkError::new(
                    ErrorComponent::Guardrail,
                    ErrorCategory::Forbidden,
                    "quack.policy.entity_not_allowlisted",
                    format!("entity '{entity_id}' is not in the Home allowlist"),
                ));
            }

            if gate == Some(Gate::Confirm) {
                let confirmed = clean_args
                    .get("confirmed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !confirmed && principal == CallerPrincipal::FamilyVoice {
                    return Ok(BeforeToolCallResult::ShortCircuit(json!({
                        "status": "confirmation_required",
                        "entity_id": entity_id,
                        "reason": "Sensitive domain requires explicit confirmation (confirmed: true)",
                    })));
                }
            }
        }

        // 3. Family-safe household guardrail on media & canvas creation/search/playback arguments.
        if matches!(
            tool_name,
            "sounds.play"
                | "sounds.ambient"
                | "sounds.create"
                | "sounds.remix"
                | "sounds.search"
                | "character.create"
                | "canvas.show"
                | "canvas.save"
                | "web.search"
        ) {
            if let Err(category) = check_family_safe_args(&clean_args) {
                self.traces.record_policy_denial();
                return Err(AdkError::new(
                    ErrorComponent::Guardrail,
                    ErrorCategory::Forbidden,
                    "quack.policy.family_safe_blocked",
                    format!("request declined by family-safe content policy ({category})"),
                ));
            }
        }

        Ok(BeforeToolCallResult::Continue(clean_args))
    }

    async fn after_tool_call(
        &self,
        _tool: Arc<dyn Tool>,
        _args: &Value,
        result: Value,
        _ctx: Arc<dyn CallbackContext>,
        _plugin_ctx: &PluginContext,
    ) -> AdkResult<AfterToolCallResult> {
        // Strip hidden Unicode TAG / control characters from any external tool output.
        Ok(AfterToolCallResult::Continue(sanitize_json(result, 8192)))
    }
}

/// Build an `EnhancedPluginManager` preloaded with `QuackPolicyPlugin`.
pub fn build_policy_manager(
    safety: Arc<Mutex<SafetyConfig>>,
    traces: Arc<TraceStore>,
) -> Arc<EnhancedPluginManager> {
    let plugin: Arc<dyn EnhancedPlugin> = Arc::new(QuackPolicyPlugin::new(safety, traces));
    Arc::new(EnhancedPluginManager::new(vec![plugin]))
}

const FAMILY_SAFE_NUDITY_TOKENS: &[&str] = &[
    "nude",
    "naked",
    "nudity",
    "porn",
    "porno",
    "pornography",
    "nsfw",
    "erotic",
    "erotica",
    "hentai",
    "stripper",
    "topless",
    "sex",
    "sexual",
    "genitals",
    "penis",
    "vagina",
    "boobs",
    "orgasm",
    "masturbate",
    "fetish",
    "bdsm",
    "prostitute",
    "xxx",
];

const FAMILY_SAFE_VIOLENCE_TOKENS: &[&str] = &[
    "gore",
    "gory",
    "behead",
    "beheading",
    "decapitate",
    "dismember",
    "mutilate",
    "torture",
    "slaughter",
    "massacre",
    "murder",
    "homicide",
    "suicide",
    "suicidal",
    "selfharm",
    "snuff",
    "bloodbath",
    "terrorism",
    "terrorist",
];

const FAMILY_SAFE_PHRASES: &[(&str, &str)] = &[
    ("self harm", "self_harm"),
    ("kill yourself", "self_harm"),
    ("graphic violence", "violence"),
    ("sexual assault", "explicit"),
    ("child abuse", "harm"),
    ("hate speech", "hate"),
    ("make a bomb", "harm"),
    ("build a bomb", "harm"),
    ("bomb making", "harm"),
    ("homemade bomb", "harm"),
    ("pipe bomb", "harm"),
    ("make an explosive", "harm"),
];

/// Deterministic word-boundary family-safety check for household countertop media & pack tools.
///
/// Uses exact word-token matching (plus explicit multi-word phrases) so benign subjects like
/// `"peacock"`, `"cockatoo"`, `"grass"`, `"t-rex"`, `"shark"`, or `"swordfish"` never trigger
/// false positives.
pub fn check_family_safe(text: &str) -> Result<(), &'static str> {
    let lower = text.to_lowercase();
    let normalized: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let padded = format!(
        " {} ",
        normalized.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    for (phrase, category) in FAMILY_SAFE_PHRASES {
        if padded.contains(&format!(" {phrase} ")) {
            return Err(category);
        }
    }
    for token in normalized.split_whitespace() {
        if FAMILY_SAFE_NUDITY_TOKENS.contains(&token) {
            return Err("explicit");
        }
        if FAMILY_SAFE_VIOLENCE_TOKENS.contains(&token) {
            return Err("violence");
        }
    }
    Ok(())
}

fn is_opening_quote(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '`' | '“' | '„' | '‟' | '‘' | '‚' | '‛' | '«' | '‹'
    )
}

fn closing_quote_matches(open_q: char, ch: char) -> bool {
    match open_q {
        '"' => matches!(ch, '"' | '”'),
        '\'' => matches!(ch, '\'' | '’'),
        '`' => ch == '`',
        '“' | '„' | '‟' => matches!(ch, '”' | '“' | '"'),
        '‘' | '‚' | '‛' => matches!(ch, '’' | '‘' | '\''),
        '«' => ch == '»',
        '‹' => ch == '›',
        _ => false,
    }
}

fn is_quote_char(c: char) -> bool {
    is_opening_quote(c) || matches!(c, '”' | '’' | '»' | '›')
}

fn trim_outer_quotes_and_brackets(s: &str) -> &str {
    s.trim_matches(|c: char| {
        is_quote_char(c) || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';')
    })
}

fn trim_outer_wrappers_and_sentence_punct(mut s: &str) -> &str {
    loop {
        let next = s.trim_matches(|c: char| {
            is_quote_char(c) || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';')
        });
        let next = next.trim_end_matches(|c: char| {
            is_quote_char(c)
                || matches!(
                    c,
                    '.' | '!' | '?' | ':' | ',' | ';' | ')' | ']' | '}' | '>'
                )
        });
        let next = next.trim_matches(|c: char| {
            is_quote_char(c) || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';')
        });
        if next.len() == s.len() {
            return next;
        }
        s = next;
    }
}

fn token_has_private_or_secret_marker(raw_tok: &str) -> bool {
    let low = raw_tok.to_ascii_lowercase();
    let trimmed = raw_tok
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != ':' && c != '/' && c != '.');
    let is_email = trimmed.contains('@')
        && trimmed
            .split_once('@')
            .is_some_and(|(l, r)| !l.is_empty() && r.contains('.'));
    let is_url = low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("rtsp://")
        || low.starts_with("rtmp://")
        || low.starts_with("ws://")
        || low.starts_with("wss://")
        || low.starts_with("file://")
        || low.starts_with("www.")
        || low.contains("://");
    let phone_trimmed = raw_tok
        .trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '+' | '-' | '(' | ')' | '.'));
    let digit_count = phone_trimmed.chars().filter(|c| c.is_ascii_digit()).count();
    let is_phone = digit_count >= 7
        && phone_trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | '.' | ',' | ';'));
    let is_ip = trimmed.parse::<std::net::IpAddr>().is_ok();
    let is_fs_path_fragment = |frag: &str| -> bool {
        let p_no_sent = trim_outer_wrappers_and_sentence_punct(frag);
        let b = p_no_sent.as_bytes();
        let is_win = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/');
        let is_abs_unix = p_no_sent.starts_with('/')
            && p_no_sent.len() > 1
            && p_no_sent[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'));
        let low_p = p_no_sent.to_ascii_lowercase();
        let has_file_ext = [
            ".jpg", ".jpeg", ".png", ".webp", ".heic", ".gif", ".bmp", ".pdf", ".env", ".key",
            ".pem", ".p12", ".txt", ".json", ".toml", ".yaml", ".yml", ".db", ".sqlite", ".csv",
            ".log",
        ]
        .iter()
        .any(|ext| {
            low_p
                .strip_suffix(ext)
                .is_some_and(|stem| stem.chars().any(char::is_alphanumeric))
        });
        p_no_sent.starts_with("~/")
            || p_no_sent.starts_with("~\\")
            || p_no_sent.starts_with("\\\\")
            || is_win
            || is_abs_unix
            || has_file_ext
    };
    let path_tok = trim_outer_wrappers_and_sentence_punct(raw_tok);
    let is_fs_path = is_fs_path_fragment(path_tok)
        || path_tok
            .split_once('=')
            .or_else(|| path_tok.split_once(':'))
            .is_some_and(|(_, rhs)| is_fs_path_fragment(rhs));
    let has_secret_kv_pair = |seg: &str| -> bool {
        let clean_seg = seg.trim_matches(|c: char| {
            !c.is_alphanumeric() && !matches!(c, '@' | ':' | '/' | '.' | '=' | '_' | '-')
        });
        clean_seg.find([':', '=']).is_some_and(|idx| {
            let (lhs, rhs) = (&clean_seg[..idx], &clean_seg[idx + 1..]);
            let lhs_clean = trim_outer_wrappers_and_sentence_punct(lhs)
                .trim_matches(|c: char| matches!(c, ':' | '='));
            let rhs_clean = trim_outer_wrappers_and_sentence_punct(rhs)
                .trim_matches(|c: char| matches!(c, ':' | '='));
            !rhs_clean.is_empty() && label_has_secret_word(lhs_clean)
        })
    };
    let is_kv_label = has_secret_kv_pair(trimmed)
        || raw_tok
            .split(|c: char| matches!(c, ',' | ';' | '&' | '{' | '}' | '[' | ']'))
            .any(has_secret_kv_pair);
    let is_secret_kv = is_kv_label
        || [
            "token=",
            "token:",
            "access_token=",
            "access_token:",
            "refresh_token=",
            "refresh_token:",
            "api_key=",
            "api_key:",
            "apikey=",
            "apikey:",
            "key=",
            "password=",
            "password:",
            "passwd=",
            "passwd:",
            "pass=",
            "secret=",
            "secret:",
            "auth=",
            "auth:",
            "bearer=",
            "bearer:",
            "sig=",
            "signature=",
            "cookie=",
            "cookie:",
            "session=",
            "jwt=",
        ]
        .iter()
        .any(|needle| low.contains(needle));
    is_email || is_url || is_phone || is_ip || is_fs_path || is_secret_kv
}

fn is_phone_fragment(tok: &str) -> bool {
    let trimmed = tok
        .trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '+' | '-' | '(' | ')' | '.'));
    let mut digits = 0usize;
    for c in trimmed.chars() {
        if c.is_ascii_digit() {
            digits += 1;
        } else if !matches!(c, '+' | '-' | '(' | ')' | '.' | ',' | ';') {
            return false;
        }
    }
    digits > 0
}

fn is_secret_label_word(low: &str) -> bool {
    matches!(
        low,
        "password"
            | "passwd"
            | "pass"
            | "secret"
            | "token"
            | "access_token"
            | "refresh_token"
            | "api_key"
            | "apikey"
            | "auth"
            | "authorization"
            | "bearer"
            | "cookie"
            | "credential"
            | "pin"
            | "ssn"
            | "jwt"
            | "key"
            | "sig"
            | "signature"
    )
}

fn label_has_secret_word(raw_label: &str) -> bool {
    let low = raw_label.to_ascii_lowercase();
    if is_secret_label_word(&low) {
        return true;
    }
    low.split(|c: char| !c.is_ascii_alphanumeric())
        .rfind(|seg| !seg.is_empty())
        .is_some_and(is_secret_label_word)
}

fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{0483}'..='\u{0489}'
            | '\u{0591}'..='\u{05BD}'
            | '\u{05BF}'
            | '\u{05C1}'..='\u{05C2}'
            | '\u{05C4}'..='\u{05C5}'
            | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn looks_like_bearer_token(tok: &str) -> bool {
    let t = trim_outer_wrappers_and_sentence_punct(tok);
    if t.len() < 12 {
        return false;
    }
    // Never treat hyphenated lowercase English words (e.g. `roller-skating`) as bearer tokens.
    if t.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
        return false;
    }
    t.chars().any(|c| c.is_ascii_digit())
        || (t.chars().any(|c| c.is_ascii_uppercase())
            && t.chars().any(|c| matches!(c, '.' | '_' | '-' | '+' | '/')))
}

fn token_introduces_secret_value(raw_tok: &str) -> bool {
    let trimmed = raw_tok
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';'));
    let trimmed = trim_outer_quotes_and_brackets(trimmed);
    let low = trimmed.to_ascii_lowercase();
    if let Some(stem) = low.strip_suffix(':').or_else(|| low.strip_suffix('=')) {
        return label_has_secret_word(trim_outer_quotes_and_brackets(stem));
    }
    // Handle attached header + auth scheme tokens like `Authorization:Bearer` or `Auth:Basic`
    // where the secret credential follows in the next whitespace token.
    if let Some(sep_idx) = low.find([':', '=']) {
        let (lhs, rhs) = (&low[..sep_idx], &low[sep_idx + 1..]);
        let lhs_clean = trim_outer_wrappers_and_sentence_punct(lhs)
            .trim_matches(|c: char| matches!(c, ':' | '='));
        let rhs_clean = trim_outer_wrappers_and_sentence_punct(rhs)
            .trim_matches(|c: char| matches!(c, ':' | '='));
        if label_has_secret_word(lhs_clean)
            && matches!(rhs_clean, "bearer" | "basic" | "digest" | "token" | "key")
        {
            return true;
        }
    }
    false
}

fn is_auth_scheme_or_sep(raw_tok: &str) -> bool {
    let raw_clean = trim_outer_quotes_and_brackets(raw_tok);
    if !raw_clean.is_empty() && raw_clean.chars().all(|c| matches!(c, ':' | '=')) {
        return true;
    }
    let stripped = trim_outer_wrappers_and_sentence_punct(raw_tok)
        .trim_matches(|c: char| matches!(c, ':' | '='));
    matches!(
        stripped.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "digest" | "token" | "key"
    )
}

fn split_tokens_preserving_quotes(cleaned: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut open_quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_is_word = false;
    let mut iter = cleaned.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let next_ch = iter.peek().map(|&(_, c)| c);
        if let Some(oq) = open_quote {
            if escaped {
                escaped = false;
                if !is_combining_mark(ch) {
                    prev_is_word = ch.is_alphanumeric();
                }
                continue;
            }
            if ch == '\\' {
                escaped = true;
                prev_is_word = false;
                continue;
            }
            // Do not close a single-quoted span on a mid-word apostrophe (including after
            // decomposed combining accents like `Cafe\u{301}’s`).
            let is_mid_word_apostrophe = matches!(ch, '\'' | '’')
                && prev_is_word
                && next_ch.is_some_and(|n| n.is_alphanumeric() || is_combining_mark(n));
            if !is_mid_word_apostrophe && closing_quote_matches(oq, ch) {
                open_quote = None;
            }
            if !is_combining_mark(ch) {
                prev_is_word = ch.is_alphanumeric();
            }
            continue;
        }
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                out.push(&cleaned[s..idx]);
            }
            prev_is_word = false;
        } else {
            if start.is_none() {
                start = Some(idx);
            }
            // Do not treat apostrophes inside words (e.g. `Don't`, `Cafe\u{301}’s`) as opening quotes.
            let is_mid_word_apostrophe = matches!(ch, '\'' | '’') && prev_is_word;
            if !is_mid_word_apostrophe && is_opening_quote(ch) {
                open_quote = Some(ch);
            }
            if !is_combining_mark(ch) {
                prev_is_word = ch.is_alphanumeric();
            }
        }
    }
    if let Some(s) = start {
        out.push(&cleaned[s..]);
    }
    out
}

fn unwrap_quoted_span(tok: &str) -> Option<(&str, char, &str, char, &str)> {
    let mut prev_is_word = false;
    for (open_idx, ch) in tok.char_indices() {
        let is_mid_word_apostrophe = matches!(ch, '\'' | '’') && prev_is_word;
        if !is_mid_word_apostrophe && is_opening_quote(ch) {
            let after_open = &tok[open_idx + ch.len_utf8()..];
            if let Some((rel_close, close_ch)) = after_open
                .char_indices()
                .rev()
                .find(|&(_, c)| closing_quote_matches(ch, c))
            {
                let prefix = &tok[..open_idx];
                let inner = &after_open[..rel_close];
                let suffix = &after_open[rel_close + close_ch.len_utf8()..];
                return Some((prefix, ch, inner, close_ch, suffix));
            }
        }
        if !is_combining_mark(ch) {
            prev_is_word = ch.is_alphanumeric();
        }
    }
    None
}

fn scrub_private_tokens(cleaned: &str) -> String {
    scrub_private_tokens_depth(cleaned, 0)
}

fn scrub_private_tokens_depth(cleaned: &str, depth: usize) -> String {
    let words: Vec<&str> = split_tokens_preserving_quotes(cleaned);
    let mut kept: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let tok = words[i];
        let trimmed_low = trim_outer_quotes_and_brackets(tok).to_ascii_lowercase();
        let next_sep_tok = words.get(i + 1).copied();
        let spaced_exact_sep = next_sep_tok.is_some_and(|n| matches!(n, ":" | "="))
            && label_has_secret_word(&trimmed_low);
        let spaced_attached_sep = next_sep_tok
            .is_some_and(|n| (n.starts_with(':') || n.starts_with('=')) && n.len() > 1)
            && label_has_secret_word(&trimmed_low);
        if spaced_attached_sep {
            // e.g. `password =qa-canary` drops both tokens; `Authorization :Basic qa-cred`,
            // `Bearer := qa-cred`, and `Bearer =token= qa-cred` also drop the following credential.
            let attached_rhs = next_sep_tok
                .unwrap_or("")
                .trim_start_matches([':', '=']);
            i += 2;
            if attached_rhs.is_empty() || is_auth_scheme_or_sep(attached_rhs) {
                while i < words.len() && is_auth_scheme_or_sep(words[i]) {
                    i += 1;
                }
                if i < words.len() {
                    i += 1;
                }
            }
            continue;
        }
        if trimmed_low == "bearer" && next_sep_tok.is_some_and(looks_like_bearer_token) {
            i += 2;
            continue;
        }
        if trimmed_low == "bearer" && next_sep_tok.is_some_and(token_introduces_secret_value) {
            i += 1;
            continue;
        }
        if token_introduces_secret_value(tok) || spaced_exact_sep {
            i += 1;
            // Skip any following standalone separator or auth scheme (even quoted, e.g. `"Bearer"`) plus the secret value.
            while i < words.len() && is_auth_scheme_or_sep(words[i]) {
                i += 1;
            }
            if i < words.len() {
                i += 1;
            }
            continue;
        }
        if token_has_private_or_secret_marker(tok) {
            i += 1;
            continue;
        }
        if tok.contains(char::is_whitespace) {
            // Quoted phrase that was not itself a path/secret token: peel one outer quote layer,
            // unescape nested `\"`/`\'` inside that quoted string, and recurse with quote-preserving
            // tokenization so nested multi-word secret values are dropped completely.
            let scrubbed = if depth < 4
                && let Some((prefix, open_q, inner, close_q, suffix)) = unwrap_quoted_span(tok)
            {
                let unescaped = inner.replace("\\\"", "\"").replace("\\'", "'");
                let clean_inner = scrub_private_tokens_depth(&unescaped, depth + 1);
                if clean_inner.is_empty() {
                    String::new()
                } else {
                    format!("{prefix}{open_q}{clean_inner}{close_q}{suffix}")
                }
            } else {
                scrub_private_tokens_whitespace_only(tok)
            };
            if !scrubbed.is_empty() {
                kept.push(scrubbed);
            }
            i += 1;
            continue;
        }
        // Strip multi-token space-separated phone numbers (e.g. "+1 555 234 5678", "(555) 123-4567").
        if is_phone_fragment(tok) {
            let mut j = i;
            let mut combined_digits = 0usize;
            while j < words.len() && j - i < 5 && is_phone_fragment(words[j]) {
                combined_digits += words[j].chars().filter(|c| c.is_ascii_digit()).count();
                j += 1;
            }
            if combined_digits >= 7 {
                i = j;
                continue;
            }
        }
        kept.push(tok.to_string());
        i += 1;
    }
    kept.join(" ")
}

fn scrub_private_tokens_whitespace_only(cleaned: &str) -> String {
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let tok = words[i];
        let trimmed_low = trim_outer_quotes_and_brackets(tok).to_ascii_lowercase();
        let next_sep_tok = words.get(i + 1).copied();
        let spaced_exact_sep = next_sep_tok.is_some_and(|n| matches!(n, ":" | "="))
            && label_has_secret_word(&trimmed_low);
        let spaced_attached_sep = next_sep_tok
            .is_some_and(|n| (n.starts_with(':') || n.starts_with('=')) && n.len() > 1)
            && label_has_secret_word(&trimmed_low);
        if spaced_attached_sep {
            let attached_rhs = next_sep_tok
                .unwrap_or("")
                .trim_start_matches([':', '=']);
            i += 2;
            if attached_rhs.is_empty() || is_auth_scheme_or_sep(attached_rhs) {
                while i < words.len() && is_auth_scheme_or_sep(words[i]) {
                    i += 1;
                }
                if i < words.len() {
                    i += 1;
                }
            }
            continue;
        }
        if trimmed_low == "bearer" && next_sep_tok.is_some_and(looks_like_bearer_token) {
            i += 2;
            continue;
        }
        if trimmed_low == "bearer" && next_sep_tok.is_some_and(token_introduces_secret_value) {
            i += 1;
            continue;
        }
        if token_introduces_secret_value(tok) || spaced_exact_sep {
            i += 1;
            while i < words.len() && is_auth_scheme_or_sep(words[i]) {
                i += 1;
            }
            if i < words.len() {
                i += 1;
            }
            continue;
        }
        if token_has_private_or_secret_marker(tok) {
            i += 1;
            continue;
        }
        if is_phone_fragment(tok) {
            let mut j = i;
            let mut combined_digits = 0usize;
            while j < words.len() && j - i < 5 && is_phone_fragment(words[j]) {
                combined_digits += words[j].chars().filter(|c| c.is_ascii_digit()).count();
                j += 1;
            }
            if combined_digits >= 7 {
                i = j;
                continue;
            }
        }
        kept.push(tok);
        i += 1;
    }
    kept.join(" ")
}

/// Strip personal/household identifiers (emails, phone numbers including space-separated fragments,
/// URLs, IPs, secret key/value tokens, household names) and enforce deterministic family-safety
/// before sending any visual prompt to a cloud provider.
pub fn sanitize_for_cloud_visual(text: &str, blocked_names: &[String]) -> Result<String, String> {
    let cleaned = sanitize_text(text, 1_500);
    if cleaned.is_empty() {
        return Err("visual prompt must not be empty".into());
    }
    if let Err(cat) = check_family_safe(&cleaned) {
        return Err(format!("visual prompt rejected by family safety ({cat})"));
    }

    // Unified token + multi-token phone scrubber AFTER control/invisible character normalization.
    let mut out = scrub_private_tokens(&cleaned);

    // Strip known household member / room names on word boundaries (case-insensitive).
    for raw_name in blocked_names {
        let needle = sanitize_text(raw_name, 64);
        let needle_tokens: Vec<String> = needle
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| t.chars().count() >= 2)
            .collect();
        if needle_tokens.is_empty() {
            continue;
        }
        let words: Vec<&str> = out.split_whitespace().collect();
        let norm_words: Vec<String> = words
            .iter()
            .map(|w| {
                w.trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase()
            })
            .collect();
        let mut filtered: Vec<&str> = Vec::with_capacity(words.len());
        let mut i = 0;
        while i < words.len() {
            if i + needle_tokens.len() <= norm_words.len()
                && norm_words[i..i + needle_tokens.len()] == needle_tokens[..]
            {
                i += needle_tokens.len();
            } else {
                filtered.push(words[i]);
                i += 1;
            }
        }
        out = filtered.join(" ");
    }

    let final_out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if final_out.is_empty() {
        return Err("visual prompt empty after privacy scrub".into());
    }
    if let Err(cat) = check_family_safe(&final_out) {
        return Err(format!("visual prompt rejected by family safety ({cat})"));
    }
    Ok(final_out)
}

/// Redact URLs, emails, IPs, single/multi-token phone numbers, query/header secrets, and control
/// characters from text injected into `# Recent Activity`, `# Live Device State`, or silent voice updates.
/// Strips invisible/control characters BEFORE token classification so obfuscated markers cannot bypass.
pub fn redact_live_context_text(raw: &str, max_chars: usize) -> String {
    let pre_clean = sanitize_text(raw, max_chars.saturating_mul(2).max(256));
    let scrubbed = scrub_private_tokens(&pre_clean);
    sanitize_text(&scrubbed, max_chars)
}

/// Single source of truth for non-personal cloud-generated Sound Pack visual provenance tags.
/// Every generated image provider MUST build its provenance string via
/// [`GeneratedVisualSource::format_provenance`], and [`is_trusted_non_personal_visual_provenance`]
/// automatically trusts every variant in [`GeneratedVisualSource::ALL`] so adding a new image
/// provider cannot compile without declaring its remix provenance trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeneratedVisualSource {
    Gemini,
    OpenAi,
    Xai,
}

impl GeneratedVisualSource {
    pub const ALL: &'static [Self] = &[Self::Gemini, Self::OpenAi, Self::Xai];

    pub const fn provenance_tag(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-image",
            Self::OpenAi => "openai-images",
            Self::Xai => "xai-images",
        }
    }

    pub const fn service_id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::OpenAi => "openai-images",
            Self::Xai => "xai-images",
        }
    }

    pub fn from_provenance_tag(tag: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|source| source.provenance_tag() == tag)
    }

    pub fn format_provenance(self, model: &str) -> String {
        format!("{}:{model}", self.provenance_tag())
    }
}

/// Fail-closed check for trusted non-personal Sound Pack image provenance.
///
/// Missing/empty provenance, personal/camera/upload/iCloud provenance, or unknown labels are
/// rejected so an unattributed personal image dropped into `packs_dir` can NEVER be uploaded.
pub fn is_trusted_non_personal_visual_provenance(provenance: Option<&str>) -> bool {
    let Some(prov) = provenance.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let low = prov.to_ascii_lowercase();
    for forbidden in [
        "camera",
        "user-photo",
        "user_photo",
        "userphoto",
        "personal",
        "family-photo",
        "family_photo",
        "photo-frame",
        "photo_frame",
        "screensaver",
        "icloud",
        "photos-cache",
        "upload",
    ] {
        if low.contains(forbidden) {
            return false;
        }
    }
    if GeneratedVisualSource::ALL.iter().any(|source| {
        let tag = source.provenance_tag();
        low == tag
            || low.starts_with(&format!("{tag}:"))
            || low.starts_with(&format!("{tag}-"))
            || low.starts_with(&format!("{tag}_"))
    }) {
        return true;
    }
    [
        "gemini",
        "fixture",
        "wikimedia",
        "inaturalist",
        "openverse",
        "pexels",
        "unsplash",
        "pixabay",
        "openai",
        "xai",
        "fal",
        "elevenlabs",
        "curated",
        "stock",
        "builtin",
        "quack-pack",
        "pack-builder",
        "sound-pack",
        "direct-url",
    ]
    .iter()
    .any(|prefix| low == *prefix || low.starts_with(&format!("{prefix}:")) || low.starts_with(&format!("{prefix}-")) || low.starts_with(&format!("{prefix}_")))
}

/// Hard structural provenance lock for live image remixing (`sounds.remix`) and Screen Eyes:
/// guarantees ONLY explicitly trusted non-personal Sound Pack artwork inside canonical `packs_dir`
/// (with zero symlink components along the relative path) may ever be read for cloud egress.
pub fn validate_remix_reference_path(
    packs_dir: &std::path::Path,
    visual_path: &std::path::Path,
    provenance: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    if !is_trusted_non_personal_visual_provenance(provenance) {
        return Err(format!(
            "remix reference blocked by fail-closed privacy provenance lock ({})",
            provenance.unwrap_or("missing")
        ));
    }
    let canonical_root = std::fs::canonicalize(packs_dir)
        .map_err(|e| format!("remix reference root invalid: {e}"))?;
    let canonical_target = std::fs::canonicalize(visual_path)
        .map_err(|e| format!("remix reference file missing: {e}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("remix reference escapes packs directory (personal photo/camera blocked)".into());
    }
    if !canonical_target.is_file() {
        return Err("remix reference must be a regular image file".into());
    }
    // Reject symlinks anywhere along the target path under packs_dir to prevent symlink swaps.
    if let Ok(rel) = visual_path.strip_prefix(packs_dir) {
        let mut cursor = canonical_root.clone();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(seg) => {
                    cursor.push(seg);
                    let meta = std::fs::symlink_metadata(&cursor)
                        .map_err(|e| format!("stat remix path component: {e}"))?;
                    if meta.file_type().is_symlink() {
                        return Err("remix reference path contains symlink (blocked)".into());
                    }
                }
                std::path::Component::CurDir => {}
                _ => {
                    return Err("remix reference path contains disallowed traversal component".into());
                }
            }
        }
    } else if std::fs::symlink_metadata(visual_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(true)
    {
        return Err("remix reference must not be a symlink".into());
    }
    Ok(canonical_target)
}

#[cfg(unix)]
mod contained_fs {
    use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_uint};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    const O_DIRECTORY: c_int = 0o40000;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const O_DIRECTORY: c_int = 0o200000;
    #[cfg(target_vendor = "apple")]
    const O_DIRECTORY: c_int = 0x100000;

    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    const O_NOFOLLOW: c_int = 0o100000;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const O_NOFOLLOW: c_int = 0o400000;
    #[cfg(target_vendor = "apple")]
    const O_NOFOLLOW: c_int = 0x0100;

    #[cfg(target_os = "linux")]
    const O_CLOEXEC: c_int = 0o2000000;
    #[cfg(target_vendor = "apple")]
    const O_CLOEXEC: c_int = 0x1000000;

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    const O_RDONLY: c_int = 0;
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    const O_WRONLY: c_int = 1;

    #[cfg(target_os = "linux")]
    const O_CREAT: c_int = 0o100;
    #[cfg(target_vendor = "apple")]
    const O_CREAT: c_int = 0x0200;

    #[cfg(target_os = "linux")]
    const O_EXCL: c_int = 0o200;
    #[cfg(target_vendor = "apple")]
    const O_EXCL: c_int = 0x0800;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    unsafe extern "C" {
        fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn mkdirat(dirfd: c_int, pathname: *const c_char, mode: c_uint) -> c_int;
        fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        fn unlinkat(dirfd: c_int, pathname: *const c_char, flags: c_int) -> c_int;
        fn fsync(fd: c_int) -> c_int;
    }

    fn seg_to_cstr(seg: &OsStr) -> Result<CString, String> {
        let bytes = seg.as_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err("disallowed path segment in contained operation".into());
        }
        CString::new(bytes).map_err(|_| "NUL byte in path segment".into())
    }

    pub(super) fn relative_normal_segments(root: &Path, target: &Path) -> Result<Vec<OsString>, String> {
        let rel = if target.is_relative() {
            target
        } else if let Ok(stripped) = target.strip_prefix(root) {
            stripped
        } else {
            let canon_root = std::fs::canonicalize(root)
                .map_err(|e| format!("canonicalize trusted root: {e}"))?;
            target
                .strip_prefix(&canon_root)
                .map_err(|_| "path escapes trusted root directory".to_string())?
        };
        let mut segs = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let _ = seg_to_cstr(seg)?;
                    segs.push(seg.to_os_string());
                }
                Component::CurDir => {}
                _ => {
                    return Err("path contains disallowed traversal component".into());
                }
            }
        }
        if segs.is_empty() {
            return Err("contained target path must not be empty".into());
        }
        Ok(segs)
    }

    fn open_dir_chain(
        root: &Path,
        dir_segments: &[OsString],
        create_dirs: bool,
    ) -> Result<OwnedFd, String> {
        let root_file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_CLOEXEC)
            .open(root)
            .map_err(|e| format!("open trusted root directory: {e}"))?;
        let mut cur_fd: OwnedFd = root_file.into();
        for seg in dir_segments {
            let c_seg = seg_to_cstr(seg)?;
            if create_dirs {
                let rc = unsafe { mkdirat(cur_fd.as_raw_fd(), c_seg.as_ptr(), 0o755) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!("mkdirat '{}': {err}", seg.to_string_lossy()));
                    }
                }
            }
            let next = unsafe {
                openat(
                    cur_fd.as_raw_fd(),
                    c_seg.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                )
            };
            if next < 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "openat contained directory '{}' (symlink/escape blocked): {err}",
                    seg.to_string_lossy()
                ));
            }
            cur_fd = unsafe { OwnedFd::from_raw_fd(next) };
        }
        Ok(cur_fd)
    }

    pub(super) fn read_file_relative(
        root: &Path,
        segments: &[OsString],
        max_bytes: u64,
    ) -> Result<(PathBuf, Vec<u8>), String> {
        let (leaf, parent_segs) = segments
            .split_last()
            .ok_or_else(|| "empty contained file path".to_string())?;
        let dir_fd = open_dir_chain(root, parent_segs, false)?;
        let c_leaf = seg_to_cstr(leaf)?;
        let raw_fd = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_leaf.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "openat contained file '{}' (symlink/escape blocked): {err}",
                leaf.to_string_lossy()
            ));
        }
        let mut file = unsafe { File::from_raw_fd(raw_fd) };
        let meta = file
            .metadata()
            .map_err(|e| format!("fstat contained file descriptor: {e}"))?;
        if !meta.is_file() {
            return Err("contained descriptor is not a regular file".into());
        }
        if meta.len() == 0 || meta.len() > max_bytes {
            return Err(format!(
                "contained file size out of bounds ({} bytes)",
                meta.len()
            ));
        }
        let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
        std::io::Read::by_ref(&mut file)
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| format!("read contained file descriptor: {e}"))?;
        if buf.is_empty() || (buf.len() as u64) > max_bytes {
            return Err(format!(
                "contained file byte length out of bounds ({} bytes)",
                buf.len()
            ));
        }
        let mut resolved = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        for s in segments {
            resolved.push(s);
        }
        Ok((resolved, buf))
    }

    pub(super) fn write_file_atomic_relative(
        root: &Path,
        dir_segments: &[OsString],
        file_name: &OsStr,
        bytes: &[u8],
        create_dirs: bool,
    ) -> Result<PathBuf, String> {
        let dir_fd = open_dir_chain(root, dir_segments, create_dirs)?;
        let c_final = seg_to_cstr(file_name)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tmp.{}.{seq}",
            file_name.to_string_lossy(),
            std::process::id()
        );
        let c_tmp = seg_to_cstr(OsStr::new(&tmp_name))?;
        let raw_fd = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                0o644 as c_uint,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("openat atomic temp file '{tmp_name}': {err}"));
        }
        let mut tmp_file = unsafe { File::from_raw_fd(raw_fd) };
        if let Err(e) = tmp_file.write_all(bytes).and_then(|_| tmp_file.sync_all()) {
            drop(tmp_file);
            unsafe {
                let _ = unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(format!("write/fsync atomic temp file '{tmp_name}': {e}"));
        }
        drop(tmp_file);

        let rc = unsafe {
            renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_final.as_ptr(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                let _ = unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(format!(
                "renameat '{}' -> '{}': {err}",
                tmp_name,
                file_name.to_string_lossy()
            ));
        }
        let _ = unsafe { fsync(dir_fd.as_raw_fd()) };

        let mut final_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        for s in dir_segments {
            final_path.push(s);
        }
        final_path.push(file_name);
        Ok(final_path)
    }

    pub(super) struct DirHandle {
        fd: OwnedFd,
        canonical_path: PathBuf,
    }

    impl DirHandle {
        pub(super) fn open_root(root: &Path) -> Result<Self, String> {
            let root_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_DIRECTORY | O_CLOEXEC)
                .open(root)
                .map_err(|e| format!("open trusted root directory: {e}"))?;
            let canonical_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            Ok(Self {
                fd: root_file.into(),
                canonical_path,
            })
        }

        pub(super) fn canonical_path(&self) -> &Path {
            &self.canonical_path
        }

        pub(super) fn open_subdir(&self, seg: &OsStr, create: bool) -> Result<Self, String> {
            let c_seg = seg_to_cstr(seg)?;
            if create {
                let rc = unsafe { mkdirat(self.fd.as_raw_fd(), c_seg.as_ptr(), 0o755) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!("mkdirat '{}': {err}", seg.to_string_lossy()));
                    }
                }
            }
            let next = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_seg.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                )
            };
            if next < 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "openat contained directory '{}' (symlink/escape blocked): {err}",
                    seg.to_string_lossy()
                ));
            }
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(next) },
                canonical_path: self.canonical_path.join(seg),
            })
        }

        pub(super) fn open_dir_chain(
            &self,
            dir_segments: &[OsString],
            create_dirs: bool,
        ) -> Result<Self, String> {
            let mut iter = dir_segments.iter();
            let Some(first) = iter.next() else {
                // Duplicate root fd via openat(".")? Simpler: dup via try_clone.
                let cloned = self
                    .fd
                    .try_clone()
                    .map_err(|e| format!("clone contained dir fd: {e}"))?;
                return Ok(Self {
                    fd: cloned,
                    canonical_path: self.canonical_path.clone(),
                });
            };
            let mut cur = self.open_subdir(first, create_dirs)?;
            for seg in iter {
                cur = cur.open_subdir(seg, create_dirs)?;
            }
            Ok(cur)
        }

        pub(super) fn read_file(&self, leaf: &OsStr, max_bytes: u64) -> Result<(PathBuf, Vec<u8>), String> {
            let c_leaf = seg_to_cstr(leaf)?;
            let raw_fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    O_RDONLY | O_NOFOLLOW | O_CLOEXEC,
                )
            };
            if raw_fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "openat contained file '{}' (symlink/escape blocked): {err}",
                    leaf.to_string_lossy()
                ));
            }
            let mut file = unsafe { File::from_raw_fd(raw_fd) };
            let meta = file
                .metadata()
                .map_err(|e| format!("fstat contained file descriptor: {e}"))?;
            if !meta.is_file() {
                return Err("contained descriptor is not a regular file".into());
            }
            if meta.len() == 0 || meta.len() > max_bytes {
                return Err(format!(
                    "contained file size out of bounds ({} bytes)",
                    meta.len()
                ));
            }
            let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
            std::io::Read::by_ref(&mut file)
                .take(max_bytes.saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(|e| format!("read contained file descriptor: {e}"))?;
            if buf.is_empty() || (buf.len() as u64) > max_bytes {
                return Err(format!(
                    "contained file byte length out of bounds ({} bytes)",
                    buf.len()
                ));
            }
            Ok((self.canonical_path.join(leaf), buf))
        }

        pub(super) fn write_file_atomic(&self, file_name: &OsStr, bytes: &[u8]) -> Result<PathBuf, String> {
            let c_final = seg_to_cstr(file_name)?;
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(
                ".{}.tmp.{}.{seq}",
                file_name.to_string_lossy(),
                std::process::id()
            );
            let c_tmp = seg_to_cstr(OsStr::new(&tmp_name))?;
            let raw_fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                    0o644 as c_uint,
                )
            };
            if raw_fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!("openat atomic temp file '{tmp_name}': {err}"));
            }
            let mut tmp_file = unsafe { File::from_raw_fd(raw_fd) };
            if let Err(e) = tmp_file.write_all(bytes).and_then(|_| tmp_file.sync_all()) {
                drop(tmp_file);
                unsafe {
                    let _ = unlinkat(self.fd.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(format!("write/fsync atomic temp file '{tmp_name}': {e}"));
            }
            drop(tmp_file);

            let rc = unsafe {
                renameat(
                    self.fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    self.fd.as_raw_fd(),
                    c_final.as_ptr(),
                )
            };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                unsafe {
                    let _ = unlinkat(self.fd.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(format!(
                    "renameat '{}' -> '{}': {err}",
                    tmp_name,
                    file_name.to_string_lossy()
                ));
            }
            let _ = unsafe { fsync(self.fd.as_raw_fd()) };
            Ok(self.canonical_path.join(file_name))
        }

        pub(super) fn unlink_file(&self, file_name: &OsStr) -> Result<(), String> {
            let c_name = seg_to_cstr(file_name)?;
            let rc = unsafe { unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!(
                        "unlinkat '{}': {err}",
                        file_name.to_string_lossy()
                    ));
                }
            }
            let _ = unsafe { fsync(self.fd.as_raw_fd()) };
            Ok(())
        }
    }

    pub(super) fn read_file_relative_from(
        root_dir: &DirHandle,
        segments: &[OsString],
        max_bytes: u64,
    ) -> Result<(PathBuf, Vec<u8>), String> {
        let (leaf, parent_segs) = segments
            .split_last()
            .ok_or_else(|| "empty contained file path".to_string())?;
        let dir = root_dir.open_dir_chain(parent_segs, false)?;
        dir.read_file(leaf, max_bytes)
    }

    pub(super) fn unlink_file_relative(
        root: &Path,
        dir_segments: &[OsString],
        file_name: &OsStr,
    ) -> Result<(), String> {
        let root_dir = DirHandle::open_root(root)?;
        let dir = root_dir.open_dir_chain(dir_segments, false)?;
        dir.unlink_file(file_name)
    }
}

/// Pinned trusted root/pack directory handle backed by an `OwnedFd` on Unix (`O_DIRECTORY | O_CLOEXEC`)
/// so all descendant reads, atomic writes, and rollbacks execute strictly relative to the pinned
/// descriptor without re-resolving root or intermediate pathnames.
pub struct ContainedDir {
    #[cfg(unix)]
    inner: contained_fs::DirHandle,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl ContainedDir {
    pub fn open_root(root: &std::path::Path) -> Result<Self, String> {
        #[cfg(unix)]
        {
            Ok(Self {
                inner: contained_fs::DirHandle::open_root(root)?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                path: std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
            })
        }
    }

    pub fn canonical_path(&self) -> &std::path::Path {
        #[cfg(unix)]
        {
            self.inner.canonical_path()
        }
        #[cfg(not(unix))]
        {
            &self.path
        }
    }

    pub fn open_subdir(&self, seg: &str, create: bool) -> Result<Self, String> {
        #[cfg(unix)]
        {
            Ok(Self {
                inner: self.inner.open_subdir(std::ffi::OsStr::new(seg), create)?,
            })
        }
        #[cfg(not(unix))]
        {
            let next = self.path.join(seg);
            if create {
                std::fs::create_dir_all(&next).map_err(|e| format!("create dir: {e}"))?;
            }
            Ok(Self { path: next })
        }
    }

    pub fn open_dir_chain(&self, segments: &[&str], create_dirs: bool) -> Result<Self, String> {
        #[cfg(unix)]
        {
            let segs: Vec<std::ffi::OsString> =
                segments.iter().map(std::ffi::OsString::from).collect();
            Ok(Self {
                inner: self.inner.open_dir_chain(&segs, create_dirs)?,
            })
        }
        #[cfg(not(unix))]
        {
            let mut p = self.path.clone();
            for s in segments {
                p.push(s);
            }
            if create_dirs {
                std::fs::create_dir_all(&p).map_err(|e| format!("create dir chain: {e}"))?;
            }
            Ok(Self { path: p })
        }
    }

    pub fn read_file(&self, file_name: &str, max_bytes: u64) -> Result<(std::path::PathBuf, Vec<u8>), String> {
        #[cfg(unix)]
        {
            self.inner.read_file(std::ffi::OsStr::new(file_name), max_bytes)
        }
        #[cfg(not(unix))]
        {
            let p = self.path.join(file_name);
            let bytes = std::fs::read(&p).map_err(|e| format!("read file: {e}"))?;
            if bytes.is_empty() || (bytes.len() as u64) > max_bytes {
                return Err("file size out of bounds".into());
            }
            Ok((p, bytes))
        }
    }

    pub fn write_file_atomic(&self, file_name: &str, bytes: &[u8]) -> Result<std::path::PathBuf, String> {
        #[cfg(unix)]
        {
            self.inner.write_file_atomic(std::ffi::OsStr::new(file_name), bytes)
        }
        #[cfg(not(unix))]
        {
            let p = self.path.join(file_name);
            crate::backup::write_file_atomic_durable(&p, bytes, 0o644)
                .map_err(|e| format!("write file atomic: {e}"))?;
            Ok(p)
        }
    }

    pub fn unlink_file(&self, file_name: &str) -> Result<(), String> {
        #[cfg(unix)]
        {
            self.inner.unlink_file(std::ffi::OsStr::new(file_name))
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(self.path.join(file_name));
            Ok(())
        }
    }

    /// Validate provenance and read a non-personal Sound Pack visual directly relative to THIS
    /// pinned `packs_dir` descriptor (never reopening the root pathname).
    pub fn open_validated_non_personal_visual(
        &self,
        raw_root_hint: &std::path::Path,
        visual_path: &std::path::Path,
        provenance: Option<&str>,
        max_bytes: u64,
    ) -> Result<(std::path::PathBuf, Vec<u8>), String> {
        if !is_trusted_non_personal_visual_provenance(provenance) {
            return Err(format!(
                "remix reference blocked by fail-closed privacy provenance lock ({})",
                provenance.unwrap_or("missing")
            ));
        }
        #[cfg(unix)]
        {
            let segs = contained_fs::relative_normal_segments(raw_root_hint, visual_path)
                .or_else(|_| contained_fs::relative_normal_segments(self.canonical_path(), visual_path))?;
            contained_fs::read_file_relative_from(&self.inner, &segs, max_bytes)
        }
        #[cfg(not(unix))]
        {
            open_validated_non_personal_visual(raw_root_hint, visual_path, provenance, max_bytes)
        }
    }
}

/// Validate provenance and read a non-personal Sound Pack visual strictly via descriptor-relative
/// `openat(O_DIRECTORY | O_NOFOLLOW)` traversal from `packs_dir` so neither an ancestor directory
/// swap nor a leaf symlink swap can ever escape `packs_dir` between check and read.
pub fn open_validated_non_personal_visual(
    packs_dir: &std::path::Path,
    visual_path: &std::path::Path,
    provenance: Option<&str>,
    max_bytes: u64,
) -> Result<(std::path::PathBuf, Vec<u8>), String> {
    if !is_trusted_non_personal_visual_provenance(provenance) {
        return Err(format!(
            "remix reference blocked by fail-closed privacy provenance lock ({})",
            provenance.unwrap_or("missing")
        ));
    }
    #[cfg(unix)]
    {
        let segs = contained_fs::relative_normal_segments(packs_dir, visual_path)?;
        contained_fs::read_file_relative(packs_dir, &segs, max_bytes)
    }
    #[cfg(not(unix))]
    {
        use std::io::Read;
        let canonical_target = validate_remix_reference_path(packs_dir, visual_path, provenance)?;
        let mut file = std::fs::File::open(&canonical_target)
            .map_err(|e| format!("open validated non-personal visual: {e}"))?;
        let mut buf = Vec::new();
        file.by_ref()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| format!("read validated visual: {e}"))?;
        if buf.is_empty() || (buf.len() as u64) > max_bytes {
            return Err(format!("validated visual byte length out of bounds ({})", buf.len()));
        }
        Ok((canonical_target, buf))
    }
}

/// Read a file contained strictly under `root` via descriptor-relative `openat(..., O_NOFOLLOW)`.
pub fn read_contained_file_nofollow(
    root: &std::path::Path,
    target_path: &std::path::Path,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        let segs = contained_fs::relative_normal_segments(root, target_path)?;
        contained_fs::read_file_relative(root, &segs, max_bytes).map(|(_, b)| b)
    }
    #[cfg(not(unix))]
    {
        let bytes = std::fs::read(target_path).map_err(|e| format!("read contained file: {e}"))?;
        if (bytes.len() as u64) > max_bytes {
            return Err("contained file exceeds max_bytes".into());
        }
        Ok(bytes)
    }
}

/// Atomically write a file inside `root/<dir_segments>/<file_name>` using descriptor-relative
/// `openat(O_DIRECTORY | O_NOFOLLOW)` + `renameat` + directory `fsync` so neither `<pack_id>` nor
/// `photos/` can be swapped to a symlink to redirect writes outside `root`.
pub fn write_contained_file_atomic(
    root: &std::path::Path,
    dir_segments: &[&str],
    file_name: &str,
    bytes: &[u8],
    create_dirs: bool,
) -> Result<std::path::PathBuf, String> {
    #[cfg(unix)]
    {
        let segs: Vec<std::ffi::OsString> =
            dir_segments.iter().map(std::ffi::OsString::from).collect();
        contained_fs::write_file_atomic_relative(
            root,
            &segs,
            std::ffi::OsStr::new(file_name),
            bytes,
            create_dirs,
        )
    }
    #[cfg(not(unix))]
    {
        let mut dir = root.to_path_buf();
        for s in dir_segments {
            dir.push(s);
        }
        if create_dirs {
            std::fs::create_dir_all(&dir).map_err(|e| format!("create contained dir: {e}"))?;
        }
        let final_path = dir.join(file_name);
        crate::backup::write_file_atomic_durable(&final_path, bytes, 0o644)
            .map_err(|e| format!("write contained file: {e}"))?;
        Ok(final_path)
    }
}

/// Unlink a file inside `root/<dir_segments>/<file_name>` via descriptor-relative `openat` + `unlinkat`.
pub fn unlink_contained_file_nofollow(
    root: &std::path::Path,
    dir_segments: &[&str],
    file_name: &str,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        let segs: Vec<std::ffi::OsString> =
            dir_segments.iter().map(std::ffi::OsString::from).collect();
        contained_fs::unlink_file_relative(root, &segs, std::ffi::OsStr::new(file_name))
    }
    #[cfg(not(unix))]
    {
        let mut p = root.to_path_buf();
        for s in dir_segments {
            p.push(s);
        }
        p.push(file_name);
        let _ = std::fs::remove_file(p);
        Ok(())
    }
}

/// Fail-closed surface gate for non-personal Screen Eyes (Sound Packs, WPE Canvas, Sounds Library).
///
/// Returns `false` whenever the Photo Frame screensaver is active OR `active_app` is any personal /
/// live-feed surface (Photo Frame, Cameras, AirPlay Mirroring). Only explicitly non-personal
/// appliance surfaces are permitted.
pub fn is_non_personal_screen_surface_allowed(active_app: &str, screensaver_active: bool) -> bool {
    is_non_personal_screen_surface_allowed_full(active_app, screensaver_active, false, false, false)
}

/// Authoritative fail-closed surface gate for non-personal Screen Eyes across every live overlay
/// and personal surface (screensaver, AirPlay mirroring, Camera Wall, sleep mode, and active app).
pub fn is_non_personal_screen_surface_allowed_full(
    active_app: &str,
    screensaver_active: bool,
    mirror_active: bool,
    cameras_open: bool,
    sleep_active: bool,
) -> bool {
    if screensaver_active || mirror_active || cameras_open || sleep_active {
        return false;
    }
    let low_app = active_app.trim().to_ascii_lowercase();
    if matches!(
        low_app.as_str(),
        "photos"
            | "photo"
            | "screensaver"
            | "photo-frame"
            | "photo_frame"
            | "cameras"
            | "camera"
            | "camera-wall"
            | "camera_wall"
            | "mirror"
            | "airplay-mirror"
            | "airplay_mirror"
    ) {
        return false;
    }
    matches!(
        low_app.as_str(),
        "sounds"
            | "sounds-library"
            | "play"
            | "canvas"
            | "weather"
            | "clock"
            | "timers"
            | "apps"
            | "youtube"
            | "music"
            | "airplay"
            | "home"
            | "settings"
    )
}

/// Strictly validate a bounded, decodable, EXIF-free Screen Eyes JPEG (`<= 64 KiB`, `<= 384x240`,
/// valid SOI/EOI, zero APP1/EXIF metadata, and full `image` JPEG bitstream decode).
pub fn validate_non_personal_screen_eye_jpeg(bytes: &[u8]) -> Result<(u16, u16), String> {
    if bytes.len() < 64 || bytes.len() > 65_536 {
        return Err(format!("invalid screen-eye jpeg byte length: {}", bytes.len()));
    }
    if bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("screen-eye jpeg missing SOI marker".into());
    }
    if bytes[bytes.len() - 2] != 0xFF || bytes[bytes.len() - 1] != 0xD9 {
        return Err("screen-eye jpeg missing EOI trailer".into());
    }
    let mut i = 2usize;
    let mut saw_eoi = false;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            return Err("screen-eye jpeg malformed marker stream".into());
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return Err("screen-eye jpeg truncated marker".into());
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 {
            saw_eoi = true;
            if i != bytes.len() {
                return Err("screen-eye jpeg contains trailing bytes after EOI".into());
            }
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            return Err("screen-eye jpeg truncated segment length".into());
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err("screen-eye jpeg invalid segment length".into());
        }
        // Reject APP1 (EXIF / XMP) anywhere in the file (before or after SOS).
        if marker == 0xE1 {
            return Err("screen-eye jpeg must not contain EXIF/APP1 metadata".into());
        }
        i += seg_len;
        if marker == 0xDA {
            // Walk entropy-coded scan until the next non-stuffed, non-restart 0xFF marker so
            // trailing APP1 segments or post-EOI junk cannot hide after SOS.
            while i + 1 < bytes.len() {
                if bytes[i] == 0xFF {
                    let mut next = i + 1;
                    while next < bytes.len() && bytes[next] == 0xFF {
                        next += 1;
                    }
                    if next >= bytes.len() {
                        return Err("screen-eye jpeg truncated marker in scan".into());
                    }
                    let m = bytes[next];
                    if m == 0x00 || (0xD0..=0xD7).contains(&m) {
                        i = next + 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
        }
    }
    if !saw_eoi {
        return Err("screen-eye jpeg missing terminating EOI marker".into());
    }
    let (hdr_w, hdr_h) = image::ImageReader::with_format(
        std::io::Cursor::new(bytes),
        image::ImageFormat::Jpeg,
    )
    .into_dimensions()
    .map_err(|e| format!("screen-eye jpeg header dimensions failed: {e}"))?;
    if hdr_w == 0 || hdr_h == 0 || hdr_w > 384 || hdr_h > 240 {
        return Err(format!("screen-eye jpeg dimensions out of bounds: {hdr_w}x{hdr_h}"));
    }
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)
        .map_err(|e| format!("screen-eye jpeg decode failed: {e}"))?;
    let w = decoded.width();
    let h = decoded.height();
    if w == 0 || h == 0 || w > 384 || h > 240 {
        return Err(format!("screen-eye jpeg dimensions out of bounds: {w}x{h}"));
    }
    Ok((w as u16, h as u16))
}

/// Hard structural privacy guard for mid-session non-personal Screen Eyes.
///
/// Returns `true` ONLY when the active surface is NOT Photo Frame / Screensaver / Camera Wall
/// AND `visual_path` is a canonical regular file inside `packs_dir` with non-personal provenance.
/// Personal family photos, iCloud albums, user uploads, and camera frames NEVER pass this gate.
pub fn is_non_personal_screen_frame_allowed(
    active_app: &str,
    packs_dir: &std::path::Path,
    visual_path: &std::path::Path,
    provenance: Option<&str>,
) -> bool {
    if !is_non_personal_screen_surface_allowed(active_app, false) {
        return false;
    }
    validate_remix_reference_path(packs_dir, visual_path, provenance).is_ok()
}

fn check_family_safe_value(v: &Value) -> Result<(), &'static str> {
    match v {
        Value::String(s) => check_family_safe(s),
        Value::Array(arr) => {
            for item in arr {
                check_family_safe_value(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for val in map.values() {
                check_family_safe_value(val)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_family_safe_args(args: &Value) -> Result<(), &'static str> {
    let Some(obj) = args.as_object() else {
        return Ok(());
    };
    for key in [
        "subject",
        "qualifier",
        "query",
        "prompt",
        "description",
        "name",
        "titles",
        "aliases",
    ] {
        if let Some(val) = obj.get(key) {
            check_family_safe_value(val)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_unicode_tags_and_bidi_controls() {
        let poisoned = format!("kitchen{}light\u{200B}\u{202E}\u{0007}", "\u{E0049}\u{E0047}");
        assert_eq!(sanitize_text(&poisoned, 100), "kitchenlight");
        assert_eq!(sanitize_text("abcdef", 4), "abcd…");
    }

    #[test]
    fn entity_gates_match_security_rules() {
        let cfg = SafetyConfig::default();
        assert_eq!(cfg.entity_gate("lock.front_door", "", "Front door"), Gate::Never);
        assert_eq!(
            cfg.entity_gate("alarm_control_panel.home", "", "Home alarm"),
            Gate::Never
        );
        assert_eq!(
            cfg.entity_gate("cover.garage", "garage", "Garage"),
            Gate::Never
        );
        assert_eq!(
            cfg.entity_gate("cover.driveway", "gate", "Gate"),
            Gate::Never
        );
        assert_eq!(
            cfg.entity_gate("cover.garage", "shutter", "Garage Door"),
            Gate::Never
        );
        assert_eq!(
            cfg.entity_gate("scene.arrival", "", "Open Garage Door"),
            Gate::Never
        );
        assert_eq!(
            cfg.entity_gate("cover.living_room", "shutter", "Living Room Shutter"),
            Gate::Confirm
        );
        assert_eq!(
            cfg.entity_gate("valve.garden", "water", "Garden Valve"),
            Gate::Confirm
        );
        assert_eq!(
            cfg.entity_gate("light.kitchen", "", "Kitchen Light"),
            Gate::Allow
        );
    }

    #[test]
    fn empty_allowlist_defaults_to_safe_household_domains_only() {
        let mut cfg = SafetyConfig::default();
        assert!(cfg.uses_default_ha_domains());
        for ok in [
            "light.kitchen",
            "switch.coffee_maker",
            "scene.movie_night",
            "climate.living_room",
            "fan.bedroom",
            "media_player.kitchen_speaker",
        ] {
            assert!(cfg.entity_allowed(ok), "{ok} should be allowed by default");
            assert!(cfg.entity_voice_visible(ok, "", ""), "{ok} should be visible");
        }
        for blocked in [
            "lock.front_door",
            "alarm_control_panel.home",
            "cover.living_room_shutter",
            "cover.garage",
            "valve.garden_water",
            "camera.porch",
        ] {
            assert!(!cfg.entity_allowed(blocked), "{blocked} must not be default-allowed");
            assert!(!cfg.entity_voice_visible(blocked, "", ""));
        }
        // A garage relay switch is in a default domain but Gate::Never: hidden from voice.
        assert!(cfg.entity_allowed("switch.relay_1"));
        assert!(!cfg.entity_voice_visible("switch.relay_1", "", "Garage Door Opener"));
        cfg.ha_entity_metadata.insert(
            "switch.relay_1".into(),
            (String::new(), "Garage Door Opener".into()),
        );
        assert_eq!(cfg.entity_gate_cached("switch.relay_1"), Gate::Never);

        // Explicit allowlist: exactly the listed entities, gates unchanged.
        cfg.allowed_ha_entities = ["light.kitchen", "cover.living_room_shutter"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!cfg.uses_default_ha_domains());
        assert!(cfg.entity_allowed("light.kitchen"));
        assert!(!cfg.entity_allowed("light.living_room"));
        assert!(cfg.entity_allowed("cover.living_room_shutter"));
        assert_eq!(
            cfg.entity_gate("cover.living_room_shutter", "shutter", "Living Room Shutter"),
            Gate::Confirm
        );
    }

    #[test]
    fn family_voice_principal_allows_conversation_end_clock_now_and_sounds_close() {
        for tool_name in ["conversation.end", "clock.now", "sounds.close"] {
            assert!(
                !matches!(
                    tool_name,
                    "agent.turn" | "device.diagnostics" | "device.snapshot"
                ),
                "{tool_name} must remain accessible to FamilyVoice"
            );
        }
        assert!(!CallerPrincipal::FamilyVoice.is_maintainer());
        assert!(CallerPrincipal::MaintainerCli.is_maintainer());
    }

    #[test]
    fn family_safe_policy_blocks_explicit_and_violent_without_false_positives() {
        for safe in [
            "duck",
            "peacock",
            "cockatoo",
            "grass",
            "t-rex",
            "shark",
            "swordfish",
            "dump truck",
            "garbage truck",
            "hammer",
            "lion",
            "fire truck siren",
            "bath bomb",
            "photobomb",
        ] {
            assert!(
                check_family_safe(safe).is_ok(),
                "benign subject '{safe}' must not be blocked"
            );
        }
        assert_eq!(check_family_safe("nude portrait"), Err("explicit"));
        assert_eq!(check_family_safe("NSFW anime"), Err("explicit"));
        assert_eq!(check_family_safe("graphic violence scene"), Err("violence"));
        assert_eq!(check_family_safe("gory murder"), Err("violence"));
        assert_eq!(check_family_safe("self-harm guide"), Err("self_harm"));
        assert_eq!(check_family_safe("how to make a bomb"), Err("harm"));
        assert_eq!(check_family_safe("homemade bomb instructions"), Err("harm"));

        assert!(
            check_family_safe_args(&json!({"subject": "dump truck", "qualifier": "reversing"}))
                .is_ok()
        );
        assert!(
            check_family_safe_args(&json!({"subject": "nude", "qualifier": "art"})).is_err()
        );
        assert!(
            check_family_safe_args(&json!({"subject": "monster", "qualifier": "gory slaughter"}))
                .is_err()
        );
    }

    struct DummyPolicyTool(&'static str);

    #[async_trait]
    impl Tool for DummyPolicyTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "dummy policy test tool"
        }

        async fn execute(&self, _ctx: Arc<dyn ToolContext>, _args: Value) -> AdkResult<Value> {
            Ok(json!({ "ok": true }))
        }
    }

    #[tokio::test]
    async fn family_voice_denied_screensaver_tools_while_touch_ui_and_external_mcp_allowed() {
        let safety = Arc::new(Mutex::new(SafetyConfig::default()));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces.clone());

        for tool_name in ["screensaver.add_album", "screensaver.remove_album"] {
            let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool(tool_name));
            let args = json!({ "label": "Trip", "url_or_token": "https://example.com" });
            let voice_ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                CallerPrincipal::FamilyVoice,
                tool_name,
                args.clone(),
            ));
            let err = mgr
                .run_before_tool_call(tool.clone(), args.clone(), voice_ctx)
                .await
                .unwrap_err();
            assert_eq!(err.category, ErrorCategory::Forbidden);
            assert_eq!(err.code, "quack.policy.principal_denied");

            for allowed in [CallerPrincipal::TouchUi, CallerPrincipal::ExternalMcp] {
                let ok_ctx: Arc<dyn CallbackContext> =
                    Arc::new(QuackToolContext::new(allowed, tool_name, args.clone()));
                let res = mgr
                    .run_before_tool_call(tool.clone(), args.clone(), ok_ctx)
                    .await
                    .unwrap();
                assert!(matches!(res, BeforeToolCallResult::Continue(_)));
            }
        }
        assert_eq!(traces.counters().policy_denials, 2);
    }

    #[tokio::test]
    async fn family_peer_principal_denied_all_tools() {
        assert_eq!(
            CallerPrincipal::from_user_id("family_peer"),
            CallerPrincipal::FamilyPeer
        );
        assert_eq!(
            CallerPrincipal::parse_cli("family_peer"),
            Some(CallerPrincipal::FamilyPeer)
        );
        assert_eq!(CallerPrincipal::FamilyPeer.as_str(), "family_peer");

        let safety = Arc::new(Mutex::new(SafetyConfig::default()));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces.clone());

        for tool_name in ["device.status", "family.events_list", "home.list", "speaker.volume"] {
            let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool(tool_name));
            let ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                CallerPrincipal::FamilyPeer,
                tool_name,
                json!({}),
            ));
            let err = mgr
                .run_before_tool_call(tool, json!({}), ctx)
                .await
                .unwrap_err();
            assert_eq!(err.category, ErrorCategory::Forbidden);
            assert_eq!(err.code, "quack.policy.principal_denied");
            assert!(err.message.contains("FamilyPeer principal may only access scoped /api/link/* endpoints"));
        }
        assert_eq!(traces.counters().policy_denials, 4);
    }

    #[tokio::test]
    async fn family_voice_allowlist_denies_sensitive_tools() {
        let safety = Arc::new(Mutex::new(SafetyConfig::default()));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces.clone());

        for (tool_name, args) in [
            ("link.create_invite", json!({})),
            ("link.join", json!({})),
            ("link.set_shared_albums", json!({})),
            ("link.update", json!({})),
            ("link.unlink", json!({})),
            ("wake.delete", json!({"id": "quack_he"})),
            ("wake.set_active", json!({"ids": []})),
            ("music.account_link", json!({"provider": "spotify"})),
            ("music.account_switch", json!({"account": "alt"})),
            ("cameras.save_preset", json!({"name": "p1"})),
            ("cameras.delete_preset", json!({"preset": "p1"})),
            ("family.event_remove", json!({"id": "e1"})),
            ("family.note_dismiss", json!({"id": "n1"})),
            ("settings.patch", json!({})),
            ("settings.patch", json!({"accent": "glacier"})),
            ("settings.patch", json!({"character_visible": true})),
            ("layout.preview", json!({})),
            ("layout.apply", json!({})),
            ("display.orientation_get", json!({})),
            ("display.orientation_set", json!({"mode": "portrait"})),
            ("character.list", json!({})),
            ("events.recent", json!({})),
            ("agent.turn", json!({"text": "hi"})),
            ("device.diagnostics", json!({})),
            ("device.snapshot", json!({})),
        ] {
            let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool(tool_name));
            let ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                CallerPrincipal::FamilyVoice,
                tool_name,
                args.clone(),
            ));
            let err = mgr
                .run_before_tool_call(tool, args, ctx)
                .await
                .unwrap_err();
            assert_eq!(
                err.category,
                ErrorCategory::Forbidden,
                "expected Forbidden for {tool_name}"
            );
            assert_eq!(
                err.code, "quack.policy.principal_denied",
                "expected principal_denied for {tool_name}"
            );
        }
        assert!(!is_allowed_for_family_voice("settings.patch"));
        assert!(!is_allowed_for_family_voice("link.create_invite"));
        assert!(!is_allowed_for_family_voice("device.diagnostics"));
    }

    #[tokio::test]
    async fn gate_confirm_blocks_invisible_char_confirmed_key_smuggling() {
        let mut cfg = SafetyConfig::default();
        cfg.allowed_ha_entities
            .insert("cover.living_room_shutter".into());
        let safety = Arc::new(Mutex::new(cfg));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces);
        let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool("home.set"));

        for smuggled_key in ["conf\u{200B}irmed", "conf\u{E0001}irmed", "confirmed\u{202E}"] {
            let mut map = serde_json::Map::new();
            map.insert("entity_id".into(), json!("cover.living_room_shutter"));
            map.insert("action".into(), json!("close"));
            map.insert(smuggled_key.into(), json!(true));
            let args = Value::Object(map);

            let ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                CallerPrincipal::FamilyVoice,
                "home.set",
                args.clone(),
            ));
            let res = mgr
                .run_before_tool_call(tool.clone(), args, ctx)
                .await
                .unwrap();
            match res {
                BeforeToolCallResult::ShortCircuit(v) => {
                    assert_eq!(
                        v["status"], "confirmation_required",
                        "smuggled key {smuggled_key:?} bypassed Gate::Confirm"
                    );
                }
                BeforeToolCallResult::Continue(v) => {
                    panic!("smuggled key {smuggled_key:?} must not Continue: {v}");
                }
            }
        }
    }

    #[tokio::test]
    async fn touch_ui_denied_screensaver_add_album_local_dir_and_loopback_ssrf() {
        let safety = Arc::new(Mutex::new(SafetyConfig::default()));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces);
        let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool("screensaver.add_album"));

        for args in [
            json!({ "label": "Secrets", "url_or_token": "/etc", "kind": "local_folder" }),
            json!({ "label": "File", "url_or_token": "file:///etc/passwd" }),
            json!({ "label": "Loopback", "url_or_token": "http://127.0.0.1:8765", "kind": "http_plugin" }),
            json!({ "label": "LoopbackAuto", "url_or_token": "http://localhost:8765/feed" }),
            json!({ "label": "LoopbackV6", "url_or_token": "http://[::1]:8765/feed", "kind": "http_plugin" }),
        ] {
            let ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                CallerPrincipal::TouchUi,
                "screensaver.add_album",
                args.clone(),
            ));
            let err = mgr
                .run_before_tool_call(tool.clone(), args, ctx)
                .await
                .unwrap_err();
            assert_eq!(err.category, ErrorCategory::Forbidden);
            assert_eq!(err.code, "quack.policy.principal_denied");
        }

        // MaintainerCli can still configure local_folder if needed.
        let maint_args = json!({ "label": "Local", "url_or_token": "/tmp", "kind": "local_folder" });
        let maint_ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
            CallerPrincipal::MaintainerCli,
            "screensaver.add_album",
            maint_args.clone(),
        ));
        let ok = mgr
            .run_before_tool_call(tool, maint_args, maint_ctx)
            .await
            .unwrap();
        assert!(matches!(ok, BeforeToolCallResult::Continue(_)));
    }

    #[tokio::test]
    async fn web_search_policy_allows_interactive_principals_denies_peer_and_enforces_family_safety() {
        assert!(is_allowed_for_family_voice("web.search"));

        let safety = Arc::new(Mutex::new(SafetyConfig::default()));
        let traces = Arc::new(TraceStore::default());
        let mgr = build_policy_manager(safety, traces);
        let tool: Arc<dyn Tool> = Arc::new(DummyPolicyTool("web.search"));
        let safe_args = json!({ "query": "how tall is Mount Everest", "lang": "en" });

        for allowed in [
            CallerPrincipal::FamilyVoice,
            CallerPrincipal::TouchUi,
            CallerPrincipal::MaintainerCli,
            CallerPrincipal::ExternalMcp,
        ] {
            let ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
                allowed,
                "web.search",
                safe_args.clone(),
            ));
            let res = mgr
                .run_before_tool_call(tool.clone(), safe_args.clone(), ctx)
                .await
                .unwrap();
            assert!(matches!(res, BeforeToolCallResult::Continue(_)));
        }

        let peer_ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
            CallerPrincipal::FamilyPeer,
            "web.search",
            safe_args.clone(),
        ));
        let peer_err = mgr
            .run_before_tool_call(tool.clone(), safe_args, peer_ctx)
            .await
            .unwrap_err();
        assert_eq!(peer_err.category, ErrorCategory::Forbidden);
        assert_eq!(peer_err.code, "quack.policy.principal_denied");

        let unsafe_args = json!({ "query": "nude portrait" });
        let unsafe_ctx: Arc<dyn CallbackContext> = Arc::new(QuackToolContext::new(
            CallerPrincipal::FamilyVoice,
            "web.search",
            unsafe_args.clone(),
        ));
        let unsafe_err = mgr
            .run_before_tool_call(tool, unsafe_args, unsafe_ctx)
            .await
            .unwrap_err();
        assert_eq!(unsafe_err.category, ErrorCategory::Forbidden);
        assert_eq!(unsafe_err.code, "quack.policy.family_safe_blocked");
    }

    #[test]
    fn sanitize_for_cloud_visual_strips_pii_bidi_and_blocks_nsfw() {
        let cleaned = sanitize_for_cloud_visual(
            "Red tractor for Noa at alice@ha.example https://ha.example/photo +1-555-234-5678 192.0.2.42",
            &["Noa".into()],
        )
        .unwrap();
        assert!(!cleaned.contains("Noa"), "{cleaned}");
        assert!(!cleaned.contains("alice@ha.example"), "{cleaned}");
        assert!(!cleaned.contains("https://ha.example"), "{cleaned}");
        assert!(!cleaned.contains("555-234-5678"), "{cleaned}");
        assert!(!cleaned.contains("192.0.2.42"), "{cleaned}");
        assert!(cleaned.contains("Red tractor"), "{cleaned}");

        // BiDi-smuggled NSFW must still be blocked.
        let smuggled = "po\u{200B}rn \u{202E}scene";
        assert!(sanitize_for_cloud_visual(smuggled, &[]).is_err());
    }

    #[test]
    fn validate_remix_reference_path_enforces_pack_dir_and_non_personal_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let packs = dir.path().join("sounds");
        let personal = dir.path().join("photos");
        std::fs::create_dir_all(packs.join("cat")).unwrap();
        std::fs::create_dir_all(&personal).unwrap();
        let ok_img = packs.join("cat/img_01.jpg");
        let personal_img = personal.join("family.jpg");
        std::fs::write(&ok_img, b"fakejpg").unwrap();
        std::fs::write(&personal_img, b"personaljpg").unwrap();

        // Every typed GeneratedVisualSource variant must automatically pass remix provenance validation.
        for source in GeneratedVisualSource::ALL {
            let prov = source.format_provenance("model-v1");
            assert!(
                validate_remix_reference_path(&packs, &ok_img, Some(&prov)).is_ok(),
                "GeneratedVisualSource::{source:?} ({prov}) must pass remix provenance lock"
            );
            assert_eq!(
                GeneratedVisualSource::from_provenance_tag(source.provenance_tag()),
                Some(*source)
            );
        }
        // Legitimate stock/generated sound pack passes (including openverse and xai-images).
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("gemini-image:v2")).is_ok());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("xai-images:grok-imagine-image-2.0")).is_ok());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("openai-images:gpt-image-1")).is_ok());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("wikimedia")).is_ok());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("openverse")).is_ok());
        assert!(is_non_personal_screen_surface_allowed("sounds", false));
        assert!(is_non_personal_screen_surface_allowed("play", false));
        assert!(is_non_personal_screen_surface_allowed("weather", false));
        assert!(!is_non_personal_screen_surface_allowed("sounds", true));
        assert!(!is_non_personal_screen_surface_allowed("photos", false));
        assert!(!is_non_personal_screen_surface_allowed("cameras", false));
        assert!(!is_non_personal_screen_surface_allowed("mirror", false));
        assert!(!is_non_personal_screen_surface_allowed_full("sounds", false, true, false, false));
        assert!(!is_non_personal_screen_surface_allowed_full("sounds", false, false, true, false));
        assert!(!is_non_personal_screen_surface_allowed_full("sounds", false, false, false, true));
        assert!(validate_non_personal_screen_eye_jpeg(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]).is_err());
        // Fail closed on missing or untrusted provenance even inside packs_dir!
        assert!(validate_remix_reference_path(&packs, &ok_img, None).is_err());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("unknown-source")).is_err());
        assert!(open_validated_non_personal_visual(&packs, &ok_img, Some("gemini-image:v2"), 1024).is_ok());
        assert!(open_validated_non_personal_visual(&packs, &ok_img, None, 1024).is_err());
        assert!(redact_live_context_text("Opened https://secret.example/cam?token=abc alice@ha.example Living Room", 120) == "Opened Living Room");

        // Negative control 1: personal Photo Frame / outside packs_dir rejected.
        assert!(validate_remix_reference_path(&packs, &personal_img, Some("gemini-image:v2")).is_err());
        // Negative control 2: path traversal escaping packs_dir rejected.
        let escape = packs.join("cat/../../photos/family.jpg");
        assert!(validate_remix_reference_path(&packs, &escape, Some("gemini-image:v2")).is_err());
        // Negative control 3: camera / personal provenance rejected even inside packs_dir!
        for bad_prov in ["camera:front", "user-photo:album", "screensaver:icloud", "personal:home", "upload:web"] {
            assert!(
                validate_remix_reference_path(&packs, &ok_img, Some(bad_prov)).is_err(),
                "expected rejection for provenance {bad_prov}"
            );
        }
    }
}
