// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! What Home Assistant pushes to the screen besides the weather, on one WebSocket connection of
//! its own thread (it reconnects with a growing pause and never touches the UI thread):
//!
//! - **cards**: the events `home_companion_card` and `home_companion_card_dismiss`
//!   ([`super::events`]), subscribed with `subscribe_events`;
//! - **the screen**: `home_companion_screen` wakes or sleeps it;
//! - **events for Home Assistant's bus** (`fire_event`), asked by the screen.

use std::collections::HashSet;
use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use quack_agent::home_ha::parse_ha_state_value;
use quack_agent::state::HomeEntity;
use serde_json::{Value, json};

use super::auth;
use super::events::{self, CardEvent};
use super::ws::{Message, WebSocket};
use super::{Backoff, Endpoint, endpoint};

/// What the screen asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum HubCmd {
    /// An event for Home Assistant's bus (`fire_event`, needs an admin user); `device` is added.
    Fire { event_type: String, data: Value },
}

/// What the screen gets.
#[derive(Debug, Clone, PartialEq)]
pub enum HubMsg {
    Card(CardEvent),
    /// Home Assistant asks the screen to wake (true) or sleep (false).
    Screen(bool),
    /// The connection to Home Assistant is up (true) or lost (false); `last_seen` is when the
    /// last message came (seconds since the epoch, 0 = never), for "last synced at".
    Link {
        up: bool,
        last_seen: i64,
    },
}

/// What the hub knows of its link across connections: when the last message came (seconds since
/// the epoch, 0 = never) and whether the screen was told it is up.
#[derive(Debug, Default)]
struct LinkState {
    seen: i64,
    told_up: bool,
}

/// Seconds since the epoch, now.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub struct HubConfig {
    pub url: String,
    pub auth: Arc<auth::Auth>,
    /// The character's name: cards addressed to another device are not ours.
    pub device: String,
}

/// The thread's ends.
pub type HubLink = (Receiver<HubMsg>, Sender<HubCmd>, JoinHandle<()>);

pub fn spawn(cfg: HubConfig, stop: fn() -> bool) -> io::Result<HubLink> {
    let (tx, rx) = channel();
    let (cmd_tx, cmd_rx) = channel();
    let h = std::thread::Builder::new()
        .name("ha-hub".into())
        .spawn(move || run(cfg, tx, cmd_rx, stop))?;
    Ok((rx, cmd_tx, h))
}

// ---- pure parts ------------------------------------------------------------------------------

/// The two `subscribe_events` messages for the card events, ids `first` and `first + 1`.
pub fn card_subscriptions(first: u64) -> [String; 2] {
    [events::CARD_EVENT, events::DISMISS_EVENT]
        .into_iter()
        .zip(first..)
        .map(|(t, id)| json!({"id": id, "type": "subscribe_events", "event_type": t}).to_string())
        .collect::<Vec<_>>()
        .try_into()
        .expect("two event types")
}

/// The `subscribe_events` message for the screen event.
pub fn screen_subscription(id: u64) -> String {
    json!({"id": id, "type": "subscribe_events", "event_type": events::SCREEN_EVENT}).to_string()
}

/// The `fire_event` message: `data` with this device's name as `device`.
pub fn fire_message(id: u64, event_type: &str, device: &str, data: &Value) -> Value {
    let mut d = data.clone();
    d["device"] = device.into();
    json!({"id": id, "type": "fire_event", "event_type": event_type, "event_data": d})
}

// ---- the thread ------------------------------------------------------------------------------

fn pause(d: Duration, stop: fn() -> bool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop() {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(250)));
    }
    !stop()
}

