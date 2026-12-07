// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Settings → Home Assistant after the QR link: the appliance checks that the link's token
//! works and can unlink it from the screen or the CLI (`home-companion ha-setup`).
//!
//! Project Quack never provisions Home Assistant's Assist: no Wyoming or MCP integration, no
//! conversation agent or prompt, no pipeline, speech-to-text, voice or satellite settings are
//! written, at boot or later. The only write left is [`unlink`], which removes exactly what an
//! older body recorded in `<state_dir>/ha-setup.json` (its pipeline, agent, integrations, the
//! satellite's options as they were, the legacy memory entity), so households that ran the
//! inherited setup can clean up.
//!
//! Everything goes through [`Api`] (Home Assistant's WebSocket and REST APIs): [`HaApi`] on the
//! device, a fake in the tests.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::{self, Auth};
use super::ws::{Message, WebSocket};
use super::{Endpoint, endpoint};

/// What the body made, in `<state_dir>/ha-setup.json`.
pub const STATE_FILE: &str = "ha-setup.json";

/// A row's colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Green.
    Ok,
    /// Yellow: works, but not as set up (the user's choice, or something only the user can add).
    Warn,
    /// Red: missing or broken.
    Bad,
    /// Grey: not needed or not possible now (no AI in Home Assistant).
    Skipped,
    /// Not checked yet.
    Unknown,
}

/// One row of Settings → Home Assistant: the locale key of its detail ("ha_<row>_<what>") and
/// the words to put in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub level: Level,
    pub key: String,
    pub args: Vec<(String, String)>,
    /// "Repair" on the row (kept for the screen's row; the link check never offers one).
    pub repair: bool,
}

impl Row {
    fn new(id: &str, level: Level, what: &str) -> Row {
        Row {
            id: id.into(),
            level,
            key: format!("ha_{id}_{what}"),
            args: Vec::new(),
            repair: false,
        }
    }

    fn arg(mut self, k: &str, v: impl Into<String>) -> Row {
        self.args.push((k.into(), v.into()));
        self
    }

    /// The detail in the screen's language: `text(key)` with `{arg}`s filled in.
    pub fn detail(&self, text: impl Fn(&str) -> String) -> String {
        let mut s = text(&self.key);
        for (k, v) in &self.args {
            s = s.replace(&format!("{{{k}}}"), v);
        }
        s
    }
}

/// What an older body made in Home Assistant (and what was there before), read from
/// `<state_dir>/ha-setup.json` so [`unlink`] can remove exactly that. Nothing writes these fields
/// any more but `configured` and `checked_at`; the rest stays for files written before.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The user said "set up" once: the checks run by themselves from now on.
    pub configured: bool,
    pub wyoming_entry: String,
    pub wyoming_ours: bool,
    /// The satellite's `assist_satellite` entity (handed to the brain for its announcements).
    pub satellite: String,
    pub mcp_entry: String,
    pub mcp_ours: bool,
    /// The AI integration the agent lives under, and the agent (a subentry of it).
    pub ai_entry: String,
    pub agent_sub: String,
    pub agent_ours: bool,
    pub pipeline: String,
    pub pipeline_ours: bool,
    /// The satellite's selects and their options before the body set them.
    pub satellite_select: String,
    pub satellite_before: String,
    pub vad_select: String,
    pub vad_before: String,
    /// The brain's tools as Home Assistant last read them (a hash, from the brain): another
    /// value at start = the tools changed, the MCP integration is reloaded.
    pub tools_hash: String,
    /// The last check by itself (seconds since the epoch).
    pub checked_at: u64,
    /// Home Assistant's own addresses (its network adapters): they may connect to the satellite
    /// and to the brain's tools without `satellite.allowed`.
    pub ha_addresses: Vec<String>,
    /// The agent's instructions as the body last wrote them: while Home Assistant still has these
    /// (the user did not edit them), a newer version of the body's instructions replaces them.
    pub prompt_written: String,
    /// Agents the body made under an AI it moved away from, still to remove (entry, subentry).
    pub retired_agents: Vec<(String, String)>,
    /// The pipeline follows the agent at the next run (an AI chosen on the screen).
    pub pipeline_move: bool,
    /// The speech-to-text and the voice chosen on the screen as last put into the pipeline:
    /// another choice is put in once; a later change made in Home Assistant stays.
    pub applied_stt: String,
    pub applied_tts: String,
    /// The voice (timbre) chosen on the screen as last put into the pipeline, likewise.
    pub applied_voice: String,
    /// Web search was switched on (or tried) on the agent the body made: once, so the user
    /// may switch it off again in Home Assistant.
    pub web_search_done: bool,
    /// The AI task entity the body made Home Assistant's preferred one (none was): it follows
    /// the chosen AI while it is still the preferred one, and goes with "Unlink".
    pub ai_task_set: String,
    /// What the body last wrote into the pipeline's OpenAI voice instructions and transcription
    /// prompt ([`speech_hints`]): while they are still there, a newer text may replace them.
    pub tts_hint_written: String,
    pub stt_hint_written: String,
}

