// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Real Home Assistant REST API adapter (`HomeAdapter` implementation).
//!
//! Communicates with Home Assistant's standard REST API:
//! - `GET /api/states`
//! - `GET /api/states/<entity_id>`
//! - `POST /api/services/<domain>/<service>`
//!
//! Safety & reliability guarantees:
//! - Bounded 5 s HTTP timeout (configurable).
//! - Bearer token is never logged or included in `Debug` output.
//! - Static long-lived tokens or a dynamic [`HaTokenProvider`] (OAuth access tokens expire every
//!   30 minutes): the provider is called per request, and an HTTP `401` forces one fresh token +
//!   one retry. Auth failures are logged and returned, never silently swallowed.
//! - Unicode invisible-character & bidi-control sanitization on all returned friendly names,
//!   device classes, and states.
//! - Always performs an **observed-state readback** (`GET /api/states/<entity_id>`) after
//!   `set_entity` and `activate_scene` so callers never rely on optimistic assumptions.
//! - Runs HTTP requests on a dedicated single-threaded worker runtime so synchronous
//!   `HomeAdapter` calls never block or panic inside single-thread or multi-thread Tokio runtimes.

use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::policy::sanitize_text;
use crate::state::{HomeAdapter, HomeEntity};
use crate::voice::ensure_rustls_crypto_provider;

/// Default bounded timeout for Home Assistant LAN REST calls.
pub const DEFAULT_HA_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bounded timeout for full `GET /api/states` entity dumps, which carry the complete
/// household state table and can exceed 5 s on large installations or remote links.
pub const DEFAULT_HA_LIST_ENTITIES_TIMEOUT: Duration = Duration::from_secs(12);

/// Internal marker attribute set on a `HomeEntity` returned by `set_entity` when HA accepted
/// the service call asynchronously (`POST /api/services` returned `[]`) and the immediate
/// `GET /api/states/<id>` readback still returned pre-command stale state. Callers must NOT
/// clobber cached/optimistic UI state with such a stale readback; real confirmation arrives
/// via HA WebSocket `state_changed` or a later poll.
pub const PENDING_ASYNC_CONFIRM_ATTR: &str = "_quack_pending_confirm";

/// Short bounded settle delay before a single retry readback when HA returns `[]` and 0 ms
/// `GET /api/states/<id>` still shows pre-command state.
const ASYNC_READBACK_RETRY_DELAY: Duration = Duration::from_millis(120);

/// How long fetched Home Assistant room/area mappings stay cached before refreshing.
pub const DEFAULT_HA_AREA_CACHE_TTL: Duration = Duration::from_secs(300);

/// Backoff after a failed `POST /api/template` area fetch so offline/restricted HA instances
/// never incur extra per-poll latency.
const AREA_FETCH_ERROR_BACKOFF: Duration = Duration::from_secs(60);

/// Jinja2 template submitted to `POST /api/template` to fetch `entity_id -> area_name` in one call.
const HA_AREA_MAP_TEMPLATE: &str = "\
{% set ns = namespace(items=[]) %}\
{% for s in states %}\
{% set a = area_name(s.entity_id) %}\
{% if a %}{% set ns.items = ns.items + [(s.entity_id, a)] %}{% endif %}\
{% endfor %}\
{{ dict(ns.items) | to_json }}";

/// Dynamic bearer-token source for Home Assistant (e.g. OAuth `ha-auth.json` access tokens that
/// expire every 30 minutes). Called on the adapter's worker thread before **every** request, so
/// it may block briefly (read a file, refresh over HTTP). Must never log the token.
pub type HaTokenProvider = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Where the adapter gets its bearer token.
struct TokenSource {
    /// Token for each request (static token, or a provider that refreshes near expiry).
    provider: HaTokenProvider,
    /// Optional "force a fresh token now" callback used once after an HTTP 401. When `None`,
    /// the provider itself is asked again (it may re-read a token refreshed elsewhere).
    refresher: Option<HaTokenProvider>,
    kind: &'static str,
}

impl TokenSource {
    fn non_empty(res: Result<String, String>, what: &str) -> Result<String, String> {
        match res {
            Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
            Ok(_) => Err(format!("Home Assistant {what} returned an empty token")),
            Err(e) => Err(format!("Home Assistant {what} failed: {e}")),
        }
    }

    fn current(&self) -> Result<String, String> {
        Self::non_empty((self.provider)(), "token provider")
    }

    fn fresh(&self) -> Result<String, String> {
        match &self.refresher {
            Some(r) => Self::non_empty(r(), "token refresher"),
            None => Self::non_empty((self.provider)(), "token provider"),
        }
    }
}

enum HaCommand {
    ListEntities {
        reply: mpsc::SyncSender<Result<Vec<HomeEntity>, String>>,
    },
    GetEntity {
        entity_id: String,
        reply: mpsc::SyncSender<Result<Option<HomeEntity>, String>>,
    },
    SetEntity {
        entity_id: String,
        action: String,
        params: Value,
        reply: mpsc::SyncSender<Result<HomeEntity, String>>,
    },
    ActivateScene {
        scene_id: String,
        reply: mpsc::SyncSender<Result<HomeEntity, String>>,
    },
    FetchAreas {
        reply: mpsc::SyncSender<Result<HashMap<String, String>, String>>,
    },
}

#[derive(Debug, Default)]
struct AreaCacheState {
    last_success: Option<Instant>,
    last_attempt: Option<Instant>,
}

/// Real Home Assistant REST adapter backed by `reqwest` + `rustls`.
///
/// Token handling: a static long-lived token ([`Self::new`]) or a dynamic
/// [`HaTokenProvider`] ([`Self::with_token_provider`]) called per request. On HTTP `401` the
/// adapter forces a fresh token (refresher, else provider) and retries **once**; a second `401`
/// is surfaced as an error and logged (never silently turned into an empty entity list).
pub struct HttpHomeAssistantAdapter {
    base_url: String,
    timeout: Duration,
    token_kind: &'static str,
    tx: tokio::sync::mpsc::UnboundedSender<HaCommand>,
    areas: Arc<RwLock<HashMap<String, String>>>,
    area_cache_state: Arc<Mutex<AreaCacheState>>,
    area_cache_ttl: Duration,
}

