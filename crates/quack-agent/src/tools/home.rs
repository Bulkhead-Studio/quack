// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use adk_core::{AdkError, ErrorCategory, ErrorComponent, Result as AdkResult, Tool};
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use crate::policy::{CallerPrincipal, Gate};
use crate::state::{HomeAdapter, HomeEntity, available_apps};

/// Max age of the cached Home entity listing reused by [`QuackRuntime::prompt_preview`].
pub const HOME_PROMPT_CACHE_TTL: Duration = Duration::from_secs(60);

/// Cap on Home entities injected into the voice system prompt (keeps setup small and fast).
pub const MAX_PROMPT_HOME_ENTITIES: usize = 60;


#[derive(Clone, Default)]
pub struct SceneSelection {
    pub active: String,
    pub revision: u64,
    previous: Option<String>,
}

/// Cooldown after a failed Home Assistant `/api/states` refresh so periodic poll loops
/// (`home_entities_cached(Duration::ZERO)`) do not hammer a failing endpoint every tick.
pub const HOME_REFRESH_FAILURE_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct HomeCacheState {
    pub(super) snapshot: Option<(Instant, Vec<HomeEntity>)>,
    pub(super) last_failed_at: Option<Instant>,
    /// External SSE/WS entity updates keyed by `entity_id` with their `home_external_version`
    /// so an in-flight full listing merges newer live deltas instead of clobbering or discarding.
    pub(super) external_updates: HashMap<String, (u64, HomeEntity)>,
}

impl SceneSelection {
    pub fn receipt(&self) -> String {
        self.previous.as_ref().map(|_| self.revision.to_string()).unwrap_or_default()
    }

    pub fn undo_target(&self, receipt: &str) -> Option<&str> {
        self.previous.as_deref().filter(|_| receipt == self.revision.to_string())
    }

    fn acknowledge(&mut self, id: String, undo: bool) {
        self.revision += 1;
        if undo {
            self.previous = None;
        } else if !self.active.is_empty() && self.active != id {
            self.previous = Some(self.active.clone());
        }
        self.active = id;
    }
}

impl RuntimeContext {
    pub fn home_adapter(&self) -> Option<Arc<dyn HomeAdapter>> {
        self.home.read().unwrap().clone()
    }

    /// Snapshot the current Home Assistant adapter together with `home_action_version` under the
    /// same read lock so an in-flight listing for adapter A can never observe adapter B's version.
    pub fn home_adapter_with_version(&self) -> Option<(Arc<dyn HomeAdapter>, u64)> {
        let slot = self.home.read().unwrap();
        let adapter = slot.clone()?;
        let version = self.home_action_version.load(Ordering::Acquire);
        Some((adapter, version))
    }

    pub fn attach_home(&self, home: Arc<dyn HomeAdapter>) {
        *self.home.write().unwrap() = Some(home);
        self.home_cache.lock().unwrap().last_failed_at = None;
        self.home_refresh.notify_one();
    }

    /// Replace the live Home Assistant adapter (e.g. after switching HA URL or credentials from the
    /// Companion app), atomically bumping `home_config_generation` and `home_action_version` while
    /// holding the `home` and `home_cache` locks so neither a reload worker nor an in-flight listing
    /// can race across the swap.
    pub fn replace_home(&self, home: Arc<dyn HomeAdapter>) {
        {
            let mut slot = self.home.write().unwrap();
            *slot = Some(home);
            {
                let mut cache = self.home_cache.lock().unwrap();
                *cache = HomeCacheState::default();
                self.home_refresh_failed.store(false, std::sync::atomic::Ordering::Release);
                self.home_action_version.fetch_add(1, Ordering::AcqRel);
            }
            self.home_recent.lock().unwrap().clear();
            self.home_config_generation.fetch_add(1, Ordering::AcqRel);
        }
        self.home_refresh.notify_one();
    }

