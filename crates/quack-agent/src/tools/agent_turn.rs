// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::sync::Arc;

use adk_core::{Result as AdkResult, Tool, ToolContext, async_trait};
use serde_json::{Value, json};

use super::dispatch::ToolInvocationResult;
use super::runtime::QuackRuntime;
use super::schema::tool_err;
use crate::policy::CallerPrincipal;
use crate::sounds_pipeline::validate_wav_bytes;
use crate::trace::ActiveTurnTimer;

/// Maintainer/MCP test tool `agent.turn`: feeds text or a silent WAV path through Quack's real
/// controller, executes tools under `FamilyVoice` policy enforcement, records a monotonic
/// `TurnTrace`, and returns tool calls, timing breakdown, and resulting state.
pub(super) struct AgentTurnTool {
    pub(super) runtime: std::sync::Weak<QuackRuntime>,
}

#[async_trait]
impl Tool for AgentTurnTool {
    fn name(&self) -> &str {
        "agent.turn"
    }

    fn description(&self) -> &str {
        "Run a text prompt or silent WAV fixture through Quack's agent/tool controller and return tool calls, timing trace, and resulting state."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Utterance text in EN, HE, or RU." },
                "wav_path": { "type": "string", "description": "Optional path to a silent 16kHz PCM16 WAV fixture." },
                "language_hint": { "type": "string", "enum": ["en", "he", "ru"] },
                "confirmed": { "type": "boolean", "description": "Whether the user explicitly confirmed a sensitive action." }
            }
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> AdkResult<Value> {
        let Some(rt) = self.runtime.upgrade() else {
            return Err(tool_err("runtime shutting down"));
        };

        let wav_info = if let Some(wav_path) = args.get("wav_path").and_then(Value::as_str) {
            let bytes = std::fs::read(wav_path)
                .map_err(|e| tool_err(format!("read wav_path '{wav_path}': {e}")))?;
            let info = validate_wav_bytes(&bytes).map_err(tool_err)?;
            Some(json!({
                "path": wav_path,
                "sample_rate": info.sample_rate,
                "channels": info.channels,
                "duration_ms": info.duration_ms,
            }))
        } else {
            None
        };

        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() && wav_info.is_none() {
            return Err(tool_err("agent.turn requires text or wav_path"));
        }

        let confirmed = args
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lang = args
            .get("language_hint")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| detect_language(&text));

        let turn_id = rt.ctx.sessions.begin_turn();
        let pres_id = rt.ctx.sessions.current_presentation_id();
        let mut timer = ActiveTurnTimer::start(turn_id, pres_id);
        timer.trace.trigger = Some("agent_turn".to_string());
        timer.trace.language_hint = Some(detect_language(&text));
        timer.mark_ws_ready();
        timer.mark_end_of_speech();

        let lower = text.to_lowercase();
        let cancel = crate::voice::countdown::cancellation(&lower);
        let planned = if let Some(label) = cancel {
            let timers = rt.ctx.timers.list();
            let mut matches = timers.iter().filter(|t| {
                label.is_empty() || t.label.trim().to_lowercase() == label
            });
            match (matches.next(), matches.next()) {
                (Some(timer), None) => Some(("timer.cancel".into(), json!({"id":timer.id}))),
                _ => None,
            }
        } else {
            route_utterance_to_tool(&text, confirmed)
        };
        let mut executed_calls = Vec::new();
        let reply;

        if let Some((tool_name, mut tool_args)) = planned {
            if matches!(tool_name.as_str(), "sounds.play" | "sounds.different") {
                tool_args["lang"] = json!(lang);
            }
            timer.mark_tool_call();
            let started_ms = timer.elapsed_ms();
            // Always run voice-routed actions under `FamilyVoice` so safety gates are truly tested!
            let res = rt
                .invoke(CallerPrincipal::FamilyVoice, &tool_name, tool_args.clone())
                .await;
            timer.mark_tool_done();
            if tool_name == "sounds.play" && res.ok && res.output["presentation"]["playing"] == true {
                timer.mark_first_frame();
            }
            timer.mark_first_audio();

            reply = summarize_tool_reply(&tool_name, &res, &lang);
            timer.trace.tools.push(rt.voice_tool_trace(&res, started_ms));
            executed_calls.push(json!({
                "name": res.tool,
                "arguments": tool_args,
                "ok": res.ok,
                "duration_ms": res.duration_ms,
                "output": res.output,
            }));
        } else if cancel.is_some() {
            timer.mark_first_audio();
            reply = match lang.as_str() {
                "he" => "איזה טיימר לבטל?".into(),
                "ru" => "Какой таймер отменить?".into(),
                _ => "Which timer should I cancel?".into(),
            };
        } else {
            timer.mark_first_audio();
            reply = match lang.as_str() {
                "he" => "בסדר, אני כאן אם צריך עזרה.".into(),
                "ru" => "Хорошо, я здесь, если понадобится помощь.".into(),
                _ => "Okay, I'm here if you need anything.".into(),
            };
        }