impl fmt::Debug for HttpHomeAssistantAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpHomeAssistantAdapter")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("token_source", &self.token_kind)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl HttpHomeAssistantAdapter {
    /// Construct a new Home Assistant REST adapter with a static (long-lived) bearer token and
    /// bounded timeout (default 5 s).
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        timeout: Option<Duration>,
    ) -> Result<Self, String> {
        let token = bearer_token.into().trim().to_string();
        if token.is_empty() {
            return Err("Home Assistant bearer token must not be empty".into());
        }
        let provider: HaTokenProvider = Arc::new(move || Ok(token.clone()));
        Self::build(
            base_url.into(),
            TokenSource {
                provider,
                refresher: None,
                kind: "static",
            },
            timeout,
            true,
        )
    }

    /// Construct an adapter whose bearer token comes from `provider`, called before every
    /// request (e.g. `ha::auth::Auth::access_token`, which refreshes OAuth tokens a minute
    /// before their 30-minute expiry). On HTTP `401` the provider is asked again and the
    /// request retried once.
    pub fn with_token_provider(
        base_url: impl Into<String>,
        provider: HaTokenProvider,
        timeout: Option<Duration>,
    ) -> Result<Self, String> {
        Self::with_token_provider_and_refresher(base_url, provider, None, timeout)
    }

    /// Like [`Self::with_token_provider`], plus an explicit `refresher` that forces a brand-new
    /// token (e.g. an OAuth refresh-token grant ignoring the cached expiry). It is called once
    /// after an HTTP `401`, before the single retry.
    pub fn with_token_provider_and_refresher(
        base_url: impl Into<String>,
        provider: HaTokenProvider,
        refresher: Option<HaTokenProvider>,
        timeout: Option<Duration>,
    ) -> Result<Self, String> {
        Self::with_token_provider_refresher_checked(base_url, provider, refresher, timeout, true)
    }

    /// Like [`Self::with_token_provider_and_refresher`], explicitly controlling whether loopback
    /// addresses are allowed by the connection-time DNS SSRF guard (`false` in production).
    pub fn with_token_provider_refresher_checked(
        base_url: impl Into<String>,
        provider: HaTokenProvider,
        refresher: Option<HaTokenProvider>,
        timeout: Option<Duration>,
        allow_loopback: bool,
    ) -> Result<Self, String> {
        let kind = if refresher.is_some() {
            "provider+refresher"
        } else {
            "provider"
        };
        Self::build(
            base_url.into(),
            TokenSource {
                provider,
                refresher,
                kind,
            },
            timeout,
            allow_loopback,
        )
    }

    fn build(
        base_url: String,
        tokens: TokenSource,
        timeout: Option<Duration>,
        allow_loopback: bool,
    ) -> Result<Self, String> {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        if base_url.is_empty()
            || (!base_url.starts_with("http://") && !base_url.starts_with("https://"))
        {
            return Err("Home Assistant base_url must start with http:// or https://".into());
        }
        let timeout = timeout.unwrap_or(DEFAULT_HA_TIMEOUT);
        let list_entities_timeout = if timeout >= DEFAULT_HA_TIMEOUT {
            timeout.max(DEFAULT_HA_LIST_ENTITIES_TIMEOUT)
        } else {
            timeout
        };
        let client = build_ha_checked_client(&base_url, allow_loopback, timeout)
            .map_err(|e| format!("init HA http client: {e}"))?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HaCommand>();
        let worker_base = base_url.clone();
        let token_kind = tokens.kind;

        std::thread::Builder::new()
            .name("quack-ha-rest".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::error!(error = %e, "Home Assistant REST worker: runtime init failed");
                        return;
                    }
                };
                let inner = Arc::new(HaRestClient {
                    client,
                    base_url: worker_base,
                    tokens,
                    list_entities_timeout,
                });
                rt.block_on(async move {
                    while let Some(cmd) = rx.recv().await {
                        let inner = Arc::clone(&inner);
                        tokio::spawn(async move {
                            match cmd {
                                HaCommand::ListEntities { reply } => {
                                    let _ = reply.send(inner.list_entities().await);
                                }
                                HaCommand::GetEntity { entity_id, reply } => {
                                    let _ = reply.send(inner.get_entity(&entity_id).await);
                                }
                                HaCommand::SetEntity {
                                    entity_id,
                                    action,
                                    params,
                                    reply,
                                } => {
                                    let _ = reply.send(
                                        inner.set_entity(&entity_id, &action, &params).await,
                                    );
                                }
                                HaCommand::ActivateScene { scene_id, reply } => {
                                    let _ = reply.send(inner.activate_scene(&scene_id).await);
                                }
                                HaCommand::FetchAreas { reply } => {
                                    let _ = reply.send(inner.fetch_area_map().await);
                                }
                            }
                        });
                    }
                });
            })
            .map_err(|e| format!("spawn HA REST worker: {e}"))?;

        Ok(Self {
            base_url,
            timeout,
            token_kind,
            tx,
            areas: Arc::new(RwLock::new(HashMap::new())),
            area_cache_state: Arc::new(Mutex::new(AreaCacheState::default())),
            area_cache_ttl: DEFAULT_HA_AREA_CACHE_TTL,
        })
    }

    /// Optional helper: build adapter from `QUACK_HA_URL` + `QUACK_HA_TOKEN`.
    /// Returns `Ok(None)` cleanly when unconfigured (zero-HA boot path).
    pub fn from_env() -> Result<Option<Self>, String> {
        let url = std::env::var("QUACK_HA_URL").ok().filter(|s| !s.trim().is_empty());
        let token = std::env::var("QUACK_HA_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        match (url, token) {
            (Some(u), Some(t)) => Self::new(u, t, Some(DEFAULT_HA_TIMEOUT)).map(Some),
            _ => Ok(None),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// `GET /api/states` with the real error (auth, network, decode) instead of an empty list.
    /// Applies any already-cached room/area names without adding extra HTTP round trips.
    pub fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HaCommand::ListEntities { reply: reply_tx })
            .map_err(|_| "Home Assistant worker channel closed".to_string())?;
        let mut entities = reply_rx
            .recv()
            .map_err(|_| "Home Assistant worker dropped reply".to_string())??;
        self.apply_cached_areas(&mut entities);
        Ok(entities)
    }

    /// `GET /api/states/<entity_id>`: `Ok(None)` for 404, `Err` for auth/network failures.
    pub fn try_get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HaCommand::GetEntity {
                entity_id: entity_id.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "Home Assistant worker channel closed".to_string())?;
        let mut entity = reply_rx
            .recv()
            .map_err(|_| "Home Assistant worker dropped reply".to_string())??;
        if let Some(ref mut ent) = entity {
            self.apply_cached_areas(std::slice::from_mut(ent));
        }
        Ok(entity)
    }

    /// Fetch `entity_id -> area_name` via `POST /api/template` and update the local room cache.
    pub fn refresh_areas(&self) -> Result<HashMap<String, String>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HaCommand::FetchAreas { reply: reply_tx })
            .map_err(|_| "Home Assistant worker channel closed".to_string())?;
        let res = reply_rx
            .recv()
            .map_err(|_| "Home Assistant worker dropped reply".to_string())?;
        let now = Instant::now();
        {
            let mut st = self.area_cache_state.lock().unwrap();
            st.last_attempt = Some(now);
            if res.is_ok() {
                st.last_success = Some(now);
            }
        }
        if let Ok(ref map) = res {
            *self.areas.write().unwrap() = map.clone();
        }
        res
    }

    /// Snapshot of the cached `entity_id -> area_name` room map.
    pub fn cached_areas(&self) -> HashMap<String, String> {
        self.areas.read().unwrap().clone()
    }

    /// Apply cached room names onto `entities` (`attributes["area_name"]`) without overwriting
    /// any non-empty `area_name` already present.
    pub fn apply_cached_areas(&self, entities: &mut [HomeEntity]) {
        let map = self.areas.read().unwrap();
        if map.is_empty() {
            return;
        }
        for ent in entities {
            let has_area = ent
                .attributes
                .get("area_name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_area
                && let Some(area) = map.get(&ent.entity_id)
                && let Some(obj) = ent.attributes.as_object_mut()
            {
                obj.insert("area_name".to_string(), json!(area));
            }
        }
    }

    /// Refresh HA room names if the cache is stale (subject to TTL + error backoff) with
    /// graceful fallback when `POST /api/template` is unavailable.
    pub fn refresh_areas_if_stale(&self) {
        let should_fetch = {
            let st = self.area_cache_state.lock().unwrap();
            if let Some(last_ok) = st.last_success
                && last_ok.elapsed() < self.area_cache_ttl
            {
                false
            } else if let Some(last_try) = st.last_attempt
                && last_try.elapsed() < AREA_FETCH_ERROR_BACKOFF
            {
                false
            } else {
                true
            }
        };
        if !should_fetch {
            return;
        }
        if let Err(err) = self.refresh_areas() {
            tracing::debug!(error = %err, "Home Assistant area enrichment unavailable; continuing without room tabs");
        }
    }
}

impl HomeAdapter for HttpHomeAssistantAdapter {
    fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        HttpHomeAssistantAdapter::try_list_entities(self)
    }

    fn try_get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        HttpHomeAssistantAdapter::try_get_entity(self, entity_id)
    }

    fn enrich_areas_in_place(&self, entities: &mut [HomeEntity]) {
        self.refresh_areas_if_stale();
        self.apply_cached_areas(entities);
    }

    fn list_entities(&self) -> Vec<HomeEntity> {
        match self.try_list_entities() {
            Ok(entities) => entities,
            Err(e) => {
                tracing::warn!(error = %e, "Home Assistant list_entities failed; returning no entities");
                Vec::new()
            }
        }
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        match self.try_get_entity(entity_id) {
            Ok(ent) => ent,
            Err(e) => {
                tracing::warn!(error = %e, entity_id, "Home Assistant get_entity failed");
                None
            }
        }
    }

    fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HaCommand::SetEntity {
                entity_id: entity_id.to_string(),
                action: action.to_string(),
                params: params.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "Home Assistant worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Home Assistant worker dropped reply".to_string())?
    }

    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HaCommand::ActivateScene {
                scene_id: scene_id.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "Home Assistant worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Home Assistant worker dropped reply".to_string())?
    }
}

struct HaRestClient {
    client: reqwest::Client,
    base_url: String,
    tokens: TokenSource,
    list_entities_timeout: Duration,
}