/// What the user chose on the screen (`[assistant]` in the body's settings): an AI integration's
/// entry, an `stt.*` and a `tts.*` entity, one of that voice's timbres (a `voice_id` of the
/// engine); empty = not chosen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choice {
    pub ai: String,
    pub stt: String,
    pub tts: String,
    pub voice: String,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn select(api: &mut dyn Api, entity: &str, option: &str) -> Result<(), String> {
    api.ws(
        json!({"type": "call_service", "domain": "select", "service": "select_option",
                  "service_data": {"entity_id": entity, "option": option}}),
    )
    .map(|_| ())
}

/// The memory entity an older agent published, `sensor.<slug>_memory`: lower-case ASCII letters
/// and digits, anything else `_`, collapsed and trimmed; an empty slug is `companion`.
fn legacy_memory_entity(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.trim_matches('_');
    let slug = if slug.is_empty() { "companion" } else { slug };
    format!("sensor.{slug}_memory")
}

impl State {
    pub fn load(path: &Path) -> State {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        quack_agent::backup::write_file_atomic_durable(path, &bytes, 0o600)
    }
}

/// Home Assistant's APIs, as the setup uses them.
pub trait Api {
    /// One WebSocket command (`type` and its fields; the id is added): its `result`.
    fn ws(&mut self, msg: Value) -> Result<Value, String>;
    /// One REST call: (status, JSON body or null).
    fn rest(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), String>;
}

/// "Unlink": the satellite's options back as they were, then what the body made removed (the
/// pipeline, the agent and any left behind by a move, the preferred AI task it set, the MCP and
/// the Wyoming integrations, the memory state of the character `name`), newest first. Errors are
/// logged and the rest goes on.
pub fn unlink(api: &mut dyn Api, st: &State, name: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let mut note = |what: &str, r: Result<(), String>| {
        if let Err(e) = r {
            log::warn!(event = "ha_setup"; "unlink: {what}: {e}");
            errors.push(format!("{what}: {e}"));
        }
    };
    if !st.vad_select.is_empty() && !st.vad_before.is_empty() {
        note("vad", select(api, &st.vad_select, &st.vad_before));
    }
    if !st.satellite_select.is_empty() && !st.satellite_before.is_empty() {
        note(
            "satellite",
            select(api, &st.satellite_select, &st.satellite_before),
        );
    }
    if st.pipeline_ours && !st.pipeline.is_empty() {
        let r =
            api.ws(json!({"type": "assist_pipeline/pipeline/delete", "pipeline_id": st.pipeline}));
        note("pipeline", r.map(|_| ()));
    }
    if st.agent_ours && !st.agent_sub.is_empty() {
        let r = api.ws(
            json!({"type": "config_entries/subentries/delete", "entry_id": st.ai_entry,
                              "subentry_id": st.agent_sub}),
        );
        note("agent", r.map(|_| ()));
    }
    for (entry, sub) in &st.retired_agents {
        let r = api.ws(
            json!({"type": "config_entries/subentries/delete", "entry_id": entry,
                              "subentry_id": sub}),
        );
        note("agent", r.map(|_| ()));
    }
    if !st.ai_task_set.is_empty() {
        let now = api
            .ws(json!({"type": "ai_task/preferences/get"}))
            .map(|p| s(&p, "gen_data_entity_id").to_string());
        if now.as_deref() == Ok(st.ai_task_set.as_str()) {
            let r = api.ws(json!({"type": "ai_task/preferences/set", "gen_data_entity_id": null}));
            note("ai_task", r.map(|_| ()));
        }
    }
    for (ours, id, what) in [
        (st.mcp_ours, &st.mcp_entry, "mcp"),
        (st.wyoming_ours, &st.wyoming_entry, "wyoming"),
    ] {
        if ours && !id.is_empty() {
            let r = api.rest(
                "DELETE",
                &format!("/api/config/config_entries/entry/{id}"),
                None,
            );
            note(what, r.map(|_| ()));
        }
    }
    // A saved legacy configuration identifies the memory entity published by the old agent.
    if !st.wyoming_entry.is_empty() || !st.mcp_entry.is_empty() || !st.agent_sub.is_empty() {
        let path = format!("/api/states/{}", legacy_memory_entity(name));
        match api.rest("DELETE", &path, None) {
            Err(e) if !e.contains("HTTP 404") => note("memory", Err(e)),
            _ => {}
        }
    }
    errors
}