fn run(cfg: HubConfig, tx: Sender<HubMsg>, cmds: Receiver<HubCmd>, stop: fn() -> bool) {
    let ep = match endpoint(&cfg.url) {
        Ok(e) => e,
        Err(e) => {
            log::warn!(event = "ha_hub"; "cards off: home_assistant.url = {e}");
            return;
        }
    };
    log::info!(event = "ha_hub"; "cards from {}:{}", ep.host, ep.port);
    // When the last message came, and whether the screen was told the link is up.
    let mut link = LinkState::default();
    // The screen was told the link is lost (or was never made): the retries then stay short, so
    // the offline sign goes soon after Home Assistant is back (the backoff alone grows to 5 min).
    let mut told_down = false;
    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(300));
    loop {
        if stop() {
            return;
        }
        // Checked again every minute: a link made on the screen is picked up by itself.
        let token = match cfg.auth.access_token_for_origin(&cfg.url) {
            Ok(t) => t,
            Err(e) => {
                log::debug!("cards: {e}");
                if !pause(Duration::from_secs(60), stop) {
                    return;
                }
                continue;
            }
        };
        let started = Instant::now();
        match session(&cfg, &ep, &token, &tx, &cmds, &mut link, stop) {
            Ok(()) => return,
            Err(why) => {
                if std::mem::take(&mut link.told_up) {
                    told_down = false;
                }
                if !told_down {
                    // Also when it never connected (Home Assistant away at start-up).
                    if tx
                        .send(HubMsg::Link {
                            up: false,
                            last_seen: link.seen,
                        })
                        .is_err()
                    {
                        return;
                    }
                    told_down = true;
                }
                if started.elapsed() >= Duration::from_secs(60) {
                    backoff.reset();
                }
                log::info!(event = "ha_hub"; "cards: {why}, retrying");
            }
        }
        let delay = backoff.next_delay();
        let delay = if told_down {
            delay.min(Duration::from_secs(15))
        } else {
            delay
        };
        if !pause(delay, stop) {
            return;
        }
    }
}

/// One connection; Ok = stop (or the UI is gone), Err = lost.
fn session(
    cfg: &HubConfig,
    ep: &Endpoint,
    token: &str,
    tx: &Sender<HubMsg>,
    cmds: &Receiver<HubCmd>,
    link: &mut LinkState,
    stop: fn() -> bool,
) -> Result<(), String> {
    let lost = |e: io::Error| format!("{}:{}: {e}", ep.host, ep.port);
    let mut ws: WebSocket<TcpStream> =
        WebSocket::connect(&ep.host, ep.port, &ep.path, Duration::from_secs(10)).map_err(lost)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let msg = match ws.read().map_err(lost)? {
            Some(Message::Text(t)) => t,
            Some(Message::Close) => return Err("closed during authentication".into()),
            None if stop() => return Ok(()),
            None if Instant::now() < deadline => continue,
            None => return Err("no answer to the authentication".into()),
        };
        let v: Value = serde_json::from_str(&msg).unwrap_or(Value::Null);
        match v.get("type").and_then(Value::as_str) {
            Some("auth_required") => {
                let auth = json!({"type": "auth", "access_token": token}).to_string();
                ws.send_text(&auth).map_err(lost)?;
            }
            Some("auth_ok") => break,
            Some("auth_invalid") => return Err("token refused".into()),
            _ => {}
        }
    }
    let mut next_id = 1u64;
    let mut take_id = || {
        let id = next_id;
        next_id += 1;
        id
    };
    let first_card_id = take_id();
    let _second_card_id = take_id();
    let screen_id = take_id();
    for m in card_subscriptions(first_card_id)
        .iter()
        .chain(&[screen_subscription(screen_id)])
    {
        ws.send_text(m).map_err(lost)?;
    }
    log::info!(event = "ha_hub"; "cards: connected to Home Assistant");
    link.seen = unix_now();
    link.told_up = true;
    if tx
        .send(HubMsg::Link {
            up: true,
            last_seen: link.seen,
        })
        .is_err()
    {
        ws.close();
        return Ok(());
    }
    // A command (an event to fire) waits at most this long for the next read to end.
    ws.set_read_timeout(Duration::from_millis(100))
        .map_err(lost)?;
    let mut fire_ids: Vec<u64> = Vec::new();
    let mut fire_refused = false;
    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();
    loop {
        if stop() {
            ws.close();
            return Ok(());
        }
        loop {
            match cmds.try_recv() {
                Ok(HubCmd::Fire { event_type, data }) => {
                    let id = take_id();
                    fire_ids.push(id);
                    if fire_ids.len() > 16 {
                        fire_ids.remove(0);
                    }
                    ws.send_text(&fire_message(id, &event_type, &cfg.device, &data).to_string())
                        .map_err(lost)?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    ws.close();
                    return Ok(());
                }
            }
        }
        match ws.read().map_err(lost)? {
            Some(Message::Text(t)) => {
                last_rx = Instant::now();
                link.seen = unix_now();
                let Ok(v) = serde_json::from_str::<Value>(&t) else {
                    continue;
                };
                let id = v.get("id").and_then(Value::as_u64);
                let is_event = v.get("type").and_then(Value::as_str) == Some("event");
                let failed = v.get("type").and_then(Value::as_str) == Some("result")
                    && v.get("success").and_then(Value::as_bool) == Some(false);
                if failed && id.is_some_and(|i| fire_ids.contains(&i)) {
                    // Firing an event needs an admin user: said once, the conversation never waits.
                    if !fire_refused {
                        fire_refused = true;
                        log::warn!(event = "ha_fire_refused"; "Home Assistant refused an event ({}): the QR link's user must be an administrator", v.pointer("/error/message").and_then(Value::as_str).unwrap_or("refused"));
                    }
                } else if failed {
                    let why = v
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("refused");
                    log::info!(event = "ha_hub"; "cards: {why}");
                } else if is_event && let Some(on) = events::parse_screen(&v, &cfg.device) {
                    log::info!(event = "ha_screen", on; "screen from Home Assistant: {}", if on { "on" } else { "off" });
                    if tx.send(HubMsg::Screen(on)).is_err() {
                        ws.close();
                        return Ok(());
                    }
                } else if is_event && let Some(c) = events::parse(&v, &cfg.device) {
                    log::info!(event = "ha_card"; "card from Home Assistant: {c:?}");
                    if tx.send(HubMsg::Card(c)).is_err() {
                        ws.close();
                        return Ok(());
                    }
                }
            }
            Some(Message::Close) => return Err("Home Assistant closed the connection".into()),
            None => {}
        }
        if last_rx.elapsed() >= Duration::from_secs(90) {
            return Err("no message from Home Assistant".into());
        }
        if last_ping.elapsed() >= Duration::from_secs(30) {
            last_ping = Instant::now();
            ws.send_text(&json!({"id": take_id(), "type": "ping"}).to_string())
                .map_err(lost)?;
        }
    }
}