impl HaRestClient {
    /// Send a request with the current bearer token; on HTTP 401 force a fresh token and retry
    /// exactly once. A failed refresh or a second 401 is logged and returned as an error.
    async fn send_authed<F>(&self, label: &str, build: F) -> Result<reqwest::Response, String>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let token = self.tokens.current().inspect_err(|e| {
            tracing::warn!(request = label, error = %e, "Home Assistant: no access token");
        })?;
        let resp = build(&token)
            .send()
            .await
            .map_err(|e| format!("HA {label} error: {e}"))?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }

        tracing::warn!(
            request = label,
            "Home Assistant rejected the access token (HTTP 401); refreshing and retrying once"
        );
        let fresh = self.tokens.fresh().map_err(|e| {
            let msg = format!("HA {label} HTTP 401 Unauthorized and token refresh failed: {e}");
            tracing::warn!(request = label, error = %e, "Home Assistant token refresh failed");
            msg
        })?;
        let retry = build(&fresh)
            .send()
            .await
            .map_err(|e| format!("HA {label} retry error: {e}"))?;
        if retry.status() == reqwest::StatusCode::UNAUTHORIZED {
            tracing::warn!(
                request = label,
                "Home Assistant still returns HTTP 401 after a token refresh (link expired or revoked?)"
            );
            return Err(format!(
                "HA {label} HTTP 401 Unauthorized after token refresh (Home Assistant link expired or revoked?)"
            ));
        }
        Ok(retry)
    }

    async fn list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        let url = format!("{}/api/states", self.base_url);
        let list_timeout = self.list_entities_timeout;
        let resp = self
            .send_authed("GET /api/states", |tok| {
                self.client
                    .get(&url)
                    .bearer_auth(tok)
                    .timeout(list_timeout)
            })
            .await?;
        if !resp.status().is_success() {
            return Err(format!("HA GET /api/states HTTP {}", resp.status()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| sanitize_text(s.trim(), 64))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let bytes = resp.bytes().await.map_err(|e| {
            let kind = if e.is_timeout() { "timeout" } else { "io" };
            format!("HA /api/states read body ({kind}): {e}")
        })?;
        let items: Vec<Value> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "HA /api/states JSON decode (content_type={content_type}, bytes={}): {e}",
                bytes.len()
            )
        })?;
        Ok(items.into_iter().filter_map(parse_ha_state).collect())
    }

    async fn get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        let clean_id = validate_entity_id(entity_id)?;
        let url = format!("{}/api/states/{}", self.base_url, clean_id);
        let label = format!("GET /api/states/{clean_id}");
        let resp = self
            .send_authed(&label, |tok| self.client.get(&url).bearer_auth(tok))
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("HA {label} HTTP {}", resp.status()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("HA state JSON decode: {e}"))?;
        Ok(parse_ha_state(body))
    }

    async fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let clean_id = validate_entity_id(entity_id)?;
        let domain = clean_id.split('.').next().unwrap_or("");

        // Home Assistant's `climate` domain has no `climate/toggle` service (returns HTTP 400),
        // and some climate integrations do not implement `climate/turn_on` (feature bit 128).
        // Resolve "toggle" on climate by inspecting current state and falling back to `set_hvac_mode`
        // when `TURN_ON` is unsupported.
        let mut effective_params = params.clone();
        let effective_action = if domain == "climate" && action.trim().eq_ignore_ascii_case("toggle") {
            let current = self
                .get_entity(&clean_id)
                .await?
                .ok_or_else(|| format!("climate entity '{clean_id}' not found"))?;
            if current.state.trim().eq_ignore_ascii_case("off") {
                let supported_features = current
                    .attributes
                    .get("supported_features")
                    .and_then(Value::as_u64);
                let supports_turn_on = supported_features.is_none_or(|bits| (bits & 128) != 0);
                let fallback_mode = current
                    .attributes
                    .get("hvac_modes")
                    .and_then(Value::as_array)
                    .and_then(|modes| {
                        let strs: Vec<&str> = modes
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|m| !m.eq_ignore_ascii_case("off"))
                            .collect();
                        for pref in ["heat_cool", "auto", "cool", "heat"] {
                            if let Some(&m) = strs.iter().find(|m| m.eq_ignore_ascii_case(pref)) {
                                return Some(m.to_string());
                            }
                        }
                        strs.first().map(|s| (*s).to_string())
                    });
                if !supports_turn_on
                    && let Some(mode) = fallback_mode
                {
                    if let Some(obj) = effective_params.as_object_mut() {
                        obj.insert("hvac_mode".to_string(), Value::String(mode));
                    } else {
                        effective_params = json!({ "hvac_mode": mode });
                    }
                    "set_hvac_mode"
                } else {
                    "on"
                }
            } else {
                "off"
            }
        } else {
            action
        };

        let (service, payload) =
            build_ha_service_payload(domain, effective_action, &clean_id, &effective_params)?;

        let url = format!("{}/api/services/{}/{}", self.base_url, domain, service);
        let label = format!("POST /api/services/{domain}/{service}");
        let resp = self
            .send_authed(&label, |tok| {
                self.client.post(&url).bearer_auth(tok).json(&payload)
            })
            .await?;
        if !resp.status().is_success() {
            return Err(format!("HA {label} HTTP {}", resp.status()));
        }

        // HA's `POST /api/services` response body already includes the updated state object(s)
        // when the integration applied the change synchronously. Prefer that directly so we avoid
        // an unnecessary extra GET and never race with stale state.
        if let Ok(Value::Array(changed)) = resp.json::<Value>().await {
            for item in changed {
                if item.get("entity_id").and_then(Value::as_str).map(str::trim) == Some(clean_id.as_str())
                    && let Some(ent) = parse_ha_state(item)
                {
                    return Ok(ent);
                }
            }
        }

        // Async integrations (Zigbee/Z-Wave/Matter/Tuya/IR) return `[]` from POST /api/services
        // and report the new state milliseconds to seconds later. Read back once; if still stale,
        // wait briefly and retry once before tagging as pending async confirmation so callers do
        // not overwrite optimistic UI state with pre-command stale state.
        let mut observed = self
            .get_entity(&clean_id)
            .await?
            .ok_or_else(|| format!("entity '{clean_id}' missing on observed-state readback"))?;
        if state_matches_requested_action(domain, effective_action, params, &observed) {
            return Ok(observed);
        }

        tokio::time::sleep(ASYNC_READBACK_RETRY_DELAY).await;
        if let Some(retry) = self.get_entity(&clean_id).await? {
            observed = retry;
            if state_matches_requested_action(domain, effective_action, params, &observed) {
                return Ok(observed);
            }
        }

        if let Some(obj) = observed.attributes.as_object_mut() {
            obj.insert(PENDING_ASYNC_CONFIRM_ATTR.to_string(), json!(true));
        }
        Ok(observed)
    }

    async fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let clean_id = validate_entity_id(scene_id)?;
        if !clean_id.starts_with("scene.") {
            return Err(format!("scene_id '{clean_id}' must be in the 'scene.' domain"));
        }
        let url = format!("{}/api/services/scene/turn_on", self.base_url);
        let payload = json!({ "entity_id": clean_id });
        let label = "POST /api/services/scene/turn_on";
        let resp = self
            .send_authed(label, |tok| {
                self.client.post(&url).bearer_auth(tok).json(&payload)
            })
            .await?;
        if !resp.status().is_success() {
            return Err(format!("HA {label} HTTP {}", resp.status()));
        }

        // Always read back real observed state after activating the scene.
        self.get_entity(&clean_id)
            .await?
            .ok_or_else(|| format!("scene '{clean_id}' missing on observed-state readback"))
    }

    async fn fetch_area_map(&self) -> Result<HashMap<String, String>, String> {
        let url = format!("{}/api/template", self.base_url);
        let payload = json!({ "template": HA_AREA_MAP_TEMPLATE });
        let resp = self
            .send_authed("POST /api/template", |tok| {
                self.client.post(&url).bearer_auth(tok).json(&payload)
            })
            .await?;
        if !resp.status().is_success() {
            return Err(format!("HA POST /api/template HTTP {}", resp.status()));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| format!("HA /api/template body read: {e}"))?;
        let raw_map: HashMap<String, Value> = serde_json::from_str(body.trim())
            .map_err(|e| format!("HA /api/template JSON decode: {e}"))?;
        let mut clean = HashMap::with_capacity(raw_map.len());
        for (entity_id, val) in raw_map {
            if let Some(area) = val.as_str() {
                let sanitized = sanitize_text(area.trim(), 64);
                if !sanitized.is_empty() {
                    clean.insert(sanitize_text(entity_id.trim(), 128), sanitized);
                }
            }
        }
        Ok(clean)
    }
}

fn validate_entity_id(entity_id: &str) -> Result<String, String> {
    let trimmed = entity_id.trim();
    let Some((domain, object_id)) = trimmed.split_once('.') else {
        return Err(format!("invalid entity_id '{trimmed}' (expected domain.object_id)"));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if !valid_part(domain) || !valid_part(object_id) {
        return Err(format!("invalid entity_id '{trimmed}'"));
    }
    Ok(trimmed.to_string())
}

fn map_action_to_ha_service(domain: &str, action: &str) -> Result<&'static str, String> {
    let norm = action.trim().to_ascii_lowercase();
    match (domain, norm.as_str()) {
        ("climate", "set_hvac_mode") => Ok("set_hvac_mode"),
        ("climate", "set_temperature") => Ok("set_temperature"),
        ("climate", "set_fan_mode") => Ok("set_fan_mode"),
        ("climate", "set_swing_mode") => Ok("set_swing_mode"),
        ("climate", "off" | "turn_off") => Ok("set_hvac_mode"),
        ("climate", "toggle") => Err(
            "climate domain does not support 'toggle'; use 'on', 'off', or 'set_hvac_mode'".into(),
        ),
        ("fan", "set_percentage") => Ok("set_percentage"),
        ("fan", "set_fan_mode") => Ok("set_preset_mode"),
        ("cover", "set_position" | "set_cover_position") => Ok("set_cover_position"),
        ("cover", "open" | "open_cover" | "on") => Ok("open_cover"),
        ("cover", "close" | "close_cover" | "off") => Ok("close_cover"),
        ("cover", "stop" | "stop_cover") => Ok("stop_cover"),
        ("cover", "toggle") => Ok("toggle"),
        ("valve", "open" | "open_valve" | "on") => Ok("open_valve"),
        ("valve", "close" | "close_valve" | "off") => Ok("close_valve"),
        (_, "on" | "turn_on") => Ok("turn_on"),
        (_, "off" | "turn_off") => Ok("turn_off"),
        (_, "toggle") => Ok("toggle"),
        (_, "open") => Ok("open"),
        (_, "close") => Ok("close"),
        _ => Err(format!(
            "unsupported Home Assistant action '{action}' for domain '{domain}'"
        )),
    }
}

fn clamped_u64(val: &Value, min: u64, max: u64) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        Some(u.clamp(min, max))
    } else if let Some(i) = val.as_i64() {
        if i <= 0 {
            Some(min)
        } else {
            Some((i as u64).clamp(min, max))
        }
    } else if let Some(f) = val.as_f64().filter(|f| f.is_finite()) {
        Some(f.round().clamp(min as f64, max as f64) as u64)
    } else {
        None
    }
}