// ---------------------------------------------------------------------------------------------
// Home Assistant for real: one WebSocket connection per run, REST calls beside it.

pub struct HaApi {
    url: String,
    token: String,
    ws: WebSocket<std::net::TcpStream>,
    next_id: u64,
    timeout: Duration,
}

impl HaApi {
    pub fn connect(url: &str, token: &str) -> Result<HaApi, String> {
        let Endpoint { host, port, path } = endpoint(url)?;
        let timeout = Duration::from_secs(30);
        let mut ws = WebSocket::connect(&host, port, &path, Duration::from_secs(10))
            .map_err(|e| format!("{host}:{port}: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let msg = match ws.read().map_err(|e| e.to_string())? {
                Some(Message::Text(t)) => t,
                Some(Message::Close) => return Err("closed during authentication".into()),
                None if Instant::now() < deadline => continue,
                None => return Err("no answer to the authentication".into()),
            };
            let v: Value = serde_json::from_str(&msg).unwrap_or(Value::Null);
            match s(&v, "type") {
                "auth_required" => ws
                    .send_text(&json!({"type": "auth", "access_token": token}).to_string())
                    .map_err(|e| e.to_string())?,
                "auth_ok" => break,
                "auth_invalid" => return Err(format!("token refused: {}", s(&v, "message"))),
                _ => {}
            }
        }
        Ok(HaApi {
            url: url.to_string(),
            token: token.to_string(),
            ws,
            next_id: 1,
            timeout,
        })
    }
}

impl Drop for HaApi {
    fn drop(&mut self) {
        self.ws.close();
    }
}

impl Api for HaApi {
    fn ws(&mut self, mut msg: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        msg["id"] = json!(id);
        let what = s(&msg, "type").to_string();
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let t = match self.ws.read().map_err(|e| e.to_string())? {
                Some(Message::Text(t)) => t,
                Some(Message::Close) => return Err("Home Assistant closed the connection".into()),
                None if Instant::now() < deadline => continue,
                None => return Err(format!("{what}: no answer")),
            };
            let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
            if v.get("id").and_then(Value::as_u64) != Some(id) || s(&v, "type") != "result" {
                continue;
            }
            if v.get("success") == Some(&json!(true)) {
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            let e = v.get("error").cloned().unwrap_or(Value::Null);
            return Err(format!("{what}: {} {}", s(&e, "code"), s(&e, "message")));
        }
    }

    fn rest(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), String> {
        let bytes = body.map(|b| b.to_string().into_bytes());
        let r = auth::http(
            &self.url,
            method,
            path,
            Some(&self.token),
            bytes.as_deref().map(|b| ("application/json", b)),
            4 << 20,
            self.timeout,
        )
        .map_err(|e| format!("{method} {path}: {e}"))?;
        let v = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        if r.status >= 400 {
            let why = v
                .get("message")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or(r.body.chars().take(200).collect());
            return Err(format!("{method} {path}: HTTP {} {why}", r.status));
        }
        Ok((r.status, v))
    }
}

// ---------------------------------------------------------------------------------------------
// The thread: the UI asks, the rows come back.

