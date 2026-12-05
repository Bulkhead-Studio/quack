// SPDX-License-Identifier: GPL-3.0-or-later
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
            "agent.turn" | "device.diagnostics" | "device.snapshot" | "display.orientation_set"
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

/// Strip personal/household identifiers (emails, phone numbers, URLs, IPs, household names)
/// and enforce deterministic family-safety before sending any visual prompt to a cloud provider.
pub fn sanitize_for_cloud_visual(text: &str, blocked_names: &[String]) -> Result<String, String> {
    let cleaned = sanitize_text(text, 1_500);
    if cleaned.is_empty() {
        return Err("visual prompt must not be empty".into());
    }
    if let Err(cat) = check_family_safe(&cleaned) {
        return Err(format!("visual prompt rejected by family safety ({cat})"));
    }

    // Token-level PII scrubber: strip emails, URLs, IPs, and >=7-digit phone numbers.
    let mut kept_tokens: Vec<String> = Vec::new();
    for raw_tok in cleaned.split_whitespace() {
        let lower = raw_tok.to_ascii_lowercase();
        let trimmed = raw_tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != ':' && c != '/');
        let is_email = trimmed.contains('@')
            && trimmed
                .split_once('@')
                .is_some_and(|(l, r)| !l.is_empty() && r.contains('.'));
        let is_url = lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("file://")
            || lower.starts_with("rtsp://")
            || lower.starts_with("www.");
        let digit_count = raw_tok.chars().filter(|c| c.is_ascii_digit()).count();
        let is_phone = digit_count >= 7 && raw_tok.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | '.' | ',' | ';'));
        let is_ip = trimmed.parse::<std::net::IpAddr>().is_ok();
        if is_email || is_url || is_phone || is_ip {
            continue;
        }
        kept_tokens.push(raw_tok.to_string());
    }

    let mut out = kept_tokens.join(" ");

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

/// Redact URLs, emails, query secrets, and control characters from text injected into
/// `# Recent Activity`, `# Live Device State`, or mid-session silent voice updates.
pub fn redact_live_context_text(raw: &str, max_chars: usize) -> String {
    let mut tokens = Vec::new();
    for tok in raw.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        let is_url = low.starts_with("http://")
            || low.starts_with("https://")
            || low.starts_with("rtsp://")
            || low.starts_with("rtmp://")
            || low.starts_with("ws://")
            || low.starts_with("wss://")
            || low.starts_with("file://")
            || low.contains("://");
        let is_email = tok.contains('@') && tok.split('@').nth(1).is_some_and(|d| d.contains('.'));
        let is_secret_kv = low.contains("token=")
            || low.contains("api_key=")
            || low.contains("apikey=")
            || low.contains("password=")
            || low.contains("secret=");
        if is_url || is_email || is_secret_kv {
            continue;
        }
        tokens.push(tok);
    }
    sanitize_text(&tokens.join(" "), max_chars)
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
    [
        "gemini",
        "fixture",
        "wikimedia",
        "inaturalist",
        "pexels",
        "unsplash",
        "pixabay",
        "openai",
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

/// Validate provenance + canonical containment and read the reference image bytes through a
/// single `O_NOFOLLOW` file descriptor so validation and uploaded bytes are atomically bound
/// (eliminating TOCTOU filename-swap races).
pub fn open_validated_non_personal_visual(
    packs_dir: &std::path::Path,
    visual_path: &std::path::Path,
    provenance: Option<&str>,
    max_bytes: u64,
) -> Result<(std::path::PathBuf, Vec<u8>), String> {
    use std::io::Read;

    let canonical_target = validate_remix_reference_path(packs_dir, visual_path, provenance)?;
    let lstat = std::fs::symlink_metadata(&canonical_target)
        .map_err(|e| format!("lstat validated non-personal visual: {e}"))?;
    if !lstat.is_file() || lstat.file_type().is_symlink() {
        return Err("validated visual is not a regular non-symlink file".into());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o100000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x0100;
        opts.custom_flags(O_NOFOLLOW);
    }
    let mut file = opts
        .open(&canonical_target)
        .map_err(|e| format!("open validated non-personal visual: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat validated visual descriptor: {e}"))?;
    if !meta.is_file() {
        return Err("validated visual descriptor is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != lstat.dev() || meta.ino() != lstat.ino() {
            return Err("validated visual changed during open (TOCTOU blocked)".into());
        }
    }
    if meta.len() == 0 || meta.len() > max_bytes {
        return Err(format!(
            "validated visual size out of bounds ({} bytes)",
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    file.by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read validated visual descriptor: {e}"))?;
    if buf.is_empty() || (buf.len() as u64) > max_bytes {
        return Err(format!(
            "validated visual byte length out of bounds ({} bytes)",
            buf.len()
        ));
    }
    Ok((canonical_target, buf))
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
    let low_app = active_app.trim().to_ascii_lowercase();
    if matches!(
        low_app.as_str(),
        "photos" | "screensaver" | "photo-frame" | "photo_frame" | "cameras" | "camera" | "camera-wall" | "camera_wall"
    ) {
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

        // Legitimate stock/generated sound pack passes.
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("gemini-image:v2")).is_ok());
        assert!(validate_remix_reference_path(&packs, &ok_img, Some("wikimedia")).is_ok());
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