fn sanitized_mode(params: &Value, key: &str) -> Option<String> {
    let raw = params.get(key).and_then(Value::as_str)?;
    let cleaned: String = sanitize_text(raw.trim(), 32)
        .trim()
        .chars()
        .take(32)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Build the validated/clamped Home Assistant service name and JSON payload for a `set_entity` call.
pub(crate) fn build_ha_service_payload(
    domain: &str,
    action: &str,
    entity_id: &str,
    params: &Value,
) -> Result<(&'static str, Value), String> {
    let service = map_action_to_ha_service(domain, action)?;
    let norm = action.trim().to_ascii_lowercase();

    let mut payload = serde_json::Map::new();
    payload.insert("entity_id".into(), json!(entity_id));

    if let Some(brightness_pct) = params
        .get("brightness_pct")
        .and_then(|v| clamped_u64(v, 0, 100))
    {
        payload.insert("brightness_pct".into(), json!(brightness_pct));
    }

    if let Some(kelvin) = params
        .get("color_temp_kelvin")
        .and_then(|v| clamped_u64(v, 1500, 10000))
    {
        payload.insert("color_temp_kelvin".into(), json!(kelvin));
    } else if let Some(arr) = params.get("rgb_color").and_then(Value::as_array) {
        if arr.len() == 3 {
            let rgb: Option<Vec<u64>> = arr.iter().map(|v| clamped_u64(v, 0, 255)).collect();
            if let Some(rgb) = rgb {
                payload.insert("rgb_color".into(), json!(rgb));
            }
        }
    }

    if let Some(raw_temp) = params
        .get("temperature")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
    {
        let clamped = raw_temp.clamp(5.0, 40.0);
        let rounded = (clamped * 2.0).round() / 2.0;
        payload.insert("temperature".into(), json!(rounded));
    }

    if service == "set_hvac_mode" {
        if domain == "climate" && matches!(norm.as_str(), "off" | "turn_off") {
            payload.insert("hvac_mode".into(), json!("off"));
        } else if let Some(mode) = sanitized_mode(params, "hvac_mode") {
            payload.insert("hvac_mode".into(), json!(mode));
        }
    }

    // Home Assistant's climate.set_temperature supports an optional hvac_mode.
    if service == "set_temperature" {
        if let Some(mode) = sanitized_mode(params, "hvac_mode") {
            payload.insert("hvac_mode".into(), json!(mode));
        }
    }

    if service == "set_fan_mode" {
        if let Some(mode) = sanitized_mode(params, "fan_mode") {
            payload.insert("fan_mode".into(), json!(mode));
        }
    }

    if service == "set_preset_mode" {
        if let Some(mode) = sanitized_mode(params, "fan_mode") {
            payload.insert("preset_mode".into(), json!(mode));
        }
    }

    if service == "set_swing_mode" {
        if let Some(mode) = sanitized_mode(params, "swing_mode") {
            payload.insert("swing_mode".into(), json!(mode));
        }
    }

    if let Some(pct) = params.get("percentage").and_then(|v| clamped_u64(v, 0, 100)) {
        payload.insert("percentage".into(), json!(pct));
    }

    if let Some(pos) = params.get("position").and_then(|v| clamped_u64(v, 0, 100)) {
        payload.insert("position".into(), json!(pos));
    }

    match service {
        "set_temperature" if !payload.contains_key("temperature") => {
            return Err("action 'set_temperature' requires a finite 'temperature' parameter".into());
        }
        "set_hvac_mode" if !payload.contains_key("hvac_mode") => {
            return Err("action 'set_hvac_mode' requires a non-empty 'hvac_mode' parameter".into());
        }
        "set_fan_mode" if !payload.contains_key("fan_mode") => {
            return Err("action 'set_fan_mode' requires a non-empty 'fan_mode' parameter".into());
        }
        "set_preset_mode" if !payload.contains_key("preset_mode") => {
            return Err("action 'set_fan_mode' requires a non-empty 'fan_mode' parameter".into());
        }
        "set_swing_mode" if !payload.contains_key("swing_mode") => {
            return Err("action 'set_swing_mode' requires a non-empty 'swing_mode' parameter".into());
        }
        "set_percentage" if !payload.contains_key("percentage") => {
            return Err("action 'set_percentage' requires a 'percentage' parameter".into());
        }
        "set_cover_position" if !payload.contains_key("position") => {
            return Err("action 'set_position' requires a 'position' parameter".into());
        }
        _ => {}
    }

    Ok((service, Value::Object(payload)))
}

fn state_matches_requested_action(
    domain: &str,
    action: &str,
    params: &Value,
    observed: &HomeEntity,
) -> bool {
    let norm = action.trim().to_ascii_lowercase();
    let state = observed.state.trim().to_ascii_lowercase();
    match (domain, norm.as_str()) {
        ("climate", "on" | "turn_on") => {
            !matches!(state.as_str(), "off" | "unavailable" | "unknown")
        }
        ("climate", "off" | "turn_off") => state == "off",
        ("climate", "set_hvac_mode") => params
            .get("hvac_mode")
            .and_then(Value::as_str)
            .is_none_or(|m| state == m.trim().to_ascii_lowercase()),
        ("climate", "set_temperature") => params
            .get("temperature")
            .and_then(Value::as_f64)
            .is_none_or(|target| {
                let rounded = (target.clamp(5.0, 40.0) * 2.0).round() / 2.0;
                observed
                    .attributes
                    .get("temperature")
                    .and_then(Value::as_f64)
                    .is_some_and(|obs| (obs - rounded).abs() <= 0.1)
            }),
        ("cover", "open" | "open_cover" | "on") => {
            matches!(state.as_str(), "open" | "opening")
        }
        ("cover", "close" | "close_cover" | "off") => {
            matches!(state.as_str(), "closed" | "closing")
        }
        ("cover", "set_position" | "set_cover_position") => params
            .get("position")
            .and_then(|v| clamped_u64(v, 0, 100))
            .is_none_or(|target| {
                observed
                    .attributes
                    .get("current_position")
                    .and_then(Value::as_u64)
                    == Some(target)
            }),
        ("fan", "set_percentage") => params
            .get("percentage")
            .and_then(|v| clamped_u64(v, 0, 100))
            .is_none_or(|target| {
                if target == 0 {
                    state == "off"
                } else {
                    observed.attributes.get("percentage").and_then(Value::as_u64) == Some(target)
                }
            }),
        (_, "on" | "turn_on") => !matches!(state.as_str(), "off" | "unavailable" | "unknown"),
        (_, "off" | "turn_off") => state == "off",
        _ => true,
    }
}

/// Parse and sanitize a raw Home Assistant state JSON object (from REST or WS `state_changed`).
pub fn parse_ha_state_value(raw: Value) -> Option<HomeEntity> {
    parse_ha_state(raw)
}

fn parse_ha_state(raw: Value) -> Option<HomeEntity> {
    let entity_id = raw.get("entity_id")?.as_str()?.trim().to_string();
    if entity_id.is_empty() {
        return None;
    }
    let domain = entity_id.split('.').next().unwrap_or("").to_string();
    let raw_state = raw.get("state").and_then(Value::as_str).unwrap_or("unknown");
    let state = sanitize_text(raw_state, 64);

    let attrs = raw.get("attributes").cloned().unwrap_or_else(|| json!({}));
    let raw_friendly = attrs
        .get("friendly_name")
        .and_then(Value::as_str)
        .unwrap_or(&entity_id);
    let friendly_name = sanitize_text(raw_friendly, 128);
    let raw_device_class = attrs
        .get("device_class")
        .and_then(Value::as_str)
        .unwrap_or("");
    let device_class = sanitize_text(raw_device_class, 64);

    let sanitized_attrs = sanitize_json_strings(attrs, 0);

    Some(HomeEntity {
        entity_id,
        domain,
        friendly_name,
        device_class,
        state,
        attributes: sanitized_attrs,
    })
}

fn sanitize_json_strings(v: Value, depth: usize) -> Value {
    if depth > 4 {
        return Value::Null;
    }
    match v {
        Value::String(s) => Value::String(sanitize_text(&s, 256)),
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .take(32)
                .map(|x| sanitize_json_strings(x, depth + 1))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .take(96)
                .map(|(k, val)| (sanitize_text(&k, 64), sanitize_json_strings(val, depth + 1)))
                .collect(),
        ),
        other => other,
    }
}

/// Filename of Home Assistant credentials in `<state_dir>/ha-auth.json` (mode `0600`).
/// Schema matches `crates/quack/src/ha/auth.rs::Tokens`.
pub const HA_AUTH_FILE: &str = "ha-auth.json";

/// Marker file created in `<state_dir>/ha-disabled` when the user explicitly disconnects
/// Home Assistant from the Companion app so static config/env tokens do not silently reattach.
pub const HA_DISABLED_FILE: &str = "ha-disabled";

/// Advisory cross-process lock file in `<state_dir>/ha-auth.lock` (mode `0600`) serializing
/// all reads, refreshes, writes, and deletes of `ha-auth.json` and `ha-disabled` across both
/// in-process threads (`quack-agent` + `quack`) and helper processes (`quack web-login`).
pub const HA_AUTH_LOCK_FILE: &str = "ha-auth.lock";

/// Process-wide mutex backing [`lock_ha_auth_file`].
pub fn ha_auth_file_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Exclusive intra-process + cross-process (`flock(LOCK_EX)`) lock guard for `<state_dir>/ha-auth.json`
/// and `<state_dir>/ha-disabled`. Field drop order releases the kernel file lock before releasing
/// the in-process mutex.
pub struct HaAuthFileGuard {
    _file: std::fs::File,
    _in_process: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
fn resolve_trusted_lock_dir(
    dir: &std::path::Path,
    is_root: bool,
) -> std::io::Result<(std::path::PathBuf, Option<(u32, u32)>)> {
    use std::os::unix::fs::MetadataExt;

    let dir_meta = std::fs::symlink_metadata(dir)?;
    if !is_root {
        if !dir_meta.file_type().is_dir() && !dir_meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ha-auth lock parent is not a directory",
            ));
        }
        return Ok((dir.to_path_buf(), None));
    }

    if dir_meta.file_type().is_symlink() {
        let parent_dir = match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => std::path::Path::new("."),
        };
        let parent_meta = std::fs::metadata(parent_dir)?;
        let trusted_parent = parent_meta.uid() == 0 && (parent_meta.mode() & 0o002) == 0;
        if dir_meta.uid() != 0 || !trusted_parent {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to chown ha-auth.lock under untrusted symlink directory",
            ));
        }
        let real_dir = std::fs::canonicalize(dir)?;
        let real_meta = std::fs::symlink_metadata(&real_dir)?;
        if !real_meta.is_dir() || real_meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "resolved ha-auth directory is not a regular directory",
            ));
        }
        return Ok((real_dir, Some((real_meta.uid(), real_meta.gid()))));
    }

    if !dir_meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ha-auth lock parent is not a directory",
        ));
    }
    Ok((dir.to_path_buf(), Some((dir_meta.uid(), dir_meta.gid()))))
}

/// Acquire both the in-process mutex and an exclusive cross-process `flock(LOCK_EX)` on
/// `<state_dir>/ha-auth.lock` for the directory holding `auth_path`.
pub fn lock_ha_auth_file(auth_path: &std::path::Path) -> std::io::Result<HaAuthFileGuard> {
    let in_process = ha_auth_file_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = match auth_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    std::fs::create_dir_all(dir)?;

    #[cfg(unix)]
    let file = {
        use std::ffi::c_int;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        const LOCK_EX: c_int = 2;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: c_int = 0o100000;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        const O_NOFOLLOW: c_int = 0o400000;
        #[cfg(target_vendor = "apple")]
        const O_NOFOLLOW: c_int = 0x0100;

        unsafe extern "C" {
            fn flock(fd: c_int, operation: c_int) -> c_int;
            fn geteuid() -> u32;
            fn fchown(fd: c_int, owner: u32, group: u32) -> c_int;
        }

        // SAFETY: geteuid has no preconditions.
        let is_root = unsafe { geteuid() } == 0;
        let (lock_dir, chown_owner) = resolve_trusted_lock_dir(dir, is_root)?;
        let lock_path = lock_dir.join(HA_AUTH_LOCK_FILE);

        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&lock_path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ha-auth.lock is not a regular file",
            ));
        }
        if let Some((uid, gid)) = chown_owner {
            // SAFETY: `file` is an open file descriptor owned by this function.
            if unsafe { fchown(file.as_raw_fd(), uid, gid) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        loop {
            // SAFETY: `file` is an open file descriptor owned by this function.
            if unsafe { flock(file.as_raw_fd(), LOCK_EX) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        file
    };

    #[cfg(not(unix))]
    let file = {
        let lock_path = dir.join(HA_AUTH_LOCK_FILE);
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)?
    };

    Ok(HaAuthFileGuard {
        _file: file,
        _in_process: in_process,
    })
}

fn ha_allow_lan_policy(allow_loopback: bool) -> crate::security::SsrfPolicy {
    crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpAndHttps,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: true,
    }
}