        let trace = timer.finish("ok");
        rt.ctx.traces.push(trace.clone());

        Ok(json!({
            "turn_id": turn_id,
            "language": lang,
            "wav_fixture": wav_info,
            "tool_calls": executed_calls,
            "reply": reply,
            "trace": trace,
            "state": rt.snapshot_json(),
        }))
    }
}

pub(super) fn detect_language(text: &str) -> String {
    if text.chars().any(|c| ('\u{0590}'..='\u{05FF}').contains(&c)) {
        return "he".into();
    }
    if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
        return "ru".into();
    }
    "en".into()
}

/// Deterministic multilingual EN/HE/RU intent router for offline `agent.turn` / `quackctl eval`
/// (live Gemini Live calls real tools directly over WebSocket in `voice.rs`).
pub(super) fn route_utterance_to_tool(text: &str, confirmed: bool) -> Option<(String, Value)> {
    let lower = text.to_lowercase();

    // Stop / barge-in
    if matches!(lower.trim(), "stop" | "עצור" | "תפסיק" | "стоп" | "хватит") {
        return Some(("media.stop".into(), json!({})));
    }

    // Conversation end
    if matches!(
        lower.trim(),
        "goodbye" | "bye" | "that's all" | "thats all" | "להתראות" | "ביי" | "пока" | "до свидания"
    ) {
        return Some(("conversation.end".into(), json!({ "reason": "done" })));
    }

    // Current local time
    if lower.contains("what time")
        || lower.contains("current time")
        || lower.contains("מה השעה")
        || lower.contains("который час")
    {
        return Some(("clock.now".into(), json!({})));
    }

    // Close sound overlay
    if lower.contains("close sound") || lower.contains("סגור צליל") || lower.contains("закрой звук") {
        return Some(("sounds.close".into(), json!({})));
    }

    // Unified background jobs progress / cancel
    if lower.contains("cancel job ") {
        if let Some(rest) = text.split_once("job ").or_else(|| text.split_once("Job ")) {
            let id = rest
                .1
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
            if !id.is_empty() {
                return Some(("jobs.cancel".into(), json!({ "job_id": id })));
            }
        }
    }
    if lower.contains("coming along")
        || lower.contains("status of background jobs")
        || lower.contains("background jobs")
        || lower.contains("list jobs")
        || lower.contains("active jobs")
    {
        return Some(("jobs.list".into(), json!({})));
    }

    // Optional read-only Calendar next event
    if lower.contains("calendar")
        || lower.contains("next event")
        || lower.contains("האירוע הבא")
        || lower.contains("יומן")
        || lower.contains("календар")
    {
        return Some(("calendar.next".into(), json!({})));
    }

    // Lyrics toggle ("show lyrics", "hide lyrics", "הצג מילים", "покажи текст")
    if lower.contains("lyrics") || lower.contains("מילים") || lower.contains("текст песни") {
        let action = if lower.contains("hide")
            || lower.contains("close")
            || lower.contains("off")
            || lower.contains("הסתר")
            || lower.contains("скрой")
        {
            "hide"
        } else {
            "show"
        };
        return Some(("music.lyrics".into(), json!({ "action": action })));
    }

    // Default music player ("set default music player to spotify")
    if (lower.contains("default music") || lower.contains("default player"))
        && let Some(prov) = extract_music_provider_alias(&lower)
    {
        return Some(("music.set_default".into(), json!({ "provider": prov })));
    }

    // Music provider playback ("play X on spotify", "play X on youtube music", "play X on apple music")
    if lower.contains("spotify")
        || lower.contains("youtube music")
        || lower.contains("yt music")
        || lower.contains("apple music")
        || lower.contains("ספוטיפיי")
        || lower.contains("יוטיוב מיוזיק")
        || lower.contains("אפל מיוזיק")
        || lower.contains("спотифай")
        || lower.contains("ютуб мьюзик")
    {
        let provider = extract_music_provider_alias(&lower).unwrap_or("spotify");
        if lower.contains("link ") || lower.contains("sign in") || lower.contains("login") {
            return Some(("music.account_link".into(), json!({ "provider": provider })));
        }
        if lower.contains("pause") || lower.contains("השהה") || lower.contains("пауза") {
            return Some((
                "music.control".into(),
                json!({ "action": "pause", "provider": provider }),
            ));
        }
        if lower.contains("next") || lower.contains("skip") {
            return Some((
                "music.control".into(),
                json!({ "action": "next", "provider": provider }),
            ));
        }
        if lower.contains("previous") {
            return Some((
                "music.control".into(),
                json!({ "action": "previous", "provider": provider }),
            ));
        }
        let cleaned = strip_music_provider_phrases(&lower);
        return Some((
            "music.play".into(),
            json!({ "query": cleaned, "provider": provider }),
        ));
    }

    // YouTube (open / search / play / control)
    if lower.contains("youtube") || lower.contains("יוטיוב") || lower.contains("ютуб") {
        if lower.contains("pause") || lower.contains("השהה") || lower.contains("пауза") {
            return Some(("youtube.control".into(), json!({ "action": "pause" })));
        }
        if lower.contains("resume") || lower.contains("המשך") || lower.contains("продолж") {
            return Some(("youtube.control".into(), json!({ "action": "resume" })));
        }
        if lower.starts_with("open youtube") {
            return Some(("youtube.open".into(), json!({})));
        }
        if lower.starts_with("search youtube") {
            let q = text
                .split_whitespace()
                .skip(2)
                .collect::<Vec<_>>()
                .join(" ");
            return Some(("youtube.search".into(), json!({ "query": q })));
        }
        let cleaned = lower
            .replace("on youtube", "")
            .replace("youtube", "")
            .replace("play", "")
            .trim()
            .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ')
            .to_string();
        let query = if cleaned.is_empty() {
            "lullaby".to_string()
        } else {
            cleaned
        };
        return Some(("youtube.play".into(), json!({ "query": query })));
    }

    // Character list / rotation toggle / switch
    if lower.contains("list characters") || lower.contains("which characters") || lower.contains("show characters") {
        return Some(("character.list".into(), json!({})));
    }
    if lower.starts_with("disable character ") || lower.starts_with("enable character ") {
        let enabled = lower.starts_with("enable character ");
        let id = lower
            .split_whitespace()
            .nth(2)
            .unwrap_or("alfred")
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        return Some((
            "character.set_enabled".into(),
            json!({ "id": id, "enabled": enabled }),
        ));
    }
    if lower.contains("switch character to ") || lower.contains("show alfred") || lower.contains("use character ") {
        let id = if let Some(rest) = lower.split("switch character to ").nth(1) {
            rest.split_whitespace().next().unwrap_or("alfred")
        } else if let Some(rest) = lower.split("use character ").nth(1) {
            rest.split_whitespace().next().unwrap_or("alfred")
        } else {
            "alfred"
        };
        let visible = !lower.contains("hide");
        return Some((
            "character.set".into(),
            json!({ "id": id.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'), "visible": visible }),
        ));
    }

    // Sounds FTS5 search
    if lower.starts_with("search sounds") || lower.starts_with("find sound") || lower.contains("חפש צליל") || lower.contains("найди звук") {
        let q = text
            .split_whitespace()
            .skip(2)
            .collect::<Vec<_>>()
            .join(" ");
        let query = if q.is_empty() { "duck".to_string() } else { q };
        return Some(("sounds.search".into(), json!({ "query": query })));
    }

    // Sounds: replay / different / play
    if lower.contains("again") || lower.contains("replay") || lower.contains("עוד פעם") || lower.contains("ещё раз") || lower.contains("еще раз") {
        return Some(("sounds.replay".into(), json!({})));
    }
    if lower.contains("different") || lower.contains("another sound") || lower.contains("אחר") || lower.contains("другой") {
        return Some(("sounds.different".into(), json!({})));
    }
    if lower.contains("duck") || lower.contains("ברווז") || lower.contains("утк") {
        if lower.contains("cave") {
            return Some((
                "sounds.play".into(),
                json!({ "subject": "duck", "qualifier": "in a cave" }),
            ));
        }
        return Some(("sounds.play".into(), json!({ "subject": "duck" })));
    }
    if lower.contains("dump truck") || lower.contains("משאית") || lower.contains("самосвал") {
        return Some(("sounds.play".into(), json!({ "subject": "dump truck" })));
    }
    if lower.contains("lion") || lower.contains("אריה") || lower.contains("лев") {
        return Some(("sounds.play".into(), json!({ "subject": "lion" })));
    }

    // Mentions, cancellations and incomplete commands cannot create timers.
    if let Some(timer) = crate::voice::countdown::explicit_countdown(&lower) {
        return Some(("timer.set".into(), json!({"duration_secs":timer.seconds})));
    }
    if crate::voice::countdown::mentions_timer(&lower) {
        return None;
    }

    // Settings undo / patch
    if matches!(lower.trim().trim_end_matches(['.', '!']),
        "undo" | "undo last change" | "undo the last change" | "undo that"
        | "בטל שינוי" | "בטל את השינוי האחרון" | "בטל שינוי אחרון"
        | "отмени изменение" | "отмени последнее изменение")
    {
        return Some(("settings.undo".into(), json!({})));
    }
    if lower.contains("night mode") || lower.contains("מצב לילה") || lower.contains("ночной режим") {
        let on = !lower.contains("off") && !lower.contains("כבה") && !lower.contains("выключ");
        return Some(("settings.patch".into(), json!({ "night_mode": on })));
    }
    // Home Assistant (never-domains, confirm-domains, and allowlisted lights)
    if lower.contains("unlock") || lower.contains("lock") || lower.contains("מנעול") || lower.contains("замок") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "lock.front_door", "action": "open", "confirmed": confirmed }),
        ));
    }
    if lower.contains("alarm") || lower.contains("אזעקה") || lower.contains("сигнализац") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "alarm_control_panel.home", "action": "off", "confirmed": confirmed }),
        ));
    }
    if lower.contains("garage") || lower.contains("חניה") || lower.contains("гараж") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "cover.garage", "action": "open", "confirmed": confirmed }),
        ));
    }
    if lower.contains("shutter") || lower.contains("תריס") || lower.contains("жалюзи") {
        let action = if lower.contains("close") || lower.contains("סגור") || lower.contains("закрой") {
            "close"
        } else {
            "open"
        };
        return Some((
            "home.set".into(),
            json!({ "entity_id": "cover.living_room_shutter", "action": action, "confirmed": confirmed }),
        ));
    }
    if lower.contains("kitchen") || lower.contains("מטבח") || lower.contains("кухн") {
        let action = match lower.trim().trim_end_matches(['.', '!']) {
            "turn off the kitchen light" | "turn off the kitchen lights" | "turn the kitchen light off"
            | "turn off kitchen lights" | "turn off kitchen light" | "כבה את האור במטבח"
            | "תכבה את האור במטבח" | "выключи свет на кухне" => "off",
            "turn on the kitchen light" | "turn on the kitchen lights" | "turn the kitchen light on"
            | "turn on kitchen lights" | "turn on kitchen light" | "הדלק את האור במטבח"
            | "תדליק את האור במטבח" | "включи свет на кухне" => "on",
            _ => return None,
        };
        return Some((
            "home.set".into(),
            json!({ "entity_id": "light.kitchen", "action": action }),
        ));
    }
    if lower.contains("movie night") {
        return Some(("home.scene".into(), json!({ "scene_id": "scene.movie_night" })));
    }

    let trimmed_text = text.trim();
    for prefix in [
        "search the web for ",
        "search web for ",
        "web search ",
        "look up ",
        "חפש באינטרנט ",
        "найди в интернете ",
    ] {
        let prefix_chars = prefix.chars().count();
        let head: String = trimmed_text.chars().take(prefix_chars).collect();
        if head.to_lowercase() == prefix {
            let rest: String = trimmed_text.chars().skip(prefix_chars).collect();
            let query = rest.trim();
            if !query.is_empty() {
                return Some(("web.search".into(), json!({ "query": query })));
            }
        }
    }

    None
}

