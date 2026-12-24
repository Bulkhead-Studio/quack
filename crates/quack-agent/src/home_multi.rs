// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Declarative multi-provider smart-home configuration (`[[home.providers]]`) and
//! priority-ordered [`CompositeHomeAdapter`].
//!
//! Bridges Home Assistant, Keel (Apple Home intermediary on Linux), and future native
//! Apple HomeKit (`HMHomeManager` via `quack-mobile-ffi`) behind one [`HomeAdapter`] seam.
//! Deduplicates bridged accessories and scenes across providers strictly by Apple Home
//! `hm_uuid` (never display name), and routes writes deterministically to each entity's owner.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::{HomeAdapter, HomeEntity};

/// Canonical `HomeEntity.attributes` key carrying an Apple Home accessory or scene UUID.
/// Used by [`CompositeHomeAdapter`] to deduplicate bridged entities between `homekit` and `keel`.
pub const HM_UUID_ATTR: &str = "hm_uuid";

const fn default_true() -> bool {
    true
}

const fn default_priority() -> u8 {
    50
}

/// Supported smart-home backend kinds in `[[home.providers]]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeProviderKind {
    /// Native Apple `HMHomeManager` (auto-active on iOS/iPadOS via `quack-mobile-ffi`;
    /// cleanly skipped on Linux QuackOS appliances).
    Homekit,
    /// Headless Keel daemon over ADR-056 pinned LAN TLS (`:7421`) with scoped `role = "display"`.
    Keel,
    /// Standard Home Assistant REST + WebSocket backend.
    #[default]
    HomeAssistant,
}

impl HomeProviderKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Homekit => "homekit",
            Self::Keel => "keel",
            Self::HomeAssistant => "home_assistant",
        }
    }
}

/// Top-level `[home]` configuration section (`[[home.providers]]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HomeConfig {
    /// Ordered smart-home providers. When empty, legacy `[home_assistant]` settings are
    /// synthesized automatically by the appliance config layer.
    #[serde(default)]
    pub providers: Vec<HomeProviderConfig>,
}

/// One declarative entry under `[[home.providers]]`.
///
/// Secrets are never stored inline: supply `token_env` (an environment variable name) or
/// `token_file` (a root/service-readable file path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HomeProviderConfig {
    /// Unique identifier for this provider (e.g. `"apple-home"`, `"homestack-keel"`, `"ha"`).
    pub id: String,
    pub kind: HomeProviderKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Lower value = higher precedence during entity/scene merge (e.g. `10` wins over `20`).
    #[serde(default = "default_priority")]
    pub priority: u8,
    /// Base URL for `keel` (`https://keel.example:7421`) or `home_assistant` (`http://ha.example:8123`).
    #[serde(default)]
    pub url: String,
    /// Environment variable holding the bearer token (`QUACK_KEEL_TOKEN`, `QUACK_HA_TOKEN`).
    #[serde(default)]
    pub token_env: String,
    /// Optional path to a file holding the bearer token (resolved relative to config file).
    #[serde(default)]
    pub token_file: String,
    /// Optional 64-hex SHA-256 leaf certificate fingerprint for Keel ADR-056 pinned LAN TLS.
    #[serde(default)]
    pub tls_pin_sha256: String,
    /// Optional per-request timeout override in seconds (`1..=30`).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl Default for HomeProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: HomeProviderKind::HomeAssistant,
            enabled: true,
            priority: default_priority(),
            url: String::new(),
            token_env: String::new(),
            token_file: String::new(),
            tls_pin_sha256: String::new(),
            timeout_secs: None,
        }
    }
}

/// Normalize and validate a SHA-256 certificate pin into 64 lowercase ASCII hex digits.
/// Accepts optional `sha256:` prefix and `:` byte separators.
pub fn normalize_tls_pin_sha256(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    let hex: String = stripped
        .chars()
        .filter(|&c| c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "tls_pin_sha256 must be a 64-character SHA-256 hex digest (optional 'sha256:' prefix)"
                .into(),
        );
    }
    Ok(hex)
}

fn is_valid_env_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && !bytes[0].is_ascii_digit()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