fn ha_public_only_policy() -> crate::security::SsrfPolicy {
    crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpsOnly,
        allow_loopback: false,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: true,
    }
}

/// Validate a single resolved IP address against the Home Assistant destination policy:
/// blocks unspecified/multicast/broadcast/link-local/metadata (and loopback unless allowed),
/// and enforces LAN/private/CGNAT/ULA-only for cleartext `http://`.
pub fn validate_ha_resolved_ip(
    ip: std::net::IpAddr,
    require_lan_ip: bool,
    allow_loopback: bool,
) -> Result<(), String> {
    if crate::security::is_blocked_ip(ip, ha_allow_lan_policy(allow_loopback)) {
        return Err(format!("Home Assistant destination IP {ip} is blocked"));
    }
    if require_lan_ip && !crate::security::is_blocked_ip(ip, ha_public_only_policy()) {
        return Err(format!(
            "Home Assistant cleartext http:// resolved to public IP {ip}; use https://"
        ));
    }
    Ok(())
}

struct CheckedHaDnsResolver {
    require_lan_ip: bool,
    allow_loopback: bool,
}

impl reqwest::dns::Resolve for CheckedHaDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let require_lan_ip = self.require_lan_ip;
        let allow_loopback = self.allow_loopback;
        Box::pin(async move {
            let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if resolved.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no addresses resolved for Home Assistant host",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &resolved {
                if let Err(msg) = validate_ha_resolved_ip(addr.ip(), require_lan_ip, allow_loopback) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        msg,
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let addrs: reqwest::dns::Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

/// Build a `reqwest::Client` for Home Assistant with redirects disabled, literal-IP validation,
/// and a connection-time DNS resolver enforcing blocked-IP and LAN-only cleartext HTTP checks.
pub fn build_ha_checked_client(
    hass_url: &str,
    allow_loopback: bool,
    timeout: Duration,
) -> Result<reqwest::Client, HaOAuthError> {
    let parsed = reqwest::Url::parse(hass_url.trim())
        .map_err(|_| HaOAuthError::Refused("invalid Home Assistant URL".into()))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(HaOAuthError::Refused(
            "Home Assistant URL must use http:// or https://".into(),
        ));
    }
    let require_lan_ip = scheme == "http";
    let host_str = parsed
        .host_str()
        .ok_or_else(|| HaOAuthError::Refused("Home Assistant URL missing host".into()))?;
    if let Some(ip) = crate::security::parse_url_host_ip(host_str) {
        validate_ha_resolved_ip(ip, require_lan_ip, allow_loopback)
            .map_err(HaOAuthError::Refused)?;
    } else {
        let lower = host_str.trim_end_matches('.').to_ascii_lowercase();
        if (lower == "localhost" || lower.ends_with(".localhost")) && !allow_loopback {
            return Err(HaOAuthError::Refused(
                "loopback Home Assistant URLs are not allowed".into(),
            ));
        }
    }
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .dns_resolver(Arc::new(CheckedHaDnsResolver {
            require_lan_ip,
            allow_loopback,
        }))
        .build()
        .map_err(|e| HaOAuthError::Unreachable(format!("HTTP client error: {e}")))
}

/// Persisted Home Assistant OAuth2 or Long-Lived Access Token record (`<state_dir>/ha-auth.json`).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredHaAuth {
    /// Home Assistant origin (`http://ha.example:8123` or `https://ha.example`).
    pub hass_url: String,
    /// OAuth IndieAuth client ID (`http://<quack>:<port>/`), empty for a Long-Lived Access Token.
    #[serde(default)]
    pub client_id: String,
    pub access_token: String,
    /// Empty for a Long-Lived Access Token (which must never be refreshed via `/auth/token`).
    #[serde(default)]
    pub refresh_token: String,
    /// Epoch seconds when `access_token` expires (`0` for non-expiring Long-Lived Access Tokens).
    #[serde(default)]
    pub expires_at: u64,
}

impl StoredHaAuth {
    pub fn is_llat(&self) -> bool {
        self.refresh_token.trim().is_empty()
    }

    /// Stable over ordinary access-token refreshes. A replacement grant or origin is a new link.
    pub(crate) fn flock_identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let grant = if self.is_llat() { &self.access_token } else { &self.refresh_token };
        let mut hash = Sha256::new();
        for item in [&self.hass_url, &self.client_id, grant] {
            hash.update((item.len() as u64).to_be_bytes());
            hash.update(item.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
}

impl fmt::Debug for StoredHaAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredHaAuth")
            .field("hass_url", &self.hass_url)
            .field("client_id", &self.client_id)
            .field("access_token", &"<redacted>")
            .field("has_refresh_token", &!self.refresh_token.trim().is_empty())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HaOAuthError {
    Refused(String),
    Unreachable(String),
}

impl fmt::Display for HaOAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HaOAuthError::Refused(msg) | HaOAuthError::Unreachable(msg) => f.write_str(msg),
        }
    }
}