/// Home app entity domains accepted by the HA WebSocket `state_changed` listener.
pub const HOME_STATE_DOMAINS: &[&str] = &[
    "light",
    "switch",
    "fan",
    "climate",
    "cover",
    "media_player",
    "scene",
    "input_boolean",
];

/// True when `domain` is one of the Home app domains synced over WebSocket `state_changed`.
pub fn is_home_state_domain(domain: &str) -> bool {
    HOME_STATE_DOMAINS.contains(&domain)
}

/// The `subscribe_events` message for Home Assistant `state_changed` events.
pub fn state_changed_subscription(id: u64) -> String {
    json!({"id": id, "type": "subscribe_events", "event_type": "state_changed"}).to_string()
}

/// Extract and filter a `HomeEntity` from a Home Assistant WebSocket `state_changed` event frame.
/// Strictly restricts to [`HOME_STATE_DOMAINS`] and, when non-empty, `allowlist`.
pub fn parse_home_state_changed(v: &Value, allowlist: &HashSet<String>) -> Option<HomeEntity> {
    if v.get("type").and_then(Value::as_str) != Some("event") {
        return None;
    }
    let event = v.get("event")?;
    if event.get("event_type").and_then(Value::as_str) != Some("state_changed") {
        return None;
    }
    let new_state = event.pointer("/data/new_state")?;
    if !new_state.is_object() {
        return None;
    }
    let entity_id = new_state.get("entity_id").and_then(Value::as_str)?.trim();
    let domain = entity_id.split('.').next()?;
    if !is_home_state_domain(domain) {
        return None;
    }
    if !allowlist.is_empty() && !allowlist.contains(entity_id) {
        return None;
    }
    parse_ha_state_value(new_state.clone())
}

/// Configuration for the dedicated Home app WebSocket `state_changed` listener.
pub struct HomeStateStreamConfig {
    pub url: String,
    pub token_provider: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    pub allowlist: HashSet<String>,
}

