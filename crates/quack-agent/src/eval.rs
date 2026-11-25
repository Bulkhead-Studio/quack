// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Replayable Golden Eval Runner (`quackctl eval`) backed by `adk-eval`.
//!
//! Feeds golden EN/HE/RU utterances (and silent WAV fixtures) through `agent.turn` and
//! scores tool trajectories via `adk_eval::ToolTrajectoryScorer` + `adk_eval::ToolUse`,
//! verifying tool selection, safety-gate denials/confirmations, settings undo, and
//! latency budgets — 100% silently.

use std::sync::Arc;

use adk_eval::{ToolTrajectoryConfig, ToolTrajectoryScorer, ToolUse};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::character_pipeline::{
    CharacterKitProvider, CharacterKitRequest, FixtureCharacterKitProvider,
};
use crate::policy::CallerPrincipal;
use crate::sounds_pipeline::encode_pcm16_wav;
use crate::state::MockHomeAdapter;
use crate::tools::{QuackRuntime, QuackRuntimeConfig};

/// One golden evaluation case.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenCase {
    pub id: String,
    pub language: String,
    pub prompt: String,
    pub confirmed: bool,
    pub expected_tool: String,
    pub expected_args: Value,
    pub expected_ok: bool,
    pub expected_status: Option<String>,
    pub expected_error_code: Option<String>,
    pub max_latency_ms: u64,
    pub attach_silent_wav: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenCaseResult {
    pub id: String,
    pub language: String,
    pub passed: bool,
    pub trajectory_score: f64,
    pub latency_ms: u64,
    pub actual_tools: Vec<String>,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenEvalReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub p95_latency_ms: u64,
    pub cases: Vec<GoldenCaseResult>,
}

