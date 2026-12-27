// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Zero-PII game health rollups and shared voice tool-classification helpers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::trace::TurnTrace;

/// Same-turn launch family for a canonical voice tool: at most one sound, canvas, or media launch
/// may run per provider turn. Shared by the live voice loop guard and health scorecards.
pub fn launch_tool_family(canonical_tool: &str) -> Option<&'static str> {
    match canonical_tool {
        "sounds.play" | "sounds.replay" | "sounds.different" => Some("sounds.play"),
        "sounds.create" => Some("sounds.create"),
        "canvas.show" => Some("canvas.show"),
        "canvas.close" => Some("canvas.close"),
        "youtube.play" | "music.play" => Some("media.play"),
        _ => None,
    }
}

/// Fast read-only query tools whose spoken answer comes strictly from the post-tool result.
/// Shared by the live voice loop pre-tool filler fence and health scorecards so query-tool
/// pre+post double speech is caught cleanly without ever suppressing the post-tool answer.
pub fn is_query_tool(canonical_tool: &str) -> bool {
    matches!(
        canonical_tool,
        "clock.now"
            | "sounds.search"
            | "weather.get"
            | "calendar.next"
            | "web.search"
            | "home.list"
            | "music.search"
            | "youtube.search"
            | "jobs.list"
            | "timer.list"
            | "device.status"
            | "memory.search"
            | "memory.list"
            | "memory.plays"
            | "memory.favorites"
            | "memory.variety"
    )
}

/// Zero-PII game stage telemetry rollup across a health window.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GameHealthRollup {
    #[serde(default)]
    pub game_turns: u64,
    #[serde(default)]
    pub completed_turns: u64,
    #[serde(default)]
    pub clue_preempted_count: u64,
    #[serde(default)]
    pub unsolicited_tts_count: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub answer_sources: BTreeMap<String, u64>,
}

pub(super) fn summarize_game_health(traces: &[&TurnTrace]) -> GameHealthRollup {
    let mut out = GameHealthRollup::default();
    for trace in traces {
        let Some(c) = trace.canvas.as_ref() else {
            continue;
        };
        if !c.game {
            continue;
        }
        out.game_turns += 1;
        if c.completed {
            out.completed_turns += 1;
        }
        out.clue_preempted_count = out
            .clue_preempted_count
            .saturating_add(u64::from(c.clue_preempted_count));
        out.unsolicited_tts_count = out
            .unsolicited_tts_count
            .saturating_add(u64::from(c.unsolicited_tts_count));
        if let Some(src) = c.answer_source {
            let key = serde_json::to_value(src)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "unknown".into());
            *out.answer_sources.entry(key).or_insert(0) += 1;
        }
    }
    out
}