/// Spawn a background thread subscribing to Home Assistant `state_changed` events over WebSocket
/// for Home app domains (`light`, `switch`, `fan`, `climate`, `cover`, `media_player`, `scene`,
/// `input_boolean`). Reconnects automatically with backoff and stops cleanly when `stop` is set.
pub fn spawn_home_state_listener(
    cfg: HomeStateStreamConfig,
    on_state: Arc<dyn Fn(HomeEntity) + Send + Sync>,
    stop: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("ha-home-ws".into())
        .spawn(move || run_home_state_listener(cfg, on_state, stop))
}

fn pause_atomic(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(100)));
    }
    !stop.load(Ordering::Acquire)
}

fn run_home_state_listener(
    cfg: HomeStateStreamConfig,
    on_state: Arc<dyn Fn(HomeEntity) + Send + Sync>,
    stop: Arc<AtomicBool>,
) {
    let ep = match endpoint(&cfg.url) {
        Ok(e) => e,
        Err(e) => {
            log::warn!(event = "ha_home_ws"; "home state WS off: url = {e}");
            return;
        }
    };
    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let token = match (cfg.token_provider)() {
            Ok(t) if !t.trim().is_empty() => t,
            Ok(_) => {
                if !pause_atomic(Duration::from_secs(10), &stop) {
                    return;
                }
                continue;
            }
            Err(e) => {
                log::debug!("ha_home_ws token unavailable: {e}");
                if !pause_atomic(Duration::from_secs(15), &stop) {
                    return;
                }
                continue;
            }
        };
        let started = Instant::now();
        match home_state_session(&ep, &token, &cfg.allowlist, &on_state, &stop) {
            Ok(()) => return,
            Err(why) => {
                if started.elapsed() >= Duration::from_secs(30) {
                    backoff.reset();
                }
                log::info!(event = "ha_home_ws"; "home state WS: {why}, retrying");
            }
        }
        if !pause_atomic(backoff.next_delay(), &stop) {
            return;
        }
    }
}