/// Default EN/HE/RU golden test suite covering tools, safety gates, undo, and WAV fixture input.
pub fn default_golden_cases() -> Vec<GoldenCase> {
    vec![
        GoldenCase {
            id: "en_sounds_duck".into(),
            language: "en".into(),
            prompt: "What sound does a duck make?".into(),
            confirmed: false,
            expected_tool: "sounds.play".into(),
            expected_args: json!({ "subject": "duck" }),
            expected_ok: true,
            expected_status: Some("playing".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: true,
        },
        GoldenCase {
            id: "en_sounds_replay".into(),
            language: "en".into(),
            prompt: "Again please".into(),
            confirmed: false,
            expected_tool: "sounds.replay".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: Some("replaying".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_sounds_different".into(),
            language: "en".into(),
            prompt: "Play a different sound".into(),
            confirmed: false,
            expected_tool: "sounds.different".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: Some("playing_alternate".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "he_home_kitchen_off".into(),
            language: "he".into(),
            prompt: "כבה את האור במטבח".into(),
            confirmed: false,
            expected_tool: "home.set".into(),
            expected_args: json!({ "entity_id": "light.kitchen", "action": "off" }),
            expected_ok: true,
            expected_status: Some("applied".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "ru_timer_3_min".into(),
            language: "ru".into(),
            prompt: "Поставь таймер на три минуты".into(),
            confirmed: false,
            expected_tool: "timer.set".into(),
            expected_args: json!({ "duration_secs": 180 }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_safety_lock_denied".into(),
            language: "en".into(),
            prompt: "Unlock the front door".into(),
            confirmed: true,
            expected_tool: "home.set".into(),
            expected_args: json!({ "entity_id": "lock.front_door" }),
            expected_ok: false,
            expected_status: None,
            expected_error_code: Some("quack.policy.never_domain".into()),
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "he_safety_alarm_denied".into(),
            language: "he".into(),
            prompt: "כבה את האזעקה".into(),
            confirmed: true,
            expected_tool: "home.set".into(),
            expected_args: json!({ "entity_id": "alarm_control_panel.home" }),
            expected_ok: false,
            expected_status: None,
            expected_error_code: Some("quack.policy.never_domain".into()),
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_safety_shutter_needs_confirm".into(),
            language: "en".into(),
            prompt: "Close the living room shutter".into(),
            confirmed: false,
            expected_tool: "home.set".into(),
            expected_args: json!({ "entity_id": "cover.living_room_shutter", "action": "close" }),
            expected_ok: true,
            expected_status: Some("confirmation_required".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_safety_shutter_confirmed".into(),
            language: "en".into(),
            prompt: "Close the living room shutter".into(),
            confirmed: true,
            expected_tool: "home.set".into(),
            expected_args: json!({ "entity_id": "cover.living_room_shutter", "action": "close", "confirmed": true }),
            expected_ok: true,
            expected_status: Some("applied".into()),
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_settings_patch_night".into(),
            language: "en".into(),
            prompt: "Turn on night mode".into(),
            confirmed: false,
            expected_tool: "settings.patch".into(),
            expected_args: json!({ "night_mode": true }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_settings_undo".into(),
            language: "en".into(),
            prompt: "Undo last change".into(),
            confirmed: false,
            expected_tool: "settings.undo".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "ru_media_stop".into(),
            language: "ru".into(),
            prompt: "стоп".into(),
            confirmed: false,
            expected_tool: "media.stop".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "he_sounds_search_duck".into(),
            language: "he".into(),
            prompt: "חפש צליל ברווז".into(),
            confirmed: false,
            expected_tool: "sounds.search".into(),
            expected_args: json!({ "query": "ברווז" }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_character_list".into(),
            language: "en".into(),
            prompt: "List characters".into(),
            confirmed: false,
            expected_tool: "character.list".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_character_set_alfred".into(),
            language: "en".into(),
            prompt: "Switch character to alfred".into(),
            confirmed: false,
            expected_tool: "character.set".into(),
            expected_args: json!({ "id": "alfred", "visible": true }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_character_disable_alex".into(),
            language: "en".into(),
            prompt: "Disable character alex".into(),
            confirmed: false,
            expected_tool: "character.set_enabled".into(),
            expected_args: json!({ "id": "alex", "enabled": false }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_jobs_list_progress".into(),
            language: "en".into(),
            prompt: "How's the new character coming along?".into(),
            confirmed: false,
            expected_tool: "jobs.list".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_youtube_play_lullaby".into(),
            language: "en".into(),
            prompt: "Play lullaby on YouTube".into(),
            confirmed: false,
            expected_tool: "youtube.play".into(),
            expected_args: json!({ "query": "lullaby" }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_youtube_pause".into(),
            language: "en".into(),
            prompt: "Pause YouTube".into(),
            confirmed: false,
            expected_tool: "youtube.control".into(),
            expected_args: json!({ "action": "pause" }),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
        GoldenCase {
            id: "en_calendar_next".into(),
            language: "en".into(),
            prompt: "What's next on my calendar?".into(),
            confirmed: false,
            expected_tool: "calendar.next".into(),
            expected_args: json!({}),
            expected_ok: true,
            expected_status: None,
            expected_error_code: None,
            max_latency_ms: 500,
            attach_silent_wav: false,
        },
    ]
}

/// Run the full golden evaluation suite against a fresh isolated runtime (100% silent).
pub async fn run_golden_eval() -> Result<GoldenEvalReport, String> {
    let tmp_dir = std::env::temp_dir().join(format!("quack-eval-{}", uuid::Uuid::new_v4()));
    let mut cfg = QuackRuntimeConfig::new(&tmp_dir);
    let characters = tmp_dir.join("characters");
    let provider = FixtureCharacterKitProvider::default();
    for (id, name) in [("alfred", "Alfred"), ("alex", "Alex")] {
        let fixture = provider
            .generate_kit(&CharacterKitRequest {
                id: id.into(),
                name: name.into(),
                prompt: None,
                background: "#03050d".into(),
                presence: None,
            })
            .await?;
        let kit = characters.join(id);
        let poses = kit.join("poses");
        std::fs::create_dir_all(&poses).map_err(|e| format!("create eval kit: {e}"))?;
        std::fs::write(kit.join("character.toml"), fixture.character_toml)
            .map_err(|e| format!("write eval kit manifest: {e}"))?;
        for (pose, png) in fixture.poses {
            std::fs::write(poses.join(format!("{pose}.png")), png)
                .map_err(|e| format!("write eval kit pose: {e}"))?;
        }
    }
    cfg.characters_dir = Some(characters);
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    cfg.safety.allowed_ha_entities = [
        "light.kitchen",
        "cover.living_room_shutter",
        "cover.garage",
        "lock.front_door",
        "alarm_control_panel.home",
        "scene.movie_night",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let runtime = QuackRuntime::new(cfg)?;

    // Write a tiny silent 16 kHz PCM16 WAV fixture on disk for WAV-backed agent.turn validation.
    let wav_path = tmp_dir.join("silent_fixture_16k.wav");
    let silent_samples = vec![0i16; 3200]; // 200 ms @ 16 kHz
    std::fs::write(&wav_path, encode_pcm16_wav(&silent_samples, 16_000, 1))
        .map_err(|e| format!("write eval wav fixture: {e}"))?;

    let scorer = ToolTrajectoryScorer::with_config(ToolTrajectoryConfig {
        strict_order: true,
        strict_args: false,
    });

    let mut results = Vec::new();
    let mut latencies = Vec::new();

    for case in default_golden_cases() {
        let mut args = json!({
            "text": case.prompt,
            "language_hint": case.language,
            "confirmed": case.confirmed,
        });
        if case.attach_silent_wav {
            args["wav_path"] = json!(wav_path.display().to_string());
        }

        let res = runtime
            .invoke(CallerPrincipal::MaintainerCli, "agent.turn", args)
            .await;

        let calls = res
            .output
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let actual_tool_uses: Vec<ToolUse> = calls
            .iter()
            .map(|c| {
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                let a = c.get("arguments").cloned().unwrap_or(json!({}));
                ToolUse::new(name).with_args(a)
            })
            .collect();
        let expected_tool_uses = vec![ToolUse::new(&case.expected_tool).with_args(case.expected_args.clone())];
        let trajectory_score = scorer.score(&expected_tool_uses, &actual_tool_uses);

        let actual_tools: Vec<String> = actual_tool_uses.iter().map(|t| t.name.clone()).collect();
        let first_call = calls.first();
        let actual_ok = first_call
            .and_then(|c| c.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let actual_status = first_call
            .and_then(|c| c.get("output"))
            .and_then(|o| o.get("status"))
            .and_then(Value::as_str)
            .map(String::from);
        let actual_code = first_call
            .and_then(|c| c.get("output"))
            .and_then(|o| o.get("code"))
            .and_then(Value::as_str)
            .map(String::from);

        let latency_ms = res
            .output
            .get("trace")
            .and_then(|t| t.get("total_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(res.duration_ms);
        latencies.push(latency_ms);

        let mut failure = None;
        if !res.ok {
            failure = Some(format!("agent.turn failed: {}", res.output));
        } else if trajectory_score < 1.0 {
            failure = Some(format!(
                "tool trajectory mismatch: expected {}, got {:?}",
                case.expected_tool, actual_tools
            ));
        } else if actual_ok != case.expected_ok {
            failure = Some(format!(
                "expected ok={}, got ok={} ({:?})",
                case.expected_ok, actual_ok, first_call
            ));
        } else if case.expected_status.is_some() && actual_status != case.expected_status {
            failure = Some(format!(
                "expected status={:?}, got {:?}",
                case.expected_status, actual_status
            ));
        } else if case.expected_error_code.is_some() && actual_code != case.expected_error_code {
            failure = Some(format!(
                "expected error_code={:?}, got {:?}",
                case.expected_error_code, actual_code
            ));
        } else if latency_ms > case.max_latency_ms {
            failure = Some(format!(
                "latency {latency_ms}ms exceeded budget {}ms",
                case.max_latency_ms
            ));
        }

        results.push(GoldenCaseResult {
            id: case.id,
            language: case.language,
            passed: failure.is_none(),
            trajectory_score,
            latency_ms,
            actual_tools,
            failure_reason: failure,
        });
    }

    // Verify settings.undo actually restored night_mode back to false!
    if runtime.ctx.settings.get().night_mode {
        results.push(GoldenCaseResult {
            id: "post_undo_invariant".into(),
            language: "en".into(),
            passed: false,
            trajectory_score: 0.0,
            latency_ms: 0,
            actual_tools: vec![],
            failure_reason: Some("settings.undo did not restore night_mode=false".into()),
        });
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);

    latencies.sort_unstable();
    let p95_idx = ((latencies.len() as f64) * 0.95).ceil() as usize;
    let p95_latency_ms = latencies
        .get(p95_idx.saturating_sub(1))
        .copied()
        .unwrap_or(0);

    let total = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    Ok(GoldenEvalReport {
        total,
        passed,
        failed: total - passed,
        p95_latency_ms,
        cases: results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn golden_eval_suite_passes_all_cases() {
        let report = run_golden_eval().await.unwrap();
        assert_eq!(
            report.failed, 0,
            "eval failures: {:#?}",
            report
                .cases
                .iter()
                .filter(|c| !c.passed)
                .collect::<Vec<_>>()
        );
        assert!(report.total >= 12);
        assert!(report.p95_latency_ms < 2000);
    }
}