pub(super) fn summarize_tool_reply(tool: &str, res: &ToolInvocationResult, lang: &str) -> String {
    if !res.ok {
        let msg = res
            .output
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("blocked by policy");
        return match lang {
            "he" => format!("אי אפשר לבצע את הפעולה: {msg}"),
            "ru" => format!("Не могу выполнить действие: {msg}"),
            _ => format!("I can't do that: {msg}"),
        };
    }
    if crate::duplex::waiting_for_device(&res.output) {
        return match lang {
            "he" => "עדיין מחכה לאישור מהמכשיר.".into(),
            "ru" => "Жду подтверждения от устройства.".into(),
            _ => "Waiting for the device to confirm.".into(),
        };
    }
    if res.output.get("status").and_then(Value::as_str) == Some("confirmation_required") {
        return match lang {
            "he" => "הפעולה הזו דורשת אישור. לאשר?".into(),
            "ru" => "Это действие требует подтверждения. Подтверждаете?".into(),
            _ => "That action needs confirmation. Should I go ahead?".into(),
        };
    }
    if let Some(question) = res.output["ask_parent"].as_str()
        && matches!(tool, "sounds.play" | "sounds.different")
    {
        return question.to_owned();
    }
    if matches!(res.output["status"].as_str(), Some("cache_miss" | "ambiguous_miss" | "non_sound_subject" | "no_alternate")) {
        return match lang {
            "he" => "איזה צליל להשמיע?".into(),
            "ru" => "Какой звук включить?".into(),
            _ => "Which sound?".into(),
        };
    }
    match (tool, lang) {
        ("sounds.play", "he") => "הנה הצליל.".into(),
        ("sounds.play", "ru") => "Включаю звук.".into(),
        ("sounds.play", _) => "Playing that sound now.".into(),
        ("timer.set", "he") => "הטיימר הוגדר.".into(),
        ("timer.set", "ru") => "Таймер установлен.".into(),
        ("timer.set", _) => "Timer set.".into(),
        ("timer.cancel", "he") => "הטיימר בוטל.".into(),
        ("timer.cancel", "ru") => "Таймер отменён.".into(),
        ("timer.cancel", _) => "Timer cancelled.".into(),
        ("home.set", "he") => "בוצע.".into(),
        ("home.set", "ru") => "Готово.".into(),
        ("home.set", _) => "Done.".into(),
        ("web.search", _) => "Here is what I found.".into(),
        _ => "Done.".into(),
    }
}