    /// Atomically replace the live Home Assistant adapter ONLY if `home_config_generation` still
    /// matches `expected_gen`, preventing a stale reload worker from overwriting a newer connect.
    pub fn replace_home_if_generation(&self, expected_gen: u64, home: Arc<dyn HomeAdapter>) -> bool {
        let mut slot = self.home.write().unwrap();
        if self.home_config_generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        *slot = Some(home);
        {
            let mut cache = self.home_cache.lock().unwrap();
            *cache = HomeCacheState::default();
            self.home_refresh_failed.store(false, std::sync::atomic::Ordering::Release);
            self.home_action_version.fetch_add(1, Ordering::AcqRel);
        }
        self.home_recent.lock().unwrap().clear();
        true
    }

    /// Detach the live Home Assistant adapter and clear cached entity state, atomically bumping
    /// `home_config_generation` and `home_action_version` while holding the `home` and `home_cache` locks.
    pub fn detach_home(&self) {
        {
            let mut slot = self.home.write().unwrap();
            *slot = None;
            {
                let mut cache = self.home_cache.lock().unwrap();
                *cache = HomeCacheState::default();
                self.home_refresh_failed.store(false, std::sync::atomic::Ordering::Release);
                self.home_action_version.fetch_add(1, Ordering::AcqRel);
            }
            self.home_recent.lock().unwrap().clear();
            self.home_config_generation.fetch_add(1, Ordering::AcqRel);
        }
        self.home_refresh.notify_one();
    }

    /// Atomically detach the live Home Assistant adapter ONLY if `home_config_generation` still
    /// matches `expected_gen`. Does not bump `home_config_generation`.
    pub fn detach_home_if_generation(&self, expected_gen: u64) -> bool {
        let mut slot = self.home.write().unwrap();
        if self.home_config_generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        *slot = None;
        {
            let mut cache = self.home_cache.lock().unwrap();
            *cache = HomeCacheState::default();
            self.home_refresh_failed.store(false, std::sync::atomic::Ordering::Release);
            self.home_action_version.fetch_add(1, Ordering::AcqRel);
        }
        self.home_recent.lock().unwrap().clear();
        true
    }

    pub fn home_config_generation(&self) -> u64 {
        self.home_config_generation.load(Ordering::Acquire)
    }

    pub fn bump_home_config_generation(&self) {
        self.home_config_generation.fetch_add(1, Ordering::AcqRel);
        self.home_refresh.notify_one();
    }