impl HomeProviderConfig {
    /// Effective identifier (explicit `id` if non-empty, else `kind.as_str()`).
    pub fn effective_id(&self) -> String {
        let trimmed = self.id.trim();
        if trimmed.is_empty() {
            self.kind.as_str().to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn validate(&self, idx: usize) -> Result<(), String> {
        let label = format!("home.providers[{idx}] ({})", self.effective_id());
        let id = self.effective_id();
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(format!(
                "{label}: id {:?} must contain only ASCII letters, digits, '-' or '_'",
                self.id
            ));
        }
        if !self.token_env.trim().is_empty() && !is_valid_env_var_name(self.token_env.trim()) {
            return Err(format!(
                "{label}: token_env must be a valid ASCII environment variable name (never an inline secret)"
            ));
        }
        if let Some(secs) = self.timeout_secs
            && !(1..=30).contains(&secs)
        {
            return Err(format!("{label}: timeout_secs = {secs}: expected 1..=30"));
        }
        if !self.tls_pin_sha256.trim().is_empty() {
            normalize_tls_pin_sha256(&self.tls_pin_sha256)
                .map_err(|e| format!("{label}: {e}"))?;
        }

        let validate_provider_url_hygiene = |url: &str| -> Result<(), String> {
            let parsed = reqwest::Url::parse(url)
                .map_err(|_| format!("{label}: url is not a valid http(s) URL"))?;
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(format!(
                    "{label}: url must not contain embedded userinfo credentials"
                ));
            }
            if parsed.query().is_some() || parsed.fragment().is_some() {
                return Err(format!(
                    "{label}: url must not contain a query string or fragment"
                ));
            }
            Ok(())
        };

        match self.kind {
            HomeProviderKind::Homekit => {
                if !self.url.trim().is_empty()
                    || !self.token_env.trim().is_empty()
                    || !self.token_file.trim().is_empty()
                    || !self.tls_pin_sha256.trim().is_empty()
                {
                    return Err(format!(
                        "{label}: kind = \"homekit\" uses the native Apple HMHomeManager bridge and does not accept url, token_env, token_file, or tls_pin_sha256"
                    ));
                }
            }
            HomeProviderKind::Keel => {
                let url = self.url.trim();
                if self.enabled && url.is_empty() {
                    return Err(format!("{label}: enabled keel provider requires url"));
                }
                if !url.is_empty() {
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        return Err(format!(
                            "{label}: url must start with https:// (or http:// for loopback tests)"
                        ));
                    }
                    validate_provider_url_hygiene(url)?;
                    if self.enabled
                        && url.starts_with("https://")
                        && self.tls_pin_sha256.trim().is_empty()
                    {
                        return Err(format!(
                            "{label}: enabled https:// keel provider requires tls_pin_sha256 (ADR-056 leaf SHA-256 pin)"
                        ));
                    }
                }
            }
            HomeProviderKind::HomeAssistant => {
                let url = self.url.trim();
                if !url.is_empty() {
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        return Err(format!(
                            "{label}: url must start with http:// or https://"
                        ));
                    }
                    validate_provider_url_hygiene(url)?;
                }
                if !self.tls_pin_sha256.trim().is_empty() {
                    return Err(format!(
                        "{label}: tls_pin_sha256 is only supported for kind = \"keel\""
                    ));
                }
            }
        }
        Ok(())
    }
}

impl HomeConfig {
    pub fn validate(&self) -> Result<(), String> {
        let mut seen_ids = HashSet::new();
        for (idx, provider) in self.providers.iter().enumerate() {
            provider.validate(idx)?;
            let id = provider.effective_id().to_ascii_lowercase();
            if !seen_ids.insert(id) {
                return Err(format!(
                    "home.providers[{idx}]: duplicate provider id {:?}",
                    provider.effective_id()
                ));
            }
        }
        Ok(())
    }

    /// True if `[[home.providers]]` explicitly mentions a provider of `kind` (enabled or disabled).
    pub fn has_declared_kind(&self, kind: HomeProviderKind) -> bool {
        self.providers.iter().any(|p| p.kind == kind)
    }

    /// Enabled providers sorted deterministically by `(priority, config_index)`.
    pub fn sorted_enabled_providers(&self) -> Vec<&HomeProviderConfig> {
        let mut indexed: Vec<(usize, &HomeProviderConfig)> = self
            .providers
            .iter()
            .enumerate()
            .filter(|(_, p)| p.enabled)
            .collect();
        indexed.sort_by_key(|(idx, p)| (p.priority, *idx));
        indexed.into_iter().map(|(_, p)| p).collect()
    }
}

/// Optional platform-native adapter hook (used by `quack-mobile-ffi` on iOS/iPadOS to supply
/// a native `HMHomeManager` [`HomeAdapter`] for `kind = "homekit"`).
#[derive(Default, Clone)]
pub struct PlatformHomeAdapters {
    pub homekit: Option<Arc<dyn HomeAdapter>>,
}

impl fmt::Debug for PlatformHomeAdapters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformHomeAdapters")
            .field("has_homekit", &self.homekit.is_some())
            .finish()
    }
}