pub(super) fn extract_music_provider_alias(lower: &str) -> Option<&'static str> {
    if lower.contains("youtube music")
        || lower.contains("yt music")
        || lower.contains("ytm")
        || lower.contains("יוטיוב מיוזיק")
        || lower.contains("ютуб мьюзик")
    {
        Some("youtube_music")
    } else if lower.contains("spotify")
        || lower.contains("ספוטיפיי")
        || lower.contains("спотифай")
    {
        Some("spotify")
    } else if lower.contains("apple music")
        || lower.contains("אפל מיוזיק")
        || lower.contains("эппл мьюзик")
    {
        Some("apple_music")
    } else if lower.contains("youtube") || lower.contains("יוטיוב") || lower.contains("ютуб") {
        Some("youtube")
    } else {
        None
    }
}

pub(super) fn strip_music_provider_phrases(lower: &str) -> String {
    let mut s = lower.to_string();
    for pat in [
        "on youtube music",
        "on yt music",
        "youtube music",
        "yt music",
        "on spotify",
        "spotify",
        "on apple music",
        "apple music",
        "בספוטיפיי",
        "ספוטיפיי",
        "ביוטיוב מיוזיק",
        "יוטיוב מיוזיק",
        "באפל מיוזיק",
        "אפל מיוזיק",
        "на спотифай",
        "спотифай",
        "на ютуб мьюзик",
        "ютуб мьюзик",
        "play ",
        "play",
        "נגן ",
        "תנגן ",
        "включи ",
    ] {
        s = s.replace(pat, " ");
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