pub fn load_stored_ha_auth(path: &std::path::Path) -> Result<Option<StoredHaAuth>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<StoredHaAuth>(&raw)
            .map(Some)
            .map_err(|e| format!("parse {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn ha_now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn ha_form_encode(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("https://ha.example/").expect("static url");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or("").to_string()
}

fn parse_ha_token_response(
    hass_url: &str,
    client_id: &str,
    existing_refresh: &str,
    status: reqwest::StatusCode,
    body: &str,
) -> Result<StoredHaAuth, HaOAuthError> {
    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
    match status.as_u16() {
        200 => {
            let access = parsed["access_token"].as_str().unwrap_or("").trim();
            if access.is_empty() {
                return Err(HaOAuthError::Unreachable(
                    "Home Assistant returned no access_token".into(),
                ));
            }
            let refresh = parsed["refresh_token"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(existing_refresh)
                .to_string();
            let expires_in = parsed["expires_in"].as_u64().unwrap_or(1800);
            Ok(StoredHaAuth {
                hass_url: hass_url.trim_end_matches('/').to_string(),
                client_id: client_id.to_string(),
                access_token: access.to_string(),
                refresh_token: refresh,
                expires_at: ha_now_epoch_secs().saturating_add(expires_in),
            })
        }
        400 | 401 | 403 => {
            let code = parsed["error"].as_str().unwrap_or("auth_refused");
            Err(HaOAuthError::Refused(format!(
                "Home Assistant refused authorization ({code})"
            )))
        }
        code => Err(HaOAuthError::Unreachable(format!(
            "Home Assistant token endpoint returned HTTP {code}"
        ))),
    }
}

/// Exchange a Home Assistant IndieAuth OAuth2 authorization code for access + refresh tokens.
/// Works over both LAN `http://` and remote `https://` Home Assistant instances.
pub async fn exchange_ha_oauth_code(
    hass_url: &str,
    client_id: &str,
    code: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<StoredHaAuth, HaOAuthError> {
    let client = build_ha_checked_client(hass_url, allow_loopback, timeout)?;
    let endpoint = format!("{}/auth/token", hass_url.trim_end_matches('/'));
    let form = ha_form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", client_id),
    ]);
    let resp = client
        .post(&endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form)
        .send()
        .await
        .map_err(|e| HaOAuthError::Unreachable(format!("Home Assistant unreachable: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| HaOAuthError::Unreachable(format!("Read HA token response: {e}")))?;
    let tokens = parse_ha_token_response(hass_url, client_id, "", status, &body)?;
    if tokens.refresh_token.is_empty() {
        return Err(HaOAuthError::Unreachable(
            "Home Assistant returned no refresh_token".into(),
        ));
    }
    Ok(tokens)
}

/// Refresh a Home Assistant OAuth2 access token using its refresh token (`http://` or `https://`).
pub async fn refresh_ha_oauth_token(
    hass_url: &str,
    client_id: &str,
    refresh_token: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<StoredHaAuth, HaOAuthError> {
    if refresh_token.trim().is_empty() {
        return Err(HaOAuthError::Refused(
            "Home Assistant access token has no refresh token".into(),
        ));
    }
    let client = build_ha_checked_client(hass_url, allow_loopback, timeout)?;
    let endpoint = format!("{}/auth/token", hass_url.trim_end_matches('/'));
    let form = ha_form_encode(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
    ]);
    let resp = client
        .post(&endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form)
        .send()
        .await
        .map_err(|e| HaOAuthError::Unreachable(format!("Home Assistant unreachable: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| HaOAuthError::Unreachable(format!("Read HA refresh response: {e}")))?;
    parse_ha_token_response(hass_url, client_id, refresh_token, status, &body)
}

/// Synchronous wrapper for [`refresh_ha_oauth_token`] safe to call from any thread (including
/// inside an existing Tokio runtime).
pub fn refresh_ha_oauth_token_sync(
    hass_url: &str,
    client_id: &str,
    refresh_token: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<StoredHaAuth, HaOAuthError> {
    let url = hass_url.to_string();
    let cid = client_id.to_string();
    let rt_tok = refresh_token.to_string();
    std::thread::Builder::new()
        .name("quack-ha-refresh".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| HaOAuthError::Unreachable(format!("runtime error: {e}")))?;
            rt.block_on(refresh_ha_oauth_token(&url, &cid, &rt_tok, timeout, allow_loopback))
        })
        .map_err(|e| HaOAuthError::Unreachable(format!("spawn refresh thread: {e}")))?
        .join()
        .map_err(|_| HaOAuthError::Unreachable("refresh thread panicked".into()))?
}

/// Best-effort revoke of a Home Assistant OAuth2 refresh token (`POST /auth/revoke`).
pub async fn revoke_ha_oauth_token(
    hass_url: &str,
    refresh_token: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<(), String> {
    if refresh_token.trim().is_empty() {
        return Ok(());
    }
    let client = build_ha_checked_client(hass_url, allow_loopback, timeout).map_err(|e| e.to_string())?;
    let endpoint = format!("{}/auth/revoke", hass_url.trim_end_matches('/'));
    let form = ha_form_encode(&[("token", refresh_token)]);
    let _ = client
        .post(&endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|e| format!("revoke HA token: {e}"))?;
    Ok(())
}

/// Synchronous wrapper for [`revoke_ha_oauth_token`].
pub fn revoke_ha_oauth_token_sync(
    hass_url: &str,
    refresh_token: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<(), String> {
    if refresh_token.trim().is_empty() {
        return Ok(());
    }
    let url = hass_url.to_string();
    let rt_tok = refresh_token.to_string();
    std::thread::Builder::new()
        .name("quack-ha-revoke".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("runtime error: {e}"))?;
            rt.block_on(revoke_ha_oauth_token(&url, &rt_tok, timeout, allow_loopback))
        })
        .map_err(|e| format!("spawn revoke thread: {e}"))?
        .join()
        .map_err(|_| "revoke thread panicked".to_string())?
}

/// Verify a Home Assistant bearer token against `GET <hass_url>/api/`.
pub async fn verify_ha_token(
    hass_url: &str,
    access_token: &str,
    timeout: Duration,
    allow_loopback: bool,
) -> Result<(), HaOAuthError> {
    let client = build_ha_checked_client(hass_url, allow_loopback, timeout)?;
    let endpoint = format!("{}/api/", hass_url.trim_end_matches('/'));
    let resp = client
        .get(&endpoint)
        .header("Authorization", format!("Bearer {}", access_token.trim()))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| HaOAuthError::Unreachable(format!("Couldn't reach Home Assistant: {e}")))?;
    match resp.status().as_u16() {
        200 => Ok(()),
        401 | 403 => Err(HaOAuthError::Refused(
            "Home Assistant rejected the access token".into(),
        )),
        code => Err(HaOAuthError::Unreachable(format!(
            "Home Assistant returned HTTP {code}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_sanitizes_ha_state_and_redacts_token() {
        let raw = json!({
            "entity_id": "light.kitchen",
            "state": "on\u{202E}",
            "attributes": {
                "friendly_name": "Kitchen\u{200B} Light\u{E0041}",
                "device_class": "light\u{2066}",
                "brightness_pct": 80
            }
        });
        let ent = parse_ha_state(raw).unwrap();
        assert_eq!(ent.entity_id, "light.kitchen");
        assert_eq!(ent.domain, "light");
        assert_eq!(ent.state, "on");
        assert_eq!(ent.friendly_name, "Kitchen Light");
        assert_eq!(ent.device_class, "light");

        let adapter =
            HttpHomeAssistantAdapter::new("http://ha.example:8123", "super-secret-ha-tok", None)
                .unwrap();
        let dbg = format!("{adapter:?}");
        assert!(!dbg.contains("super-secret-ha-tok"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn rejects_invalid_entity_id_and_maps_services() {
        assert!(validate_entity_id("light.kitchen").is_ok());
        assert!(validate_entity_id("../etc/passwd").is_err());
        assert!(validate_entity_id("light.kitchen/../../x").is_err());
        assert_eq!(map_action_to_ha_service("light", "off").unwrap(), "turn_off");
        assert_eq!(map_action_to_ha_service("cover", "close").unwrap(), "close_cover");
        assert_eq!(map_action_to_ha_service("cover", "open").unwrap(), "open_cover");
        assert_eq!(map_action_to_ha_service("cover", "stop").unwrap(), "stop_cover");
        assert_eq!(map_action_to_ha_service("cover", "set_position").unwrap(), "set_cover_position");
        assert_eq!(map_action_to_ha_service("cover", "set_cover_position").unwrap(), "set_cover_position");
        assert_eq!(map_action_to_ha_service("valve", "close").unwrap(), "close_valve");
        assert_eq!(map_action_to_ha_service("climate", "set_hvac_mode").unwrap(), "set_hvac_mode");
        assert_eq!(map_action_to_ha_service("climate", "set_temperature").unwrap(), "set_temperature");
        assert_eq!(map_action_to_ha_service("climate", "set_fan_mode").unwrap(), "set_fan_mode");
        assert_eq!(map_action_to_ha_service("climate", "set_swing_mode").unwrap(), "set_swing_mode");
        assert_eq!(map_action_to_ha_service("climate", "off").unwrap(), "set_hvac_mode");
        assert_eq!(map_action_to_ha_service("climate", "turn_off").unwrap(), "set_hvac_mode");
        assert_eq!(map_action_to_ha_service("fan", "set_percentage").unwrap(), "set_percentage");
        assert_eq!(map_action_to_ha_service("fan", "set_fan_mode").unwrap(), "set_preset_mode");
    }

    #[test]
    fn builds_validated_and_clamped_ha_service_payloads() {
        // Climate off/turn_off maps to set_hvac_mode with injected hvac_mode: "off".
        let (svc, payload) = build_ha_service_payload("climate", "off", "climate.living_room", &json!({})).unwrap();
        assert_eq!(svc, "set_hvac_mode");
        assert_eq!(payload, json!({ "entity_id": "climate.living_room", "hvac_mode": "off" }));

        let (svc, payload) = build_ha_service_payload(
            "climate",
            "off",
            "climate.living_room",
            &json!({ "hvac_mode": "heat" }),
        )
        .unwrap();
        assert_eq!(svc, "set_hvac_mode");
        assert_eq!(payload["hvac_mode"], "off", "off always forces hvac_mode off");

        let (svc, payload) = build_ha_service_payload("climate", "turn_off", "climate.living_room", &json!({})).unwrap();
        assert_eq!(svc, "set_hvac_mode");
        assert_eq!(payload, json!({ "entity_id": "climate.living_room", "hvac_mode": "off" }));

        // Climate set_temperature clamps 5.0..=40.0 and rounds to 0.5 step.
        let (svc, payload) = build_ha_service_payload(
            "climate",
            "set_temperature",
            "climate.living_room",
            &json!({ "temperature": 22.74 }),
        )
        .unwrap();
        assert_eq!(svc, "set_temperature");
        assert_eq!(payload["temperature"], 22.5);

        let (_, payload) = build_ha_service_payload(
            "climate",
            "set_temperature",
            "climate.living_room",
            &json!({ "temperature": 23.0, "hvac_mode": "heat" }),
        )
        .unwrap();
        assert_eq!(payload["hvac_mode"], "heat");

        let (_, low) = build_ha_service_payload(
            "climate",
            "set_temperature",
            "climate.living_room",
            &json!({ "temperature": 1.2 }),
        )
        .unwrap();
        assert_eq!(low["temperature"], 5.0);

        let (_, high) = build_ha_service_payload(
            "climate",
            "set_temperature",
            "climate.living_room",
            &json!({ "temperature": 99.0 }),
        )
        .unwrap();
        assert_eq!(high["temperature"], 40.0);

        // Climate modes sanitize invisible chars and enforce <= 32 chars.
        let long_mode = format!("\u{200B}{}", "a".repeat(48));
        let (svc, payload) = build_ha_service_payload(
            "climate",
            "set_fan_mode",
            "climate.living_room",
            &json!({ "fan_mode": long_mode }),
        )
        .unwrap();
        assert_eq!(svc, "set_fan_mode");
        assert_eq!(payload["fan_mode"].as_str().unwrap().chars().count(), 32);

        let (svc, payload) = build_ha_service_payload(
            "climate",
            "set_swing_mode",
            "climate.living_room",
            &json!({ "swing_mode": "vertical\u{202E}" }),
        )
        .unwrap();
        assert_eq!(svc, "set_swing_mode");
        assert_eq!(payload["swing_mode"], "vertical");

        // The existing fan preset action maps fan_mode to HA's preset_mode field.
        let (svc, payload) = build_ha_service_payload(
            "fan",
            "set_fan_mode",
            "fan.bedroom",
            &json!({ "fan_mode": "nature", "hvac_mode": "ignored", "swing_mode": "ignored" }),
        )
        .unwrap();
        assert_eq!(svc, "set_preset_mode");
        assert_eq!(payload, json!({ "entity_id": "fan.bedroom", "preset_mode": "nature" }));

        // Light clamps brightness_pct, color_temp_kelvin, rgb_color and prefers color_temp_kelvin over rgb_color.
        let (svc, payload) = build_ha_service_payload(
            "light",
            "on",
            "light.kitchen",
            &json!({
                "brightness_pct": 140,
                "color_temp_kelvin": 800,
                "rgb_color": [300, -5, 128]
            }),
        )
        .unwrap();
        assert_eq!(svc, "turn_on");
        assert_eq!(payload["brightness_pct"], 100);
        assert_eq!(payload["color_temp_kelvin"], 1500);
        assert!(payload.get("rgb_color").is_none());

        let (_, payload_rgb) = build_ha_service_payload(
            "light",
            "on",
            "light.kitchen",
            &json!({ "rgb_color": [300, -5, 128] }),
        )
        .unwrap();
        assert_eq!(payload_rgb["rgb_color"], json!([255, 0, 128]));

        let (_, payload_kelvin_hi) = build_ha_service_payload(
            "light",
            "on",
            "light.kitchen",
            &json!({ "color_temp_kelvin": 20000 }),
        )
        .unwrap();
        assert_eq!(payload_kelvin_hi["color_temp_kelvin"], 10000);

        // Fan set_percentage and cover set_position clamp 0..=100.
        let (svc, payload) = build_ha_service_payload(
            "fan",
            "set_percentage",
            "fan.bedroom",
            &json!({ "percentage": 120 }),
        )
        .unwrap();
        assert_eq!(svc, "set_percentage");
        assert_eq!(payload["percentage"], 100);

        let (svc, payload) = build_ha_service_payload(
            "cover",
            "set_position",
            "cover.living_room_shutter",
            &json!({ "position": -10 }),
        )
        .unwrap();
        assert_eq!(svc, "set_cover_position");
        assert_eq!(payload["position"], 0);

        // Reject missing or empty required parameters.
        assert!(build_ha_service_payload("climate", "set_temperature", "climate.living_room", &json!({})).is_err());
        assert!(build_ha_service_payload("climate", "set_hvac_mode", "climate.living_room", &json!({ "hvac_mode": "  \u{200B} " })).is_err());
        assert!(build_ha_service_payload("climate", "set_fan_mode", "climate.living_room", &json!({})).is_err());
        assert!(build_ha_service_payload("fan", "set_fan_mode", "fan.bedroom", &json!({})).is_err());
        assert!(build_ha_service_payload("climate", "set_swing_mode", "climate.living_room", &json!({})).is_err());
        assert!(build_ha_service_payload("fan", "set_percentage", "fan.bedroom", &json!({})).is_err());
        assert!(build_ha_service_payload("cover", "set_position", "cover.living_room_shutter", &json!({})).is_err());
    }

    /// Minimal loopback HTTP/1.1 server: `GET /api/states` returns one light when the bearer
    /// token is `fresh-tok`, otherwise HTTP 401. Counts requests. One request per connection.
    fn spawn_auth_mock() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                let (status, body) = if head.contains("authorization: bearer fresh-tok") {
                    (
                        "200 OK",
                        r#"[{"entity_id":"light.kitchen","state":"on","attributes":{"friendly_name":"Kitchen Light"}}]"#,
                    )
                } else {
                    ("401 Unauthorized", r#"{"message":"Invalid authentication"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[test]
    fn expired_token_401_refreshes_via_provider_and_succeeds_on_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (base, hits) = spawn_auth_mock();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_p = calls.clone();
        // First call hands out the expired token; later calls the refreshed one.
        let provider: HaTokenProvider = Arc::new(move || {
            Ok(if calls_p.fetch_add(1, Ordering::SeqCst) == 0 {
                "expired-tok".to_string()
            } else {
                "fresh-tok".to_string()
            })
        });
        let adapter = HttpHomeAssistantAdapter::with_token_provider(&base, provider, None).unwrap();
        let dbg = format!("{adapter:?}");
        assert!(!dbg.contains("expired-tok") && !dbg.contains("fresh-tok"));
        assert!(dbg.contains("\"provider\""));

        let ents = adapter.try_list_entities().expect("retry after 401 must succeed");
        assert_eq!(ents.len(), 1);
        assert_eq!(ents[0].entity_id, "light.kitchen");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "provider asked again after 401");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "exactly one retry");

        // Subsequent requests use the (now fresh) provider token directly: no extra 401.
        assert_eq!(adapter.list_entities().len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn explicit_refresher_is_used_on_401_and_persistent_401_is_an_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (base, hits) = spawn_auth_mock();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refreshes_r = refreshes.clone();
        let provider: HaTokenProvider = Arc::new(|| Ok("expired-tok".to_string()));
        let refresher: HaTokenProvider = Arc::new(move || {
            refreshes_r.fetch_add(1, Ordering::SeqCst);
            Ok("fresh-tok".to_string())
        });
        let adapter = HttpHomeAssistantAdapter::with_token_provider_and_refresher(
            &base,
            provider,
            Some(refresher),
            None,
        )
        .unwrap();
        assert_eq!(adapter.try_list_entities().unwrap().len(), 1);
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // A token that stays rejected: one retry, then a logged error (not a silent empty list).
        let (base2, hits2) = spawn_auth_mock();
        let revoked: HaTokenProvider = Arc::new(|| Ok("revoked-tok".to_string()));
        let adapter2 = HttpHomeAssistantAdapter::with_token_provider(&base2, revoked, None).unwrap();
        let err = adapter2.try_list_entities().unwrap_err();
        assert!(err.contains("401"), "{err}");
        assert_eq!(hits2.load(Ordering::SeqCst), 2);
        let erased: &dyn HomeAdapter = &adapter2;
        assert!(erased.try_list_entities().unwrap_err().contains("401"));
        assert_eq!(hits2.load(Ordering::SeqCst), 4);

        // A provider that fails outright surfaces its error.
        let broken: HaTokenProvider = Arc::new(|| Err("not linked".to_string()));
        let adapter3 = HttpHomeAssistantAdapter::with_token_provider(&base2, broken, None).unwrap();
        let err = adapter3.try_list_entities().unwrap_err();
        assert!(err.contains("not linked"), "{err}");
    }

    #[tokio::test]
    async fn rejected_ha_credentials_surface_as_a_home_list_tool_error() {
        use crate::policy::CallerPrincipal;
        use crate::tools::{QuackRuntime, QuackRuntimeConfig};

        let (base, _) = spawn_auth_mock();
        let adapter =
            HttpHomeAssistantAdapter::with_token_provider(base, Arc::new(|| Ok("expired-tok".into())), None)
                .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut config = QuackRuntimeConfig::new(dir.path());
        config.home_adapter = Some(Arc::new(adapter));
        let runtime = QuackRuntime::new(config).unwrap();
        let result = runtime
            .invoke(CallerPrincipal::FamilyVoice, "home_list", json!({}))
            .await;
        assert!(!result.ok);
        assert!(
            result.output["error"].as_str().unwrap().contains("401"),
            "{:?}",
            result.output
        );
    }

    #[test]
    fn area_enrichment_fetches_template_caches_and_falls_back_gracefully() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let template_hits = Arc::new(AtomicUsize::new(0));
        let fail_template = Arc::new(AtomicBool::new(false));
        let th = template_hits.clone();
        let ft = fail_template.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let (status, body) = if head.starts_with("POST /api/template") {
                    th.fetch_add(1, Ordering::SeqCst);
                    if ft.load(Ordering::SeqCst) {
                        ("404 Not Found", "not found")
                    } else {
                        (
                            "200 OK",
                            r#"{"light.kitchen":"Kitchen\u200B","light.living_room":"Living Room"}"#,
                        )
                    }
                } else {
                    (
                        "200 OK",
                        r#"[{"entity_id":"light.kitchen","state":"on","attributes":{"friendly_name":"Kitchen Light"}},{"entity_id":"light.living_room","state":"off","attributes":{"friendly_name":"Living Room"}}]"#,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let adapter =
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "test-tok", None).unwrap();
        let mut ents = adapter.try_list_entities().unwrap();
        assert!(ents[0].attributes.get("area_name").is_none());

        // First enrichment fetches POST /api/template once and populates sanitized area_name.
        adapter.enrich_areas_in_place(&mut ents);
        assert_eq!(template_hits.load(Ordering::SeqCst), 1);
        assert_eq!(ents[0].attributes["area_name"], "Kitchen");
        assert_eq!(ents[1].attributes["area_name"], "Living Room");

        // Second enrichment hits the in-memory cache (0 extra template requests!).
        let mut ents2 = adapter.try_list_entities().unwrap();
        assert_eq!(ents2[0].attributes["area_name"], "Kitchen");
        adapter.enrich_areas_in_place(&mut ents2);
        assert_eq!(template_hits.load(Ordering::SeqCst), 1);

        // Unavailable /api/template degrades gracefully without failing entity refresh.
        fail_template.store(true, Ordering::SeqCst);
        let adapter2 =
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "test-tok", None).unwrap();
        let mut ents3 = adapter2.try_list_entities().unwrap();
        adapter2.enrich_areas_in_place(&mut ents3);
        assert_eq!(ents3.len(), 2);
        assert!(ents3[0].attributes.get("area_name").is_none());
    }

    #[test]
    fn climate_toggle_maps_to_set_hvac_mode_off_or_turn_on_never_climate_toggle() {
        use std::io::{Read, Write};

        assert!(map_action_to_ha_service("climate", "toggle").is_err());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let rec_srv = Arc::clone(&recorded);
        let climate_state = Arc::new(Mutex::new("cool".to_string()));
        let st_srv = Arc::clone(&climate_state);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let first_line = head.lines().next().unwrap_or("").to_string();
                rec_srv.lock().unwrap().push(first_line.clone());

                let (status, body) = if first_line.starts_with("POST /api/services/climate/toggle") {
                    ("400 Bad Request", r#"{"message":"Service climate.toggle not found"}"#.to_string())
                } else if first_line.starts_with("POST /api/services/climate/set_hvac_mode") {
                    *st_srv.lock().unwrap() = "off".to_string();
                    (
                        "200 OK",
                        r#"[{"entity_id":"climate.living_room","state":"off","attributes":{"friendly_name":"Living Room AC"}}]"#.to_string(),
                    )
                } else if first_line.starts_with("POST /api/services/climate/turn_on") {
                    *st_srv.lock().unwrap() = "cool".to_string();
                    (
                        "200 OK",
                        r#"[{"entity_id":"climate.living_room","state":"cool","attributes":{"friendly_name":"Living Room AC"}}]"#.to_string(),
                    )
                } else if first_line.starts_with("GET /api/states/climate.living_room") {
                    let cur = st_srv.lock().unwrap().clone();
                    (
                        "200 OK",
                        json!({
                            "entity_id": "climate.living_room",
                            "state": cur,
                            "attributes": { "friendly_name": "Living Room AC" }
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let adapter =
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "test-tok", None).unwrap();

        // When currently "cool", toggle turns it off via set_hvac_mode (NEVER climate/toggle).
        let off_ent = adapter
            .set_entity("climate.living_room", "toggle", &json!({}))
            .expect("climate toggle from cool -> off must succeed");
        assert_eq!(off_ent.state, "off");

        // When currently "off", toggle turns it on via climate/turn_on (NEVER climate/toggle).
        let on_ent = adapter
            .set_entity("climate.living_room", "toggle", &json!({}))
            .expect("climate toggle from off -> on must succeed");
        assert_eq!(on_ent.state, "cool");

        let calls = recorded.lock().unwrap().clone();
        assert!(
            calls.iter().all(|c| !c.contains("/climate/toggle")),
            "must never call nonexistent climate/toggle: {calls:?}"
        );
        assert!(calls.iter().any(|c| c.starts_with("POST /api/services/climate/set_hvac_mode")));
        assert!(calls.iter().any(|c| c.starts_with("POST /api/services/climate/turn_on")));
    }

    #[tokio::test]
    async fn async_ha_device_stale_readback_does_not_clobber_cache_and_http_500_surfaces_error() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use crate::policy::CallerPrincipal;
        use crate::tools::{QuackRuntime, QuackRuntimeConfig};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fail_mode = Arc::new(AtomicBool::new(false));
        let fail_srv = Arc::clone(&fail_mode);
        let get_entity_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_srv = Arc::clone(&get_entity_hits);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let first_line = head.lines().next().unwrap_or("");

                let (status, body) = if first_line.starts_with("GET /api/states ") {
                    (
                        "200 OK",
                        r#"[{"entity_id":"light.zigbee_lamp","state":"off","attributes":{"friendly_name":"Zigbee Lamp"}},{"entity_id":"light.sync_lamp","state":"off","attributes":{"friendly_name":"Sync Lamp"}}]"#,
                    )
                } else if first_line.starts_with("POST /api/services/light/turn_on") {
                    if fail_srv.load(Ordering::SeqCst) {
                        ("500 Internal Server Error", r#"{"message":"Zigbee coordinator busy"}"#)
                    } else {
                        // Simulate slow async Zigbee device: HA accepts command and returns `[]`.
                        ("200 OK", "[]")
                    }
                } else if first_line.starts_with("POST /api/services/light/turn_off") {
                    // Simulate fast sync device: HA returns updated state directly in POST body.
                    (
                        "200 OK",
                        r#"[{"entity_id":"light.sync_lamp","state":"off","attributes":{"friendly_name":"Sync Lamp"}}]"#,
                    )
                } else if first_line.starts_with("GET /api/states/light.zigbee_lamp") {
                    get_hits_srv.fetch_add(1, Ordering::SeqCst);
                    // Stale pre-command state still returned on immediate GET.
                    (
                        "200 OK",
                        r#"{"entity_id":"light.zigbee_lamp","state":"off","attributes":{"friendly_name":"Zigbee Lamp"}}"#,
                    )
                } else if first_line.starts_with("GET /api/states/light.sync_lamp") {
                    get_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        r#"{"entity_id":"light.sync_lamp","state":"off","attributes":{"friendly_name":"Sync Lamp"}}"#,
                    )
                } else {
                    ("404 Not Found", "{}")
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let adapter =
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "test-tok", None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut config = QuackRuntimeConfig::new(dir.path());
        config.home_adapter = Some(Arc::new(adapter));
        let runtime = QuackRuntime::new(config).unwrap();

        // Populate initial cache.
        let initial = runtime.ctx.home_entities_cached(Duration::ZERO);
        assert_eq!(initial.len(), 2);

        // 1. Sync POST returning changed state uses POST response directly (0 GET readbacks!).
        let hits_before_sync = get_entity_hits.load(Ordering::SeqCst);
        let sync_res = runtime
            .invoke(
                CallerPrincipal::TouchUi,
                "home.set",
                json!({ "entity_id": "light.sync_lamp", "action": "off" }),
            )
            .await;
        assert!(sync_res.ok);
        assert_eq!(sync_res.output["pending_confirmation"], false);
        assert_eq!(get_entity_hits.load(Ordering::SeqCst), hits_before_sync);

        // 2. Slow async device returning [] + stale GET sets pending_confirmation=true and
        //    does NOT bump action_version with stale state; external WS update confirms it!
        let version_before = runtime.ctx.home_projection_version().1;
        let async_res = runtime
            .invoke(
                CallerPrincipal::TouchUi,
                "home.set",
                json!({ "entity_id": "light.zigbee_lamp", "action": "on" }),
            )
            .await;
        assert!(async_res.ok);
        assert_eq!(async_res.output["pending_confirmation"], true);
        assert!(async_res.output["observed"]["attributes"].get(PENDING_ASYNC_CONFIRM_ATTR).is_none());
        assert_eq!(
            runtime.ctx.home_projection_version().1,
            version_before,
            "stale 0ms readback must not clobber home_cache or bump version"
        );

        // Simulate WS state_changed confirmation arriving asynchronously.
        let ws_ent = parse_ha_state_value(json!({
            "entity_id": "light.zigbee_lamp",
            "state": "on",
            "attributes": { "friendly_name": "Zigbee Lamp" }
        }))
        .unwrap();
        assert!(runtime.ctx.apply_external_home_state(&ws_ent));
        let cached = runtime.ctx.cached_home_entities();
        let lamp = cached.iter().find(|e| e.entity_id == "light.zigbee_lamp").unwrap();
        assert_eq!(lamp.state, "on");

        // 3. HTTP 500 surfaces as a tool error immediately.
        fail_mode.store(true, Ordering::SeqCst);
        let err_res = runtime
            .invoke(
                CallerPrincipal::TouchUi,
                "home.set",
                json!({ "entity_id": "light.zigbee_lamp", "action": "on" }),
            )
            .await;
        assert!(!err_res.ok);
        assert!(
            err_res.output["error"].as_str().unwrap_or("").contains("500"),
            "expected HTTP 500 error, got {:?}",
            err_res.output
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_ha_auth_file_enforces_exclusive_cross_descriptor_flock() {
        use std::ffi::c_int;
        use std::os::fd::AsRawFd;

        const LOCK_EX: c_int = 2;
        const LOCK_NB: c_int = 4;
        unsafe extern "C" {
            fn flock(fd: c_int, operation: c_int) -> c_int;
        }

        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join(HA_AUTH_FILE);
        let lock_path = dir.path().join(HA_AUTH_LOCK_FILE);

        let guard = lock_ha_auth_file(&auth_path).expect("acquire ha-auth lock");
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock file from second descriptor");
        // Another process (separate open file description) must fail non-blocking LOCK_EX while held.
        assert_ne!(
            unsafe { flock(probe.as_raw_fd(), LOCK_EX | LOCK_NB) },
            0,
            "second descriptor must be blocked while HaAuthFileGuard is held"
        );
        drop(guard);
        // Once dropped, the second descriptor acquires LOCK_EX immediately.
        assert_eq!(
            unsafe { flock(probe.as_raw_fd(), LOCK_EX | LOCK_NB) },
            0,
            "second descriptor must acquire lock once HaAuthFileGuard drops"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_ha_auth_file_rejects_symlink_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("other.txt");
        std::fs::write(&target, b"keep").unwrap();
        let lock_path = dir.path().join(HA_AUTH_LOCK_FILE);
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();
        let auth_path = dir.path().join(HA_AUTH_FILE);
        assert!(
            lock_ha_auth_file(&auth_path).is_err(),
            "O_NOFOLLOW must atomically reject symlinked ha-auth.lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_trusted_lock_dir_rejects_untrusted_symlink_before_creating_lockfile() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();

        let world_parent = dir.path().join("world");
        std::fs::create_dir(&world_parent).unwrap();
        std::fs::set_permissions(&world_parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let untrusted_link = world_parent.join("state");
        std::os::unix::fs::symlink(&target, &untrusted_link).unwrap();

        let err = resolve_trusted_lock_dir(&untrusted_link, true).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        // Must reject before opening/creating ha-auth.lock so no root:root file can ever be stranded.
        assert!(!target.join(HA_AUTH_LOCK_FILE).exists());

        // Regular non-symlink dir resolves directly with its own (uid, gid).
        let (resolved, owner) = resolve_trusted_lock_dir(&target, true).unwrap();
        assert_eq!(resolved, target);
        let meta = std::fs::symlink_metadata(&target).unwrap();
        assert_eq!(owner, Some((meta.uid(), meta.gid())));
    }

    #[tokio::test]
    async fn list_entities_distinguishes_body_read_timeout_and_json_syntax_without_leaking_body() {
        use std::io::{Read, Write};

        // 1. Non-JSON HTML error body reports content_type and byte length with zero body leakage.
        let html_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let html_addr = html_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = html_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = "<html>PRIVATE_TOKEN_LEAK</html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let adapter =
            HttpHomeAssistantAdapter::new(format!("http://{html_addr}"), "test-tok", None).unwrap();
        let err = adapter.try_list_entities().unwrap_err();
        assert!(err.contains("HA /api/states JSON decode"), "{err}");
        assert!(err.contains("content_type=text/html; charset=utf-8"), "{err}");
        assert!(err.contains("bytes=31"), "{err}");
        assert!(!err.contains("PRIVATE_TOKEN_LEAK"), "{err}");

        // 2. Slow body read beyond timeout reports `HA /api/states read body (timeout)`.
        let slow_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = slow_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n[{\"entity_id\":";
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        let fast_timeout_adapter = HttpHomeAssistantAdapter::new(
            format!("http://{slow_addr}"),
            "test-tok",
            Some(Duration::from_millis(150)),
        )
        .unwrap();
        let err = fast_timeout_adapter.try_list_entities().unwrap_err();
        assert!(err.contains("HA /api/states read body (timeout)"), "{err}");

        // 3. Dedicated list_entities_timeout overrides the shorter client timeout on /api/states.
        let delayed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let delayed_addr = delayed_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = delayed_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                std::thread::sleep(Duration::from_millis(220));
                let body = r#"[{"entity_id":"light.office","state":"on","attributes":{"friendly_name":"Office"}}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let base_url = format!("http://{delayed_addr}");
        let client = build_ha_checked_client(&base_url, true, Duration::from_millis(100)).unwrap();
        let rest = HaRestClient {
            client,
            base_url,
            tokens: TokenSource {
                provider: Arc::new(|| Ok("test-tok".to_string())),
                refresher: None,
                kind: "static",
            },
            list_entities_timeout: Duration::from_secs(2),
        };
        let ents = rest.list_entities().await.expect(
            "per-request list_entities_timeout must override shorter default client timeout",
        );
        assert_eq!(ents.len(), 1);
        assert_eq!(ents[0].entity_id, "light.office");
    }
}