/// One live provider attached to [`CompositeHomeAdapter`].
pub struct HomeProviderEntry {
    pub id: String,
    pub kind: HomeProviderKind,
    pub priority: u8,
    pub adapter: Arc<dyn HomeAdapter>,
}

impl fmt::Debug for HomeProviderEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HomeProviderEntry")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("priority", &self.priority)
            .finish()
    }
}

/// Priority-ordered multi-provider [`HomeAdapter`] supporting simultaneous HomeKit, Keel,
/// and Home Assistant backends with strict Apple Home `hm_uuid` deduplication and
/// deterministic write routing.
pub struct CompositeHomeAdapter {
    providers: Vec<HomeProviderEntry>,
    routes: RwLock<HashMap<String, usize>>,
    hm_uuid_owners: RwLock<HashMap<String, usize>>,
    last_provider_entities: RwLock<HashMap<usize, Vec<HomeEntity>>>,
}

impl fmt::Debug for CompositeHomeAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompositeHomeAdapter")
            .field("providers", &self.providers)
            .finish()
    }
}

fn normalized_hm_uuid(entity: &HomeEntity) -> Option<String> {
    entity
        .attributes
        .get(HM_UUID_ATTR)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
}

impl CompositeHomeAdapter {
    /// Construct a composite adapter sorting providers ascending by `(priority, original_order)`.
    pub fn new(entries: Vec<HomeProviderEntry>) -> Self {
        let mut indexed: Vec<(usize, HomeProviderEntry)> = entries.into_iter().enumerate().collect();
        indexed.sort_by_key(|(idx, entry)| (entry.priority, *idx));
        let providers = indexed.into_iter().map(|(_, entry)| entry).collect();
        Self {
            providers,
            routes: RwLock::new(HashMap::new()),
            hm_uuid_owners: RwLock::new(HashMap::new()),
            last_provider_entities: RwLock::new(HashMap::new()),
        }
    }

    pub fn providers(&self) -> &[HomeProviderEntry] {
        &self.providers
    }

    /// Look up the provider `id` that currently owns `entity_id` (populated after listing or lookup).
    pub fn owner_id_for_entity(&self, entity_id: &str) -> Option<&str> {
        let idx = *self.routes.read().unwrap().get(entity_id)?;
        self.providers.get(idx).map(|p| p.id.as_str())
    }

    /// Returns `true` iff an inbound real-time event (`entity_changed` / `state_changed` /
    /// `presence_changed`) from `provider_id` is authorized to update `observed` in the shared
    /// appliance cache. Rejects events from lower-priority providers that lost either an
    /// `hm_uuid` deduplication or an `entity_id` priority tie.
    pub fn accepts_external_event(&self, provider_id: &str, observed: &HomeEntity) -> bool {
        let Some(provider_idx) = self.providers.iter().position(|p| p.id == provider_id) else {
            return false;
        };
        if let Some(uuid) = normalized_hm_uuid(observed) {
            let uuid_owners = self.hm_uuid_owners.read().unwrap();
            if let Some(&owner_idx) = uuid_owners.get(&uuid)
                && owner_idx != provider_idx
            {
                return false;
            }
        }
        let routes = self.routes.read().unwrap();
        if let Some(&owner_idx) = routes.get(&observed.entity_id) {
            return owner_idx == provider_idx;
        }
        // Unknown entity not yet listed: admit only if no higher-priority provider owns it
        // (caller's resync/next refresh will reconcile full ownership).
        true
    }

    fn resolve_owner_index(&self, entity_id: &str) -> Result<Option<usize>, String> {
        if let Some(&idx) = self.routes.read().unwrap().get(entity_id) {
            return Ok(Some(idx));
        }
        // INVARIANT: Never skip a higher-priority provider error when resolving an unrouted
        // entity; failing closed prevents silently diverting a write to a lower-priority provider
        // that happens to share the same `entity_id`.
        for (idx, provider) in self.providers.iter().enumerate() {
            match provider.adapter.try_get_entity(entity_id) {
                Ok(Some(ent)) => {
                    self.routes
                        .write()
                        .unwrap()
                        .insert(entity_id.to_string(), idx);
                    if let Some(uuid) = normalized_hm_uuid(&ent) {
                        self.hm_uuid_owners.write().unwrap().insert(uuid, idx);
                    }
                    return Ok(Some(idx));
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(format!("{}: {err}", provider.id));
                }
            }
        }
        Ok(None)
    }
}

