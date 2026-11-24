// SPDX-License-Identifier: GPL-3.0-or-later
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
//! - Unicode invisible-character & bidi-control sanitization on all returned friendly names,
//!   device classes, and states.
//! - Always performs an **observed-state readback** (`GET /api/states/<entity_id>`) after
//!   `set_entity` and `activate_scene` so callers never rely on optimistic assumptions.
//! - Runs HTTP requests on a dedicated single-threaded worker runtime so synchronous
//!   `HomeAdapter` calls never block or panic inside single-thread or multi-thread Tokio runtimes.

use std::fmt;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::policy::sanitize_text;
use crate::state::{HomeAdapter, HomeEntity};
use crate::voice::ensure_rustls_crypto_provider;

/// Default bounded timeout for Home Assistant LAN REST calls.
pub const DEFAULT_HA_TIMEOUT: Duration = Duration::from_secs(5);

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
}

/// Real Home Assistant REST adapter backed by `reqwest` + `rustls`.
pub struct HttpHomeAssistantAdapter {
    base_url: String,
    timeout: Duration,
    tx: mpsc::Sender<HaCommand>,
}

impl fmt::Debug for HttpHomeAssistantAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpHomeAssistantAdapter")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl HttpHomeAssistantAdapter {
    /// Construct a new Home Assistant REST adapter with bounded timeout (default 5 s).
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        timeout: Option<Duration>,
    ) -> Result<Self, String> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        if base_url.is_empty()
            || (!base_url.starts_with("http://") && !base_url.starts_with("https://"))
        {
            return Err("Home Assistant base_url must start with http:// or https://".into());
        }
        let token = bearer_token.into().trim().to_string();
        if token.is_empty() {
            return Err("Home Assistant bearer token must not be empty".into());
        }
        let timeout = timeout.unwrap_or(DEFAULT_HA_TIMEOUT);

        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| format!("init HA http client: {e}"))?;

        let (tx, rx) = mpsc::channel::<HaCommand>();
        let worker_base = base_url.clone();
        let worker_token = token;

        std::thread::Builder::new()
            .name("quack-ha-rest".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(_) => return,
                };
                let inner = HaRestClient {
                    client,
                    base_url: worker_base,
                    token: worker_token,
                };
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        HaCommand::ListEntities { reply } => {
                            let _ = reply.send(rt.block_on(inner.list_entities()));
                        }
                        HaCommand::GetEntity { entity_id, reply } => {
                            let _ = reply.send(rt.block_on(inner.get_entity(&entity_id)));
                        }
                        HaCommand::SetEntity {
                            entity_id,
                            action,
                            params,
                            reply,
                        } => {
                            let _ =
                                reply.send(rt.block_on(inner.set_entity(&entity_id, &action, &params)));
                        }
                        HaCommand::ActivateScene { scene_id, reply } => {
                            let _ = reply.send(rt.block_on(inner.activate_scene(&scene_id)));
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn HA REST worker: {e}"))?;

        Ok(Self {
            base_url,
            timeout,
            tx,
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
}

impl HomeAdapter for HttpHomeAssistantAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(HaCommand::ListEntities { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().ok().and_then(Result::ok).unwrap_or_default()
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(HaCommand::GetEntity {
                entity_id: entity_id.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.recv().ok().and_then(Result::ok).flatten()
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
    token: String,
}

impl HaRestClient {
    async fn list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        let url = format!("{}/api/states", self.base_url);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("HA GET /api/states error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HA GET /api/states HTTP {}", resp.status()));
        }
        let items: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| format!("HA /api/states JSON decode: {e}"))?;
        Ok(items.into_iter().filter_map(parse_ha_state).collect())
    }

    async fn get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        let clean_id = validate_entity_id(entity_id)?;
        let url = format!("{}/api/states/{}", self.base_url, clean_id);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("HA GET /api/states/{clean_id} error: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!(
                "HA GET /api/states/{clean_id} HTTP {}",
                resp.status()
            ));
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
        let service = map_action_to_ha_service(domain, action)?;

        let mut payload = serde_json::Map::new();
        payload.insert("entity_id".into(), json!(clean_id));
        if let Some(brightness_pct) = params.get("brightness_pct").and_then(Value::as_u64) {
            payload.insert("brightness_pct".into(), json!(brightness_pct.min(100)));
        }

        let url = format!("{}/api/services/{}/{}", self.base_url, domain, service);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .json(&Value::Object(payload))
            .send()
            .await
            .map_err(|e| format!("HA POST /api/services/{domain}/{service} error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "HA POST /api/services/{domain}/{service} HTTP {}",
                resp.status()
            ));
        }

        // Always read back real observed state from Home Assistant after service execution.
        self.get_entity(&clean_id)
            .await?
            .ok_or_else(|| format!("entity '{clean_id}' missing on observed-state readback"))
    }

    async fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let clean_id = validate_entity_id(scene_id)?;
        if !clean_id.starts_with("scene.") {
            return Err(format!("scene_id '{clean_id}' must be in the 'scene.' domain"));
        }
        let url = format!("{}/api/services/scene/turn_on", self.base_url);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .json(&json!({ "entity_id": clean_id }))
            .send()
            .await
            .map_err(|e| format!("HA POST /api/services/scene/turn_on error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "HA POST /api/services/scene/turn_on HTTP {}",
                resp.status()
            ));
        }

        // Always read back real observed state after activating the scene.
        self.get_entity(&clean_id)
            .await?
            .ok_or_else(|| format!("scene '{clean_id}' missing on observed-state readback"))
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
                .take(32)
                .map(|(k, val)| (sanitize_text(&k, 64), sanitize_json_strings(val, depth + 1)))
                .collect(),
        ),
        other => other,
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
        assert_eq!(map_action_to_ha_service("valve", "close").unwrap(), "close_valve");
    }
}