    /// Advance `home_config_generation` without scheduling an extra `home_refresh` wakeup
    /// (used by the refresh worker itself when it detects on-disk credential changes inline).
    pub fn advance_home_config_generation(&self) -> u64 {
        self.home_config_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn home_configured(&self) -> bool {
        self.home.read().unwrap().is_some()
    }

    pub fn home_refresh_failed(&self) -> bool {
        self.home_refresh_failed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// True while a recent Home Assistant `/api/states` refresh failure is still within its
    /// [`HOME_REFRESH_FAILURE_BACKOFF`] cooldown window.
    pub fn home_refresh_backoff_active(&self) -> bool {
        self.home_cache
            .lock()
            .unwrap()
            .last_failed_at
            .is_some_and(|at| at.elapsed() < HOME_REFRESH_FAILURE_BACKOFF)
    }

    pub fn available_apps(&self) -> Vec<&'static str> {
        let mut apps = available_apps(self.home_configured());
        if self.cameras.lock().unwrap().has_cameras() {
            apps.push("cameras");
        }
        apps
    }

    pub fn home_projection_version(&self) -> (Option<Instant>, u64) {
        (
            self.home_cache
                .lock()
                .unwrap()
                .snapshot
                .as_ref()
                .map(|(at, _)| *at),
            self.home_action_version
                .load(Ordering::Acquire)
                .wrapping_add(self.home_external_version.load(Ordering::Acquire)),
        )
    }

    pub fn recently_controlled_home_entities(&self) -> Vec<String> {
        self.home_recent.lock().unwrap().iter().cloned().collect()
    }

    pub fn has_home_snapshot(&self) -> bool {
        self.home_cache.lock().unwrap().snapshot.is_some()
    }

    #[cfg(test)]
    pub(super) fn record_home_entities(&self, entities: &[HomeEntity], action_version: u64) -> Vec<HomeEntity> {
        let ext = self.home_external_version.load(Ordering::Acquire);
        self.record_home_entities_at(entities, action_version, ext)
    }

    /// Record a fresh Home entity listing: refreshes the prompt cache, merges any external
    /// SSE/WS updates that arrived while the listing was in flight, and refreshes runtime-
    /// discovered safety metadata (`ha_entity_metadata`, `privileged_entities`,
    /// `keel_stateless_buttons`). Operator-seeded metadata is preserved.
    pub(super) fn record_home_entities_at(
        &self,
        entities: &[HomeEntity],
        action_version: u64,
        start_external_version: u64,
    ) -> Vec<HomeEntity> {
        let mut cache = self.home_cache.lock().unwrap();
        // A listing that started before a command, server switch, or disconnect must never
        // overwrite or refill the cache — even when `cache.snapshot` is currently `None`.
        if self.home_action_version.load(Ordering::Acquire) != action_version {
            return cache
                .snapshot
                .as_ref()
                .map(|(_, current)| current.clone())
                .unwrap_or_default();
        }
        self.home_refresh_failed.store(false, std::sync::atomic::Ordering::Release);
        cache.last_failed_at = None;

        let mut merged: Vec<HomeEntity> = entities.to_vec();
        cache
            .external_updates
            .retain(|_, (ver, _)| *ver > start_external_version);
        for (_, newer) in cache.external_updates.values() {
            if let Some(slot) = merged.iter_mut().find(|e| e.entity_id == newer.entity_id) {
                let mut patched = newer.clone();
                if let Some(attrs) = patched.attributes.as_object_mut() {
                    for key in ["area_id", "area_name", "room"] {
                        if let Some(value) = slot.attributes.get(key) {
                            attrs.entry(key).or_insert_with(|| value.clone());
                        }
                    }
                }
                *slot = patched;
            } else {
                merged.push(newer.clone());
            }
        }

        {
            let mut safety = self.safety.lock().unwrap();
            let mut next_privileged = HashSet::new();
            let mut next_keel_buttons = HashSet::new();
            for ent in &merged {
                if !self.operator_home_metadata_keys.contains(&ent.entity_id) {
                    safety.ha_entity_metadata.insert(
                        ent.entity_id.clone(),
                        (ent.device_class.clone(), ent.friendly_name.clone()),
                    );
                }
                if ent.attributes.get("privileged").and_then(Value::as_bool) == Some(true) {
                    next_privileged.insert(ent.entity_id.clone());
                }
                if ent.domain == "button"
                    && ent.attributes.get("source").and_then(Value::as_str) == Some("keel")
                {
                    next_keel_buttons.insert(ent.entity_id.clone());
                }
            }
            safety.privileged_entities = next_privileged;
            safety.keel_stateless_buttons = next_keel_buttons;
        }
        cache.snapshot = Some((Instant::now(), merged.clone()));
        merged
    }

    /// Replace one entity in the cached listing with an inbound external state update (e.g.
    /// Home Assistant WebSocket `state_changed` or Keel SSE `entity_changed`) without altering
    /// the user's "Recent" list or starving in-flight full refreshes.
    pub fn apply_external_home_state(&self, observed: &HomeEntity) -> bool {
        let mut cache = self.home_cache.lock().unwrap();
        let Some((_, ents)) = cache.snapshot.as_mut() else {
            return false;
        };
        let mut next = observed.clone();
        if let Some(attrs) = next.attributes.as_object_mut() {
            attrs.remove(crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR);
        }
        if let Some(slot) = ents.iter_mut().find(|e| e.entity_id == observed.entity_id) {
            if let Some(attrs) = next.attributes.as_object_mut() {
                for key in ["area_id", "area_name", "room"] {
                    if let Some(value) = slot.attributes.get(key) {
                        attrs.entry(key).or_insert_with(|| value.clone());
                    }
                }
            }
            if slot.state == next.state
                && slot.friendly_name == next.friendly_name
                && slot.device_class == next.device_class
                && slot.attributes == next.attributes
            {
                return false;
            }
            *slot = next.clone();
        } else {
            ents.push(next.clone());
        }
        let ext_ver = self
            .home_external_version
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if cache.external_updates.len() >= 512 {
            cache.external_updates.clear();
        }
        {
            let mut safety = self.safety.lock().unwrap();
            if !self.operator_home_metadata_keys.contains(&next.entity_id) {
                safety.ha_entity_metadata.insert(
                    next.entity_id.clone(),
                    (next.device_class.clone(), next.friendly_name.clone()),
                );
            }
            if next.attributes.get("privileged").and_then(Value::as_bool) == Some(true) {
                safety.privileged_entities.insert(next.entity_id.clone());
            } else {
                safety.privileged_entities.remove(&next.entity_id);
            }
            if next.domain == "button"
                && next.attributes.get("source").and_then(Value::as_str) == Some("keel")
            {
                safety.keel_stateless_buttons.insert(next.entity_id.clone());
            } else {
                safety.keel_stateless_buttons.remove(&next.entity_id);
            }
        }
        cache
            .external_updates
            .insert(next.entity_id.clone(), (ext_ver, next));
        true
    }

    /// Replace one entity in the cached listing with its observed state (after `home.set`).
    /// When HA accepted a command asynchronously and the 0 ms readback returned stale pre-command
    /// state (`_quack_pending_confirm == true`), preserve the cached state until WS `state_changed`
    /// or a later poll confirms the real transition.
    pub(super) fn update_cached_home_entity(&self, observed: &HomeEntity) {
        let pending_async = observed
            .attributes
            .get(crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR)
            .and_then(Value::as_bool)
            == Some(true);
        if !pending_async {
            let mut cache = self.home_cache.lock().unwrap();
            if let Some((_, ents)) = cache.snapshot.as_mut()
                && let Some(slot) = ents.iter_mut().find(|e| e.entity_id == observed.entity_id)
            {
                let mut next = observed.clone();
                if let Some(attrs) = next.attributes.as_object_mut() {
                    attrs.remove(crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR);
                    // Single-entity readbacks omit room metadata supplied by the listing.
                    for key in ["area_id", "area_name", "room"] {
                        if let Some(value) = slot.attributes.get(key) {
                            attrs.entry(key).or_insert_with(|| value.clone());
                        }
                    }
                }
                *slot = next;
            }
        }
        let mut recent = self.home_recent.lock().unwrap();
        recent.retain(|id| id != &observed.entity_id);
        recent.push_front(observed.entity_id.clone());
        recent.truncate(12);
        if !pending_async {
            self.home_action_version.fetch_add(1, Ordering::Release);
        }
    }

    pub(super) fn refresh_home_entities_at_version(
        &self,
        home: &dyn HomeAdapter,
        action_version: u64,
    ) -> Result<Vec<HomeEntity>, String> {
        let start_ext_ver = self.home_external_version.load(Ordering::Acquire);
        let mut entities = home.try_list_entities()?;
        home.enrich_areas_in_place(&mut entities);
        Ok(self.record_home_entities_at(&entities, action_version, start_ext_ver))
    }

    /// Home entities, reusing the cached listing when younger than `max_age`; otherwise a
    /// blocking fetch bounded by the adapter timeout, falling back to the stale cache when the
    /// fetch fails. Empty when Home Integration is not configured.
    pub fn home_entities_cached(&self, max_age: Duration) -> Vec<HomeEntity> {
        let Some((home, action_version)) = self.home_adapter_with_version() else {
            return Vec::new();
        };
        {
            let cache = self.home_cache.lock().unwrap();
            if let Some((at, ents)) = cache.snapshot.as_ref()
                && at.elapsed() < max_age
            {
                return ents.clone();
            }
            if cache
                .last_failed_at
                .is_some_and(|at| at.elapsed() < HOME_REFRESH_FAILURE_BACKOFF)
            {
                return cache
                    .snapshot
                    .as_ref()
                    .map(|(_, entities)| entities.clone())
                    .unwrap_or_default();
            }
        }
        match self.refresh_home_entities_at_version(home.as_ref(), action_version) {
            Ok(fresh) => fresh,
            Err(error) => {
                let cached = {
                    let mut cache = self.home_cache.lock().unwrap();
                    if self.home_action_version.load(Ordering::Acquire) == action_version {
                        self.home_refresh_failed
                            .store(true, std::sync::atomic::Ordering::Release);
                        cache.last_failed_at = Some(Instant::now());
                    }
                    cache
                        .snapshot
                        .as_ref()
                        .map(|(_, entities)| entities.clone())
                        .unwrap_or_default()
                };
                tracing::warn!(%error, "Home Assistant entity refresh failed");
                cached
            }
        }
    }

    pub fn cached_home_entities(&self) -> Vec<HomeEntity> {
        self.home_cache
            .lock()
            .unwrap()
            .snapshot
            .as_ref()
            .map(|(_, entities)| entities.clone())
            .unwrap_or_default()
    }

    /// Inject a synchronized Home Assistant entity snapshot (used by Quack iOS `SameHome` peer sync
    /// so the local voice prompt knows household lights/scenes even without duplicating HA tokens).
    pub fn set_home_cache_snapshot(&self, entities: Vec<HomeEntity>) {
        let mut cache = self.home_cache.lock().unwrap();
        cache.snapshot = Some((Instant::now(), entities));
        cache.last_failed_at = None;
    }

    /// True when a local or bridged Home Assistant adapter is attached.
    pub fn has_home_adapter(&self) -> bool {
        self.home.read().unwrap().is_some()
    }

    /// Keep only entities voice may see: the explicit allowlist, or (when it is empty) the safe
    /// household default domains minus anything never-by-voice.
    pub fn voice_visible_home_entities(&self, entities: Vec<HomeEntity>) -> Vec<HomeEntity> {
        let safety = self.safety.lock().unwrap();
        entities
            .into_iter()
            .filter(|e| safety.entity_voice_visible(&e.entity_id, &e.device_class, &e.friendly_name))
            .collect()
    }

    /// Gate for mutating `entity_id`, using cached metadata or (on a miss) one blocking
    /// `get_entity` so device class / friendly name are always considered (e.g. a relay switch
    /// named "Garage Door" is never-by-voice even before the first listing arrived).
    pub fn resolve_home_gate(&self, entity_id: &str) -> Result<Gate, String> {
        let entity_id = entity_id.trim();
        {
            let safety = self.safety.lock().unwrap();
            if safety.privileged_entities.contains(entity_id) {
                return Ok(Gate::Never);
            }
            if let Some((class, name)) = safety.ha_entity_metadata.get(entity_id) {
                return Ok(safety.entity_gate(entity_id, class, name));
            }
        }
        let home = self.home_adapter().ok_or("Home Integration not configured")?;
        let entity = home
            .try_get_entity(entity_id)?
            .ok_or_else(|| format!("entity '{entity_id}' not found"))?;
        if entity.attributes.get("privileged").and_then(Value::as_bool) == Some(true) {
            return Ok(Gate::Never);
        }
        let safety = self.safety.lock().unwrap();
        Ok(safety.entity_gate(entity_id, &entity.device_class, &entity.friendly_name))
    }
}


/// Defense-in-depth gate inside `home.set` / `home.scene` (the policy plugin gates first, but
/// may not have device metadata yet). `Ok(Some(_))` short-circuits with a confirmation request.
fn enforce_home_gate(
    ctx: &RuntimeContext,
    gate: Gate,
    principal: CallerPrincipal,
    confirmed: bool,
    entity_id: &str,
) -> AdkResult<Option<Value>> {
    match gate {
        Gate::Never => {
            ctx.traces.record_policy_denial();
            Err(AdkError::new(
                ErrorComponent::Guardrail,
                ErrorCategory::Forbidden,
                "quack.policy.never_domain",
                format!(
                    "entity '{entity_id}' is in a never-by-voice security domain and cannot be mutated"
                ),
            ))
        }
        Gate::Confirm if !confirmed && principal == CallerPrincipal::FamilyVoice => {
            Ok(Some(json!({
                "status": "confirmation_required",
                "entity_id": entity_id,
                "reason": "Sensitive domain requires explicit confirmation (confirmed: true)",
            })))
        }
        _ => Ok(None),
    }
}


pub(super) fn register_home_tools(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // home.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.list",
            "List voice-controllable Home Integration entities (allowlisted, or safe household domains when no allowlist is set) and their observed states.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let (home, action_version) = c
                        .home_adapter_with_version()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let ctx = c.clone();
                    let entities = tokio::task::spawn_blocking(move || {
                        let all = ctx.refresh_home_entities_at_version(home.as_ref(), action_version)?;
                        Ok::<_, String>(ctx.voice_visible_home_entities(all))
                    })
                    .await
                    .map_err(|e| tool_err(format!("home.list join error: {e}")))?
                    .map_err(tool_err)?;
                    Ok(json!({ "entities": entities }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // home.get
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.get",
            "Read observed state of one allowlisted Home Integration entity.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home_adapter()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let entity_id = args
                        .get("entity_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.get requires entity_id"))?
                        .to_string();
                    let eid_lookup = entity_id.clone();
                    let ent = tokio::task::spawn_blocking(move || home.try_get_entity(&eid_lookup))
                        .await
                        .map_err(|e| tool_err(format!("home.get join error: {e}")))?
                        .map_err(tool_err)?
                        .ok_or_else(|| tool_err(format!("entity '{entity_id}' not found")))?;
                    Ok(json!({ "entity": ent }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "entity_id": { "type": "string", "description": "Allowlisted entity_id (e.g. light.kitchen)." }
            },
            "required": ["entity_id"]
        })));
    }

    // home.set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.set",
            "Control an allowlisted Home Integration entity (e.g. turn light on/off) and return observed state.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home_adapter()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let entity_id = args
                        .get("entity_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.set requires entity_id"))?
                        .to_string();
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.set requires action"))?
                        .to_string();
                    let principal = CallerPrincipal::from_user_id(tctx.user_id());
                    let confirmed = args.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
                    let gate_ctx = c.clone();
                    let gate_id = entity_id.clone();
                    let gate = tokio::task::spawn_blocking(move || gate_ctx.resolve_home_gate(&gate_id))
                        .await
                        .map_err(|e| tool_err(format!("home.set join error: {e}")))?
                        .map_err(tool_err)?;
                    if let Some(ask) = enforce_home_gate(&c, gate, principal, confirmed, &entity_id)? {
                        return Ok(ask);
                    }
                    let params = args.clone();
                    let mut observed = tokio::task::spawn_blocking(move || {
                        home.set_entity(&entity_id, &action, &params)
                    })
                    .await
                    .map_err(|e| tool_err(format!("home.set join error: {e}")))?
                    .map_err(tool_err)?;
                    let pending_confirmation = observed
                        .attributes
                        .get(crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR)
                        .and_then(Value::as_bool)
                        == Some(true);
                    c.update_cached_home_entity(&observed);
                    if let Some(attrs) = observed.attributes.as_object_mut() {
                        attrs.remove(crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR);
                    }
                    Ok(json!({
                        "status": if pending_confirmation { "pending_confirmation" } else { "applied" },
                        "observed": observed,
                        "pending_confirmation": pending_confirmation,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "entity_id": { "type": "string", "description": "Allowlisted entity_id (e.g. light.kitchen, climate.living_room)." },
                "action": {
                    "type": "string",
                    "enum": [
                        "on",
                        "off",
                        "toggle",
                        "open",
                        "close",
                        "stop",
                        "set_hvac_mode",
                        "set_temperature",
                        "set_fan_mode",
                        "set_swing_mode",
                        "set_percentage",
                        "set_position"
                    ]
                },
                "brightness_pct": { "type": "integer", "description": "Optional light brightness 0..100." },
                "color_temp_kelvin": { "type": "integer", "description": "Optional light color temperature in Kelvin 1500..10000." },
                "rgb_color": {
                    "type": "array",
                    "items": { "type": "integer" },
                    "description": "Optional light RGB color as 3 integers 0..255 [r, g, b]."
                },
                "temperature": { "type": "number", "description": "Target climate temperature in Celsius (5.0..40.0, 0.5 step)." },
                "hvac_mode": { "type": "string", "description": "Target climate HVAC mode (e.g. off, heat, cool, heat_cool, auto, dry, fan_only)." },
                "fan_mode": { "type": "string", "description": "Target climate fan mode (e.g. auto, low, medium, high)." },
                "swing_mode": { "type": "string", "description": "Target climate swing mode (e.g. off, vertical, horizontal, both)." },
                "percentage": { "type": "integer", "description": "Target fan speed percentage 0..100." },
                "position": { "type": "integer", "description": "Target cover position percentage 0..100." },
                "confirmed": { "type": "boolean", "description": "Explicit user confirmation for sensitive domains." }
            },
            "required": ["entity_id", "action"]
        })));
    }

    // home.scene
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.scene",
            "Activate an allowlisted Home Integration scene.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home_adapter()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let scene_id = args
                        .get("scene_id")
                        .or_else(|| args.get("entity_id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.scene requires scene_id"))?
                        .to_string();
                    let principal = CallerPrincipal::from_user_id(tctx.user_id());
                    let confirmed = args.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
                    let gate_ctx = c.clone();
                    let gate_id = scene_id.clone();
                    let gate = tokio::task::spawn_blocking(move || gate_ctx.resolve_home_gate(&gate_id))
                        .await
                        .map_err(|e| tool_err(format!("home.scene join error: {e}")))?
                        .map_err(tool_err)?;
                    if let Some(ask) = enforce_home_gate(&c, gate, principal, confirmed, &scene_id)? {
                        return Ok(ask);
                    }
                    let undo = args.get("undo_receipt").and_then(Value::as_str).map(str::to_owned);
                    let observed = tokio::task::spawn_blocking(move || {
                        // Serialize readback with Undo validation across every principal. UI snapshots
                        // take only the short-lived selection lock, never the HA network lock.
                        let _command = c.scene_command.lock().unwrap();
                        if let Some(receipt) = &undo
                            && c.scene_selection().undo_target(receipt) != Some(scene_id.as_str())
                        {
                            return Err("Scene Undo receipt has expired".to_string());
                        }
                        let observed = home.activate_scene(&scene_id)?;
                        if observed.entity_id != scene_id {
                            return Err("Scene readback did not match the requested scene".to_string());
                        }
                        c.scene_selection.lock().unwrap().acknowledge(scene_id, undo.is_some());
                        c.update_cached_home_entity(&observed);
                        Ok(observed)
                    }).await.map_err(|e| tool_err(format!("home.scene join error: {e}")))?
                        .map_err(tool_err)?;
                    Ok(json!({
                        "status": "activated",
                        "observed": observed,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "scene_id": { "type": "string", "description": "Allowlisted scene_id (e.g. scene.movie_night)." }
            },
            "required": ["scene_id"]
        })));
    }
}