impl HomeAdapter for CompositeHomeAdapter {
    fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        if self.providers.is_empty() {
            return Ok(Vec::new());
        }
        let mut merged = Vec::new();
        let mut next_routes: HashMap<String, usize> = HashMap::new();
        let mut next_hm_uuid_owners: HashMap<String, usize> = HashMap::new();
        let mut seen_entity_ids: HashSet<String> = HashSet::new();
        let mut succeeded = 0usize;
        let mut errors: Vec<String> = Vec::new();
        let mut refreshed_cache: Vec<(usize, Vec<HomeEntity>)> = Vec::new();
        let prev_by_provider = self.last_provider_entities.read().unwrap().clone();

        for (idx, provider) in self.providers.iter().enumerate() {
            let batch: Vec<HomeEntity> = match provider.adapter.try_list_entities() {
                Ok(entities) => {
                    succeeded += 1;
                    refreshed_cache.push((idx, entities.clone()));
                    entities
                }
                Err(err) => {
                    tracing::warn!(
                        provider_id = %provider.id,
                        provider_kind = provider.kind.as_str(),
                        error = %err,
                        "home provider list_entities failed; preserving pinned ownership as unavailable"
                    );
                    errors.push(format!("{}: {err}", provider.id));
                    // INVARIANT: A transiently failed higher-priority provider retains ownership
                    // of its previously known `entity_id`s and `hm_uuid`s (projected as
                    // `"unavailable"`) so a lower-priority provider never hijacks its slots.
                    prev_by_provider
                        .get(&idx)
                        .map(|cached| {
                            cached
                                .iter()
                                .cloned()
                                .map(|mut ent| {
                                    ent.state = "unavailable".into();
                                    ent
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                }
            };

            for ent in batch {
                if let Some(uuid) = normalized_hm_uuid(&ent) {
                    if next_hm_uuid_owners.contains_key(&uuid) {
                        // INVARIANT (ADR-004): Higher-priority provider already owns
                        // this Apple Home accessory/scene UUID; skip lower-priority copy.
                        continue;
                    }
                    if !seen_entity_ids.insert(ent.entity_id.clone()) {
                        continue;
                    }
                    next_hm_uuid_owners.insert(uuid, idx);
                } else if !seen_entity_ids.insert(ent.entity_id.clone()) {
                    continue;
                }
                next_routes.insert(ent.entity_id.clone(), idx);
                merged.push(ent);
            }
        }

        if succeeded == 0 {
            return Err(format!(
                "all home providers failed: {}",
                errors.join("; ")
            ));
        }

        {
            let mut cache = self.last_provider_entities.write().unwrap();
            for (idx, ents) in refreshed_cache {
                cache.insert(idx, ents);
            }
        }
        *self.routes.write().unwrap() = next_routes;
        *self.hm_uuid_owners.write().unwrap() = next_hm_uuid_owners;
        Ok(merged)
    }

    fn list_entities(&self) -> Vec<HomeEntity> {
        match self.try_list_entities() {
            Ok(entities) => entities,
            Err(err) => {
                tracing::warn!(error = %err, "CompositeHomeAdapter list_entities failed");
                Vec::new()
            }
        }
    }

    fn try_get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        // INVARIANT: Once an entity is owned by a higher-priority provider, reads stay pinned
        // to that owner and never silently transfer ownership to a lower-priority provider.
        let owner_adapter = self
            .routes
            .read()
            .unwrap()
            .get(entity_id)
            .copied()
            .and_then(|idx| self.providers.get(idx))
            .map(|provider| Arc::clone(&provider.adapter));
        if let Some(adapter) = owner_adapter {
            return adapter.try_get_entity(entity_id);
        }

        // Unrouted lookup: fail closed on the first higher-priority provider error so a lower-
        // priority provider can never claim ownership while a higher-priority provider is down.
        for (idx, provider) in self.providers.iter().enumerate() {
            match provider.adapter.try_get_entity(entity_id) {
                Ok(Some(ent)) => {
                    self.routes
                        .write()
                        .unwrap()
                        .insert(entity_id.to_string(), idx);
                    if let Some(uuid) = normalized_hm_uuid(&ent) {
                        self.hm_uuid_owners.write().unwrap().insert(uuid, idx);
                    }
                    return Ok(Some(ent));
                }
                Ok(None) => {}
                Err(err) => return Err(format!("{}: {err}", provider.id)),
            }
        }
        Ok(None)
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        self.try_get_entity(entity_id).ok().flatten()
    }

    fn enrich_areas_in_place(&self, entities: &mut [HomeEntity]) {
        if entities.is_empty() || self.providers.is_empty() {
            return;
        }
        let routes = self.routes.read().unwrap().clone();
        let mut per_provider: HashMap<usize, Vec<usize>> = HashMap::new();
        for (pos, ent) in entities.iter().enumerate() {
            if let Some(&idx) = routes.get(&ent.entity_id) {
                per_provider.entry(idx).or_default().push(pos);
            }
        }
        for (provider_idx, positions) in per_provider {
            let Some(provider) = self.providers.get(provider_idx) else {
                continue;
            };
            let mut batch: Vec<HomeEntity> =
                positions.iter().map(|&pos| entities[pos].clone()).collect();
            provider.adapter.enrich_areas_in_place(&mut batch);
            for (pos, updated) in positions.into_iter().zip(batch) {
                entities[pos] = updated;
            }
        }
    }

    fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let Some(idx) = self.resolve_owner_index(entity_id)? else {
            return Err(format!("entity '{entity_id}' not found in any home provider"));
        };
        let provider = &self.providers[idx];
        provider.adapter.set_entity(entity_id, action, params)
    }

    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let Some(idx) = self.resolve_owner_index(scene_id)? else {
            return Err(format!("scene '{scene_id}' not found in any home provider"));
        };
        let provider = &self.providers[idx];
        provider.adapter.activate_scene(scene_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::MockHomeAdapter;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailingHomeAdapter {
        err: String,
    }

    impl HomeAdapter for FailingHomeAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> {
            Vec::new()
        }
        fn get_entity(&self, _entity_id: &str) -> Option<HomeEntity> {
            None
        }
        fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
            Err(self.err.clone())
        }
        fn try_get_entity(&self, _entity_id: &str) -> Result<Option<HomeEntity>, String> {
            Err(self.err.clone())
        }
        fn set_entity(&self, _id: &str, _action: &str, _params: &Value) -> Result<HomeEntity, String> {
            Err(self.err.clone())
        }
        fn activate_scene(&self, _scene_id: &str) -> Result<HomeEntity, String> {
            Err(self.err.clone())
        }
    }