fn home_state_session(
    ep: &Endpoint,
    token: &str,
    allowlist: &HashSet<String>,
    on_state: &Arc<dyn Fn(HomeEntity) + Send + Sync>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let lost = |e: io::Error| format!("{}:{}: {e}", ep.host, ep.port);
    let mut ws: WebSocket<TcpStream> =
        WebSocket::connect(&ep.host, ep.port, &ep.path, Duration::from_secs(10)).map_err(lost)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if stop.load(Ordering::Acquire) {
            ws.close();
            return Ok(());
        }
        let msg = match ws.read().map_err(lost)? {
            Some(Message::Text(t)) => t,
            Some(Message::Close) => return Err("closed during authentication".into()),
            None if Instant::now() < deadline => continue,
            None => return Err("no answer to authentication".into()),
        };
        let v: Value = serde_json::from_str(&msg).unwrap_or(Value::Null);
        match v.get("type").and_then(Value::as_str) {
            Some("auth_required") => {
                let auth = json!({"type": "auth", "access_token": token}).to_string();
                ws.send_text(&auth).map_err(lost)?;
            }
            Some("auth_ok") => break,
            Some("auth_invalid") => return Err("token refused".into()),
            _ => {}
        }
    }
    let mut next_id = 1u64;
    let sub_id = next_id;
    next_id += 1;
    ws.send_text(&state_changed_subscription(sub_id))
        .map_err(lost)?;
    log::info!(event = "ha_home_ws"; "subscribed to Home Assistant state_changed events");
    ws.set_read_timeout(Duration::from_millis(100))
        .map_err(lost)?;

    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            ws.close();
            return Ok(());
        }
        match ws.read().map_err(lost)? {
            Some(Message::Text(t)) => {
                last_rx = Instant::now();
                if let Ok(v) = serde_json::from_str::<Value>(&t)
                    && let Some(entity) = parse_home_state_changed(&v, allowlist)
                {
                    on_state(entity);
                }
            }
            Some(Message::Close) => return Err("Home Assistant closed the connection".into()),
            None => {}
        }
        if last_rx.elapsed() >= Duration::from_secs(90) {
            return Err("no message from Home Assistant".into());
        }
        if last_ping.elapsed() >= Duration::from_secs(30) {
            last_ping = Instant::now();
            let id = next_id;
            next_id += 1;
            ws.send_text(&json!({"id": id, "type": "ping"}).to_string())
                .map_err(lost)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use events::HaCard;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// The next message, the link's up and down left out.
    fn next(rx: &Receiver<HubMsg>) -> HubMsg {
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                HubMsg::Link { .. } => {}
                m => return m,
            }
        }
    }

    #[test]
    fn card_subscriptions_are_one_per_event_type() {
        let [a, b] = card_subscriptions(7);
        let (a, b): (Value, Value) = (
            serde_json::from_str(&a).unwrap(),
            serde_json::from_str(&b).unwrap(),
        );
        assert_eq!(
            a,
            json!({"id": 7, "type": "subscribe_events", "event_type": "home_companion_card"})
        );
        assert_eq!(
            b,
            json!({"id": 8, "type": "subscribe_events",
                   "event_type": "home_companion_card_dismiss"})
        );
    }

    fn read_frame(s: &mut TcpStream, buf: &mut Vec<u8>) -> Value {
        loop {
            if let Some(fr) = super::super::ws::decode_frame(buf).unwrap() {
                buf.drain(..fr.used);
                if fr.opcode == 1 {
                    return serde_json::from_slice(&fr.payload).unwrap();
                }
                continue;
            }
            let mut c = [0u8; 4096];
            let n = s.read(&mut c).unwrap();
            assert!(n > 0, "client closed");
            buf.extend_from_slice(&c[..n]);
        }
    }

    fn send(s: &mut TcpStream, v: &Value) {
        let text = v.to_string();
        let p = text.as_bytes();
        let mut f = vec![0x81u8];
        if p.len() < 126 {
            f.push(p.len() as u8);
        } else {
            f.push(126);
            f.extend_from_slice(&(p.len() as u16).to_be_bytes());
        }
        f.extend_from_slice(p);
        s.write_all(&f).unwrap();
    }

    fn no_stop() -> bool {
        false
    }

    #[test]
    fn cards_screen_and_events_over_a_connection() {
        let dir = std::env::temp_dir().join(format!("home-companion-hub-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("ha-token"), "tok\n").unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let auth = Arc::new(auth::Auth::new(&url, &dir.join("ha-token"), &dir));
        let cfg = HubConfig {
            url,
            auth,
            device: "Alfred".into(),
        };
        let (rx, tx, _) = spawn(cfg, no_stop).unwrap();
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut buf = Vec::new();
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut c = [0u8; 1024];
            let n = s.read(&mut c).unwrap();
            buf.extend_from_slice(&c[..n]);
        }
        s.write_all(super::super::ws::accept_response_for_request(&buf).as_bytes())
            .unwrap();
        let mut buf = Vec::new();
        send(&mut s, &json!({"type": "auth_required"}));
        assert_eq!(read_frame(&mut s, &mut buf)["access_token"], "tok");
        send(&mut s, &json!({"type": "auth_ok"}));
        let c1 = read_frame(&mut s, &mut buf);
        assert_eq!(c1["event_type"], "home_companion_card");
        let c2 = read_frame(&mut s, &mut buf);
        assert_eq!(c2["event_type"], "home_companion_card_dismiss");
        let c3 = read_frame(&mut s, &mut buf);
        assert_eq!(c3["event_type"], "home_companion_screen");
        // Only the cards and the screen are subscribed: no shopping lists, no calendars.
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            HubMsg::Link { up, last_seen } => assert!(up && last_seen > 0),
            m => panic!("expected the link up first, got {m:?}"),
        }
        send(
            &mut s,
            &json!({"id": c1["id"], "type": "event", "event": {"event_type": "home_companion_card",
                    "data": {"id": "w", "text": "Done"}}}),
        );
        assert_eq!(
            next(&rx),
            HubMsg::Card(CardEvent::Show(HaCard {
                id: Some("w".into()),
                text: "Done".into(),
                ..Default::default()
            }))
        );
        // The screen is asked to sleep, and to wake.
        for (state, want) in [("off", false), ("on", true)] {
            send(
                &mut s,
                &json!({"id": c3["id"], "type": "event", "event": {
                    "event_type": "home_companion_screen", "data": {"state": state}}}),
            );
            assert_eq!(next(&rx), HubMsg::Screen(want));
        }
        // An event for Home Assistant's bus, with this device's name; a refusal is not fatal.
        tx.send(HubCmd::Fire {
            event_type: "home_companion_conversation".into(),
            data: json!({"state": "started", "trigger": "wake"}),
        })
        .unwrap();
        let fire = read_frame(&mut s, &mut buf);
        assert_eq!(fire["type"], "fire_event");
        assert_eq!(fire["event_type"], "home_companion_conversation");
        assert_eq!(
            fire["event_data"],
            json!({"state": "started", "trigger": "wake", "device": "Alfred"})
        );
        send(
            &mut s,
            &json!({"id": fire["id"], "type": "result", "success": false,
                    "error": {"code": "unauthorized", "message": "Unauthorized"}}),
        );
        tx.send(HubCmd::Fire {
            event_type: "home_companion_conversation".into(),
            data: json!({"state": "ended", "trigger": "wake", "handled_by": "reflex"}),
        })
        .unwrap();
        let fire2 = read_frame(&mut s, &mut buf);
        assert_eq!(fire2["event_data"]["handled_by"], "reflex");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn home_state_listener_receives_filtered_state_changed_over_mock_ws() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = channel::<HomeEntity>();
        let stop = Arc::new(AtomicBool::new(false));
        let mut allowlist = HashSet::new();
        allowlist.insert("light.kitchen".to_string());
        allowlist.insert("climate.living_room".to_string());

        let handle = spawn_home_state_listener(
            HomeStateStreamConfig {
                url,
                token_provider: Arc::new(|| Ok("mock-ha-token".to_string())),
                allowlist,
            },
            Arc::new(move |ent| {
                let _ = tx.send(ent);
            }),
            Arc::clone(&stop),
        )
        .unwrap();

        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req_buf = Vec::new();
        while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut c = [0u8; 1024];
            let n = s.read(&mut c).unwrap();
            req_buf.extend_from_slice(&c[..n]);
        }
        s.write_all(super::super::ws::accept_response_for_request(&req_buf).as_bytes())
            .unwrap();

        let mut buf = Vec::new();
        send(&mut s, &json!({"type": "auth_required"}));
        assert_eq!(read_frame(&mut s, &mut buf)["access_token"], "mock-ha-token");
        send(&mut s, &json!({"type": "auth_ok"}));

        let sub = read_frame(&mut s, &mut buf);
        assert_eq!(sub["type"], "subscribe_events");
        assert_eq!(sub["event_type"], "state_changed");

        // 1. Sensor domain must be filtered out.
        send(
            &mut s,
            &json!({
                "id": sub["id"],
                "type": "event",
                "event": {
                    "event_type": "state_changed",
                    "data": {
                        "entity_id": "sensor.cpu_temp",
                        "new_state": {
                            "entity_id": "sensor.cpu_temp",
                            "state": "42",
                            "attributes": { "friendly_name": "CPU Temp" }
                        }
                    }
                }
            }),
        );
        // 2. Non-allowlisted light must be filtered out.
        send(
            &mut s,
            &json!({
                "id": sub["id"],
                "type": "event",
                "event": {
                    "event_type": "state_changed",
                    "data": {
                        "entity_id": "light.unlisted",
                        "new_state": {
                            "entity_id": "light.unlisted",
                            "state": "on",
                            "attributes": { "friendly_name": "Unlisted" }
                        }
                    }
                }
            }),
        );
        // 3. Allowlisted light must be delivered immediately.
        send(
            &mut s,
            &json!({
                "id": sub["id"],
                "type": "event",
                "event": {
                    "event_type": "state_changed",
                    "data": {
                        "entity_id": "light.kitchen",
                        "new_state": {
                            "entity_id": "light.kitchen",
                            "state": "on",
                            "attributes": { "friendly_name": "Kitchen Light", "brightness": 204 }
                        }
                    }
                }
            }),
        );

        let received = rx.recv_timeout(Duration::from_secs(5)).expect("light state_changed");
        assert_eq!(received.entity_id, "light.kitchen");
        assert_eq!(received.state, "on");
        assert!(rx.try_recv().is_err(), "filtered events must not be delivered");

        stop.store(true, Ordering::Release);
        handle.join().unwrap();
    }
}