/// What the screen asks.
#[derive(Debug, Clone, PartialEq)]
pub enum SetupCmd {
    /// Read-only (the page opened).
    Check,
    /// The first check ("Set up"), "Check and repair", or "Repair" on the row: the link checked
    /// and the checks by themselves turned on. Nothing is written to Home Assistant.
    Repair,
    /// Remove what an older body made, then the link.
    Unlink,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetupEvent {
    /// Working (true) or done (false).
    Busy(bool),
    Rows(Vec<Row>),
    /// A run ended badly: the locale key of the reason, and its error.
    Failed(String),
    /// After a check by itself: something needs the user (a home card).
    Attention(bool),
    /// Done: what the body made is gone, the link too.
    Unlinked,
}

pub struct SetupConfig {
    pub url: String,
    pub auth: Arc<Auth>,
    pub state_file: PathBuf,
    pub name: String,
}

pub struct Setup {
    pub tx: Sender<SetupCmd>,
    pub rx: Receiver<SetupEvent>,
    _thread: JoinHandle<()>,
}

/// Starts the thread for link checks and unlinking from the screen.
pub fn spawn(cfg: SetupConfig, stop: fn() -> bool) -> io::Result<Setup> {
    let (tx, cmd_rx) = channel();
    let (ev_tx, rx) = channel();
    let h = std::thread::Builder::new()
        .name("ha-setup".into())
        .spawn(move || run(cfg, cmd_rx, ev_tx, stop))?;
    Ok(Setup { tx, rx, _thread: h })
}

fn connect(cfg: &SetupConfig) -> Result<HaApi, String> {
    let token = cfg
        .auth
        .access_token_for_origin(&cfg.url)
        .map_err(|e| e.to_string())?;
    HaApi::connect(&cfg.url, &token)
}

/// Checks that the authenticated Home Assistant WebSocket responds.
pub fn check_link(api: &mut dyn Api) -> Result<Row, String> {
    api.ws(json!({"type": "auth/current_user"}))?;
    Ok(Row::new("link", Level::Ok, "ok"))
}

fn run(cfg: SetupConfig, cmds: Receiver<SetupCmd>, ev: Sender<SetupEvent>, stop: fn() -> bool) {
    const DAY: u64 = 24 * 3600;
    let started = Instant::now();
    let mut started_check_done = false;
    loop {
        if stop() {
            return;
        }
        let cmd = match cmds.recv_timeout(Duration::from_millis(500)) {
            Ok(c) => Some(c),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => return,
        };
        let mut st = State::load(&cfg.state_file);
        let Some(cmd) = cmd else {
            // By itself: a minute after the start, then once a day; only once configured.
            let due = if !started_check_done {
                started.elapsed() >= Duration::from_secs(60)
            } else {
                auth::now_secs() >= st.checked_at + DAY
            };
            if due && st.configured && cfg.auth.is_linked() {
                started_check_done = true;
                background(&cfg, &mut st, &ev);
            } else if due {
                started_check_done = true;
            }
            continue;
        };
        if ev.send(SetupEvent::Busy(true)).is_err() {
            return;
        }
        let result = (|| -> Result<(), String> {
            match &cmd {
                SetupCmd::Check | SetupCmd::Repair => {
                    let mut api = connect(&cfg)?;
                    let row = check_link(&mut api)?;
                    let _ = ev.send(SetupEvent::Rows(vec![row]));
                    let _ = ev.send(SetupEvent::Attention(false));
                    if cmd != SetupCmd::Check {
                        st.configured = true;
                        st.checked_at = auth::now_secs();
                        if let Err(e) = st.save(&cfg.state_file) {
                            log::warn!(event = "ha_setup"; "{}: {e}", cfg.state_file.display());
                        }
                    }
                }
                SetupCmd::Unlink => {
                    let cleaned = match connect(&cfg) {
                        Ok(mut api) => unlink(&mut api, &st, &cfg.name).is_empty(),
                        Err(e) => {
                            log::warn!(event = "ha_setup"; "unlink: Home Assistant cleanup unavailable: {e}");
                            false
                        }
                    };
                    cfg.auth.unlink()?;
                    if cleaned {
                        let _ = std::fs::remove_file(&cfg.state_file);
                    }
                    let _ = ev.send(SetupEvent::Unlinked);
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            log::warn!(event = "ha_setup"; "{cmd:?}: {e}");
            let _ = ev.send(SetupEvent::Failed(format!("ha_failed\u{1f}{e}")));
        }
        if ev.send(SetupEvent::Busy(false)).is_err() {
            return;
        }
    }
}

fn background(cfg: &SetupConfig, st: &mut State, ev: &Sender<SetupEvent>) {
    let rows = match connect(cfg).and_then(|mut api| check_link(&mut api)) {
        Ok(row) => vec![row],
        Err(e) => vec![Row::new("link", Level::Bad, "unreachable").arg("error", e)],
    };
    let _ = ev.send(SetupEvent::Attention(rows[0].level == Level::Bad));
    let _ = ev.send(SetupEvent::Rows(rows));
    st.checked_at = auth::now_secs();
    if let Err(e) = st.save(&cfg.state_file) {
        log::warn!(event = "ha_setup"; "{}: {e}", cfg.state_file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlink_reports_file_lock_failure_without_emitting_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(Auth::new("https://ha.example", &dir.path().join("token"), dir.path()));
        let tokens = auth::Tokens {
            hass_url: "https://ha.example".into(),
            client_id: String::new(),
            access_token: "test-ha-llat".into(),
            refresh_token: String::new(),
            expires_at: 0,
        };
        auth::save(auth.auth_file(), &tokens).unwrap();
        let lock = dir.path().join(quack_agent::home_ha::HA_AUTH_LOCK_FILE);
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();

        let setup = spawn(SetupConfig {
            url: "https://ha.example".into(),
            auth: Arc::clone(&auth),
            state_file: dir.path().join("ha-setup.json"),
            name: "Appliance".into(),
        }, || false).unwrap();
        setup.tx.send(SetupCmd::Unlink).unwrap();
        let recv = || setup.rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(recv(), SetupEvent::Busy(true));
        assert!(matches!(recv(), SetupEvent::Failed(message) if message.contains("lock Home Assistant credentials")));
        assert_eq!(recv(), SetupEvent::Busy(false));
        assert!(setup.rx.try_recv().is_err());
        assert_eq!(auth::load(auth.auth_file()).unwrap(), Some(tokens));
        assert!(!dir.path().join(quack_agent::home_ha::HA_DISABLED_FILE).exists());
    }

    /// Home Assistant in memory: every call is recorded; config entries can be deleted.
    #[derive(Default)]
    struct FakeHa {
        calls: Vec<String>,
        entries: Vec<String>,
        deleted_states: Vec<String>,
    }

    impl Api for FakeHa {
        fn ws(&mut self, msg: Value) -> Result<Value, String> {
            let t = s(&msg, "type").to_string();
            self.calls.push(t.clone());
            match t.as_str() {
                "auth/current_user" => Ok(json!({"id": "u", "is_admin": true})),
                "ai_task/preferences/get" => Ok(json!({"gen_data_entity_id": "ai_task.ours"})),
                _ => Ok(Value::Null),
            }
        }

        fn rest(
            &mut self,
            method: &str,
            path: &str,
            _body: Option<Value>,
        ) -> Result<(u16, Value), String> {
            self.calls.push(format!("{method} {path}"));
            if let Some(id) = path.strip_prefix("/api/config/config_entries/entry/") {
                self.entries.retain(|e| e != id);
            } else if let Some(entity) = path.strip_prefix("/api/states/") {
                self.deleted_states.push(entity.to_string());
            }
            Ok((200, Value::Null))
        }
    }

    /// Assist provisioning calls the inherited setup made; none may ever be sent again.
    const ASSIST_WRITES: [&str; 9] = [
        "config_entries/flow",
        "config_entries/subentries/flow",
        "config_entries/subentries/update",
        "assist_pipeline/pipeline/create",
        "assist_pipeline/pipeline/update",
        "assist_pipeline/pipeline/set_preferred",
        "conversation/agent",
        "tts/engine/voices",
        "ai_task/preferences/set",
    ];

    #[test]
    fn legacy_memory_entity_ids() {
        assert_eq!(legacy_memory_entity("Alfred"), "sensor.alfred_memory");
        assert_eq!(legacy_memory_entity("Señor Bot 2"), "sensor.se_or_bot_2_memory");
        assert_eq!(legacy_memory_entity(""), "sensor.companion_memory");
        assert_eq!(legacy_memory_entity("  --  "), "sensor.companion_memory");
    }

    #[test]
    fn the_link_check_only_reads() {
        let mut ha = FakeHa::default();
        assert_eq!(
            check_link(&mut ha).unwrap(),
            Row::new("link", Level::Ok, "ok")
        );
        assert_eq!(ha.calls, ["auth/current_user"]);
    }

    #[test]
    fn appliance_link_check_and_fresh_unlink_leave_ha_entries_alone() {
        let mut ha = FakeHa {
            entries: vec!["users-ai".into()],
            ..Default::default()
        };
        let state = State {
            configured: true,
            ..Default::default()
        };
        check_link(&mut ha).unwrap();
        assert!(unlink(&mut ha, &state, "Appliance").is_empty());
        assert_eq!(ha.calls, ["auth/current_user"], "nothing written");
        assert!(ha.deleted_states.is_empty());
        assert_eq!(ha.entries, ["users-ai"]);
    }

    #[test]
    fn unlink_removes_only_what_an_older_body_made() {
        let mut ha = FakeHa {
            entries: vec!["users-ai".into(), "wyo".into(), "mcp".into(), "hand-made".into()],
            ..Default::default()
        };
        let state = State {
            configured: true,
            wyoming_entry: "wyo".into(),
            wyoming_ours: true,
            mcp_entry: "mcp".into(),
            mcp_ours: true,
            ai_entry: "users-ai".into(),
            agent_sub: "agent".into(),
            agent_ours: true,
            pipeline: "pipe".into(),
            pipeline_ours: true,
            satellite_select: "select.alfred_pipeline".into(),
            satellite_before: "preferred".into(),
            vad_select: "select.alfred_vad".into(),
            vad_before: "default".into(),
            ai_task_set: "ai_task.ours".into(),
            retired_agents: vec![("old-ai".into(), "old-agent".into())],
            ..Default::default()
        };
        assert!(unlink(&mut ha, &state, "Alfred").is_empty());
        assert_eq!(ha.entries, ["users-ai", "hand-made"], "the user's own entries stay");
        assert_eq!(ha.deleted_states, ["sensor.alfred_memory"]);
        for gone in [
            "assist_pipeline/pipeline/delete",
            "config_entries/subentries/delete",
            "ai_task/preferences/set",
        ] {
            assert!(ha.calls.iter().any(|c| c == gone), "{gone} in {:?}", ha.calls);
        }
        // A handed-over entry (not ours) is never removed.
        let mut ha = FakeHa {
            entries: vec!["wyo".into()],
            ..Default::default()
        };
        let st = State {
            wyoming_entry: "wyo".into(),
            wyoming_ours: false,
            ..Default::default()
        };
        assert!(unlink(&mut ha, &st, "Alfred").is_empty());
        assert_eq!(ha.entries, ["wyo"]);
    }

    #[test]
    fn nothing_ever_provisions_assist() {
        // Regression: the inherited setup rewrote the agent's prompt and the pipeline's speech
        // settings after boot. The check and a fresh unlink send none of those calls.
        let mut ha = FakeHa::default();
        check_link(&mut ha).unwrap();
        unlink(&mut ha, &State::default(), "Alfred");
        for call in &ha.calls {
            assert!(
                !ASSIST_WRITES.iter().any(|w| call.starts_with(w)),
                "{call} provisions Assist"
            );
        }
        // The legacy state file still parses (fields of 0.3 included) and keeps its entries.
        let old = json!({"configured": true, "pipeline": "p", "pipeline_ours": true,
                         "prompt_written": "You are Alfred", "applied_tts": "tts.x"});
        let st: State = serde_json::from_value(old).unwrap();
        assert!(st.configured && st.pipeline_ours);
    }

    #[test]
    fn the_state_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(STATE_FILE);
        assert_eq!(State::load(&file), State::default());
        let st = State {
            configured: true,
            checked_at: 7,
            ..Default::default()
        };
        st.save(&file).unwrap();
        assert_eq!(State::load(&file), st);
    }
}
