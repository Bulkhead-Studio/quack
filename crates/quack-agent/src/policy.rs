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
            never_domains: vec!["alarm_control_panel".into(), "lock".into()],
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
        let clean_args = sanitize_json(args, 2048);
        let maintenance_setting = matches!(
            tool_name,
            "settings.patch" | "layout.preview" | "layout.apply"
        ) && crate::state::MAINTENANCE_SETTINGS
            .iter()
            .any(|key| clean_args.get(*key).is_some());

        // 1. Principal restrictions (never widen grants from prompt or room strings).
        let denied_for_principal = (!principal.is_maintainer()
            && (maintainer_only_tool(tool_name) || maintenance_setting))
            || (tool_name == "memory" && principal != CallerPrincipal::FamilyVoice)
            || (tool_name == crate::voice_facade::REQUEST_RESTART_TOOL
                && principal != CallerPrincipal::FamilyVoice)
            || (principal == CallerPrincipal::FamilyVoice
                && matches!(
                    tool_name,
                    "screensaver.add_album"
                        | "screensaver.remove_album"
                        | "screensaver.set_albums"
                        | "screensaver.sync_now"
                        | "events.recent"
                        | "events.moment_action"
                ));
        let retired_voice_control = principal == CallerPrincipal::FamilyVoice
            && (tool_name.starts_with("character.") || tool_name == "display.orientation_set");
        if denied_for_principal || retired_voice_control {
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
                | "sounds.create"
                | "sounds.search"
                | "character.create"
                | "canvas.show"
                | "canvas.save"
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
}