    struct AreaEnrichingAdapter {
        inner: MockHomeAdapter,
        area: String,
        calls: AtomicUsize,
    }

    impl HomeAdapter for AreaEnrichingAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> {
            self.inner.list_entities()
        }
        fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
            self.inner.get_entity(entity_id)
        }
        fn enrich_areas_in_place(&self, entities: &mut [HomeEntity]) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            for ent in entities {
                if let Some(obj) = ent.attributes.as_object_mut() {
                    obj.insert("area_name".into(), json!(self.area));
                }
            }
        }
        fn set_entity(&self, id: &str, action: &str, params: &Value) -> Result<HomeEntity, String> {
            self.inner.set_entity(id, action, params)
        }
        fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
            self.inner.activate_scene(scene_id)
        }
    }

    fn entity(id: &str, name: &str, state: &str, attrs: Value) -> HomeEntity {
        HomeEntity {
            entity_id: id.into(),
            domain: id.split('.').next().unwrap_or("").into(),
            friendly_name: name.into(),
            device_class: String::new(),
            state: state.into(),
            attributes: attrs,
        }
    }

    #[test]
    fn home_config_parses_and_validates_declarative_multi_provider_stack() {
        let raw = r#"
            [[providers]]
            kind = "homekit"
            id = "apple-home"
            priority = 10
            enabled = true

            [[providers]]
            kind = "keel"
            id = "homestack-keel"
            url = "https://keel.example:7421"
            token_env = "QUACK_KEEL_TOKEN"
            tls_pin_sha256 = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            priority = 20
            enabled = true

            [[providers]]
            kind = "home_assistant"
            id = "ha"
            url = "http://ha.example:8123"
            token_env = "QUACK_HA_TOKEN"
            priority = 30
            enabled = false
        "#;
        let cfg: HomeConfig = toml::from_str(raw).expect("parse HomeConfig");
        cfg.validate().expect("valid multi-provider HomeConfig");
        assert!(cfg.has_declared_kind(HomeProviderKind::Homekit));
        assert!(cfg.has_declared_kind(HomeProviderKind::Keel));
        assert!(cfg.has_declared_kind(HomeProviderKind::HomeAssistant));
        let enabled: Vec<&str> = cfg
            .sorted_enabled_providers()
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(enabled, vec!["apple-home", "homestack-keel"]);
    }

    #[test]
    fn home_config_rejects_duplicate_ids_bad_pins_missing_pin_and_inline_secrets() {
        let valid_pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let dup: HomeConfig = toml::from_str(&format!(
            r#"
            [[providers]]
            kind = "keel"
            id = "main"
            url = "https://keel.example:7421"
            tls_pin_sha256 = "{valid_pin}"
            [[providers]]
            kind = "home_assistant"
            id = "MAIN"
            url = "http://ha.example:8123"
            "#
        ))
        .unwrap();
        assert!(dup.validate().unwrap_err().contains("duplicate provider id"));

        let missing_pin: HomeConfig = toml::from_str(
            r#"
            [[providers]]
            kind = "keel"
            id = "keel"
            url = "https://keel.example:7421"
            "#,
        )
        .unwrap();
        assert!(missing_pin.validate().unwrap_err().contains("tls_pin_sha256"));

        let bad_pin: HomeConfig = toml::from_str(
            r#"
            [[providers]]
            kind = "keel"
            id = "keel"
            url = "https://keel.example:7421"
            tls_pin_sha256 = "not-a-valid-pin"
            "#,
        )
        .unwrap();
        assert!(bad_pin.validate().unwrap_err().contains("tls_pin_sha256"));

        let secret_val = "eyJhbGciOiJIUzI1NiJ9.secret-must-not-echo";
        let inline_secret: HomeConfig = toml::from_str(&format!(
            r#"
            [[providers]]
            kind = "keel"
            id = "keel"
            url = "https://keel.example:7421"
            tls_pin_sha256 = "{valid_pin}"
            token_env = "{secret_val}"
            "#
        ))
        .unwrap();
        let err = inline_secret.validate().unwrap_err();
        assert!(err.contains("token_env"));
        assert!(!err.contains(secret_val), "error must never echo secret: {err}");

        let userinfo_url: HomeConfig = toml::from_str(&format!(
            r#"
            [[providers]]
            kind = "keel"
            id = "keel"
            url = "https://user:pass@keel.example:7421"
            tls_pin_sha256 = "{valid_pin}"
            "#
        ))
        .unwrap();
        assert!(userinfo_url.validate().unwrap_err().contains("userinfo"));

        let query_url: HomeConfig = toml::from_str(&format!(
            r#"
            [[providers]]
            kind = "keel"
            id = "keel"
            url = "https://keel.example:7421/?token=abc"
            tls_pin_sha256 = "{valid_pin}"
            "#
        ))
        .unwrap();
        assert!(query_url.validate().unwrap_err().contains("query"));

        let hk_with_url: HomeConfig = toml::from_str(
            r#"
            [[providers]]
            kind = "homekit"
            id = "hk"
            url = "https://keel.example:7421"
            "#,
        )
        .unwrap();
        assert!(hk_with_url.validate().unwrap_err().contains("homekit"));
    }

    #[test]
    fn composite_deduplicates_strictly_by_hm_uuid_never_display_name() {
        let hk_adapter = Arc::new(MockHomeAdapter::with_entities([
            entity(
                "light.hk_living_lamp",
                "Living Lamp (Apple Home)",
                "on",
                json!({ HM_UUID_ATTR: "A1B2-C3D4-0001", "source": "homekit" }),
            ),
            entity(
                "scene.hk_good_night",
                "Good Night",
                "ready",
                json!({ HM_UUID_ATTR: "SCENE-UUID-1111", "source": "homekit" }),
            ),
            // Same friendly name as another room's lamp, different hm_uuid -> must NOT dedupe.
            entity(
                "light.hk_desk_lamp_1",
                "Desk Lamp",
                "on",
                json!({ HM_UUID_ATTR: "A1B2-C3D4-0002", "source": "homekit" }),
            ),
        ]));
        let keel_adapter = Arc::new(MockHomeAdapter::with_entities([
            // Same hm_uuid in lowercase + different entity_id and name -> MUST dedupe to homekit.
            entity(
                "light.keel_living_lamp",
                "Old Name Lamp",
                "off",
                json!({ HM_UUID_ATTR: "a1b2-c3d4-0001", "source": "keel" }),
            ),
            // Same scene hm_uuid -> MUST dedupe to homekit so native HMHome executes it.
            entity(
                "scene.keel_good_night",
                "Good Night",
                "ready",
                json!({ HM_UUID_ATTR: "scene-uuid-1111", "source": "keel" }),
            ),
            // Same display name ("Desk Lamp") but different hm_uuid -> MUST survive!
            entity(
                "light.keel_desk_lamp_2",
                "Desk Lamp",
                "off",
                json!({ HM_UUID_ATTR: "A1B2-C3D4-0099", "source": "keel" }),
            ),
            // Unique Keel-only switch
            entity(
                "switch.keel_boiler",
                "Boiler",
                "off",
                json!({ "source": "keel" }),
            ),
        ]));

        // Deliberately pass keel first with lower priority number on homekit (10 < 20).
        let composite = CompositeHomeAdapter::new(vec![
            HomeProviderEntry {
                id: "keel".into(),
                kind: HomeProviderKind::Keel,
                priority: 20,
                adapter: keel_adapter.clone(),
            },
            HomeProviderEntry {
                id: "apple-home".into(),
                kind: HomeProviderKind::Homekit,
                priority: 10,
                adapter: hk_adapter.clone(),
            },
        ]);

        let list = composite.try_list_entities().expect("merged listing");
        let ids: Vec<&str> = list.iter().map(|e| e.entity_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "light.hk_desk_lamp_1",
                "light.hk_living_lamp",
                "scene.hk_good_night",
                "light.keel_desk_lamp_2",
                "switch.keel_boiler",
            ]
        );
        assert_eq!(composite.owner_id_for_entity("light.hk_living_lamp"), Some("apple-home"));
        assert_eq!(composite.owner_id_for_entity("scene.hk_good_night"), Some("apple-home"));
        assert_eq!(composite.owner_id_for_entity("light.keel_desk_lamp_2"), Some("keel"));
        assert_eq!(composite.owner_id_for_entity("switch.keel_boiler"), Some("keel"));

        // Deterministic routing on writes and scene activation
        let updated = composite
            .set_entity("switch.keel_boiler", "on", &json!({}))
            .expect("route write to keel");
        assert_eq!(updated.state, "on");
        assert_eq!(keel_adapter.get_entity("switch.keel_boiler").unwrap().state, "on");

        let scene = composite
            .activate_scene("scene.hk_good_night")
            .expect("route scene to homekit");
        assert_eq!(scene.entity_id, "scene.hk_good_night");

        // External event ownership checks: deduplicated hm_uuid alias from keel must be rejected,
        // while owning provider's update is accepted.
        let keel_dup_ev = entity(
            "light.keel_living_lamp",
            "Old Name Lamp",
            "on",
            json!({ HM_UUID_ATTR: "a1b2-c3d4-0001" }),
        );
        assert!(!composite.accepts_external_event("keel", &keel_dup_ev));
        let hk_ev = entity(
            "light.hk_living_lamp",
            "Living Lamp (Apple Home)",
            "off",
            json!({ HM_UUID_ATTR: "A1B2-C3D4-0001" }),
        );
        assert!(composite.accepts_external_event("apple-home", &hk_ev));
    }

    #[test]
    fn composite_pins_ownership_on_collision_and_never_transfers_on_owner_read_error() {
        struct ToggleErrorAdapter {
            fail_list: std::sync::atomic::AtomicBool,
            fail_get: std::sync::atomic::AtomicBool,
            inner: MockHomeAdapter,
        }
        impl HomeAdapter for ToggleErrorAdapter {
            fn list_entities(&self) -> Vec<HomeEntity> {
                self.inner.list_entities()
            }
            fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
                if self.fail_list.load(Ordering::SeqCst) {
                    return Err("primary listing offline".into());
                }
                Ok(self.inner.list_entities())
            }
            fn get_entity(&self, id: &str) -> Option<HomeEntity> {
                self.inner.get_entity(id)
            }
            fn try_get_entity(&self, id: &str) -> Result<Option<HomeEntity>, String> {
                if self.fail_get.load(Ordering::SeqCst) {
                    return Err("primary temporarily offline".into());
                }
                Ok(self.inner.get_entity(id))
            }
            fn set_entity(&self, id: &str, action: &str, params: &Value) -> Result<HomeEntity, String> {
                self.inner.set_entity(id, action, params)
            }
            fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
                self.inner.activate_scene(scene_id)
            }
        }

        let primary = Arc::new(ToggleErrorAdapter {
            fail_list: std::sync::atomic::AtomicBool::new(false),
            fail_get: std::sync::atomic::AtomicBool::new(false),
            inner: MockHomeAdapter::with_entities([
                entity("light.kitchen", "Keel Kitchen", "on", json!({})),
                entity("switch.relay_1", "Hall Relay", "off", json!({})),
            ]),
        });
        let secondary = Arc::new(MockHomeAdapter::with_entities([
            entity("light.kitchen", "HA Kitchen", "off", json!({})),
            entity("switch.relay_1", "Garage Door", "off", json!({})),
            entity("light.ha_only", "HA Hall", "on", json!({})),
        ]));

        let composite = CompositeHomeAdapter::new(vec![
            HomeProviderEntry {
                id: "keel".into(),
                kind: HomeProviderKind::Keel,
                priority: 10,
                adapter: primary.clone(),
            },
            HomeProviderEntry {
                id: "ha".into(),
                kind: HomeProviderKind::HomeAssistant,
                priority: 20,
                adapter: secondary.clone(),
            },
        ]);

        let list = composite.try_list_entities().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(composite.owner_id_for_entity("light.kitchen"), Some("keel"));
        assert_eq!(composite.owner_id_for_entity("switch.relay_1"), Some("keel"));

        // Losing provider's event for colliding entity_id MUST be rejected.
        let ha_ev = entity("light.kitchen", "HA Kitchen", "on", json!({}));
        assert!(!composite.accepts_external_event("ha", &ha_ev));
        assert!(composite.accepts_external_event("keel", &ha_ev));

        // If Keel fails on a later 30s listing while HA succeeds, Keel MUST keep ownership
        // of `switch.relay_1` (projected as `"unavailable"`) so HA's `"Garage Door"` never
        // hijacks the slot or receives writes!
        primary.fail_list.store(true, Ordering::SeqCst);
        let partial = composite.try_list_entities().unwrap();
        let relay = partial.iter().find(|e| e.entity_id == "switch.relay_1").unwrap();
        assert_eq!(relay.friendly_name, "Hall Relay");
        assert_eq!(relay.state, "unavailable");
        assert_eq!(composite.owner_id_for_entity("switch.relay_1"), Some("keel"));
        assert!(!composite.accepts_external_event("ha", &entity("switch.relay_1", "Garage Door", "on", json!({}))));
        let ha_only = partial.iter().find(|e| e.entity_id == "light.ha_only").unwrap();
        assert_eq!(ha_only.state, "on");

        // Transient owner read error MUST surface error without transferring ownership to HA.
        primary.fail_get.store(true, Ordering::SeqCst);
        let err = composite.try_get_entity("light.kitchen").unwrap_err();
        assert!(err.contains("primary temporarily offline"));
        assert_eq!(composite.owner_id_for_entity("light.kitchen"), Some("keel"));
        let _ = composite.set_entity("light.kitchen", "off", &json!({})).unwrap();
        assert_eq!(primary.inner.get_entity("light.kitchen").unwrap().state, "off");
        assert_eq!(secondary.get_entity("light.kitchen").unwrap().state, "off");
    }

    #[test]
    fn composite_survives_partial_provider_failure_and_routes_area_enrichment() {
        let ha = Arc::new(AreaEnrichingAdapter {
            inner: MockHomeAdapter::with_entities([entity(
                "light.ha_hall",
                "Hall Light",
                "off",
                json!({}),
            )]),
            area: "Hallway".into(),
            calls: AtomicUsize::new(0),
        });
        let keel = Arc::new(MockHomeAdapter::with_entities([entity(
            "light.keel_kitchen",
            "Kitchen Light",
            "on",
            json!({ "area_name": "Kitchen" }),
        )]));
        let broken = Arc::new(FailingHomeAdapter {
            err: "offline".into(),
        });

        let composite = CompositeHomeAdapter::new(vec![
            HomeProviderEntry {
                id: "broken".into(),
                kind: HomeProviderKind::Homekit,
                priority: 5,
                adapter: broken,
            },
            HomeProviderEntry {
                id: "keel".into(),
                kind: HomeProviderKind::Keel,
                priority: 10,
                adapter: keel,
            },
            HomeProviderEntry {
                id: "ha".into(),
                kind: HomeProviderKind::HomeAssistant,
                priority: 20,
                adapter: ha.clone(),
            },
        ]);

        let mut ents = composite.try_list_entities().expect("partial failure tolerated");
        assert_eq!(ents.len(), 2);
        composite.enrich_areas_in_place(&mut ents);
        assert_eq!(ha.calls.load(Ordering::SeqCst), 1);
        let kitchen = ents.iter().find(|e| e.entity_id == "light.keel_kitchen").unwrap();
        let hall = ents.iter().find(|e| e.entity_id == "light.ha_hall").unwrap();
        // Keel entity kept its Apple Home area untouched by HA enricher.
        assert_eq!(kitchen.attributes["area_name"], "Kitchen");
        assert_eq!(hall.attributes["area_name"], "Hallway");
    }

    #[test]
    fn composite_returns_error_when_all_providers_fail() {
        let composite = CompositeHomeAdapter::new(vec![HomeProviderEntry {
            id: "keel".into(),
            kind: HomeProviderKind::Keel,
            priority: 10,
            adapter: Arc::new(FailingHomeAdapter {
                err: "connection refused".into(),
            }),
        }]);
        let err = composite.try_list_entities().unwrap_err();
        assert!(err.contains("all home providers failed"));
        assert!(err.contains("connection refused"));
    }
}
