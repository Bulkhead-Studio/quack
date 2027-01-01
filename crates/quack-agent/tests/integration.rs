// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! End-to-end integration tests for `quack-agent`, MCP (stdio + Streamable HTTP),
//! `quackctl` CLI, `adk-plugin` safety gates, and the `sounds.create` pipeline.

#[path = "../../quack/tests/support/character_fixtures.rs"]
mod character_fixtures;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;

use quack_agent::character_pipeline::{
    CharacterKitProvider, CharacterKitRequest, FixtureCharacterKitProvider, GeneratedCharacterKit,
};
use quack_agent::eval::run_golden_eval;
use quack_agent::mcp_server::{assert_gemini_safe_schema, bind_http, handle_message, serve_http};
use quack_agent::pack_index::PackRecord;
use quack_agent::policy::{CallerPrincipal, sanitize_text};
use quack_agent::sounds_pipeline::{
    AudioAsset, AudioProvider, CreateJobState, FixtureAudioProvider, FixtureVisualProvider,
    PackBudget, ReadyPromptDecision, STAGING_CAP_BYTES, encode_minimal_ogg_opus_fixture,
    encode_solid_png,
};
use quack_agent::state::MockHomeAdapter;
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use serde_json::{Value, json};
use tempfile::tempdir;

#[tokio::test]
async fn end_to_end_sounds_timers_layout_and_undo() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Sounds play (frame-before-audio), replay, different, stop.
    let play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck" }),
        )
        .await;
    assert!(play.ok, "{:?}", play.output);
    assert_eq!(play.output["presentation"]["first_frame_ready"], true);
    assert_eq!(play.output["presentation"]["audio_started_after_frame"], true);
    let pres_id = play.output["presentation"]["presentation_id"].as_u64().unwrap();
    assert_eq!(pres_id, 1);
    let take1 = play.output["presentation"]["take_id"].as_str().unwrap().to_string();

    let replay = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.replay", json!({}))
        .await;
    assert!(replay.ok);
    assert_eq!(replay.output["presentation"]["presentation_id"], 2);
    assert_eq!(replay.output["presentation"]["take_id"], take1);

    let diff = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.different", json!({}))
        .await;
    assert!(diff.ok);
    assert_eq!(diff.output["presentation"]["presentation_id"], 3);
    assert_ne!(diff.output["presentation"]["take_id"].as_str().unwrap(), take1);

    // 2. Local timers work with zero HA/internet.
    let tset = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.set",
            json!({ "duration_secs": 180, "label": "pasta" }),
        )
        .await;
    assert!(tset.ok);
    let tid = tset.output["timer"]["id"].as_str().unwrap().to_string();
    let tlist = rt
        .invoke(CallerPrincipal::FamilyVoice, "timer.list", json!({}))
        .await;
    assert_eq!(tlist.output["timers"].as_array().unwrap().len(), 1);
    let tcancel = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.cancel",
            json!({ "id": tid }),
        )
        .await;
    assert!(tcancel.ok);
    let tlist2 = rt
        .invoke(CallerPrincipal::FamilyVoice, "timer.list", json!({}))
        .await;
    assert!(tlist2.output["timers"].as_array().unwrap().is_empty());

    // 3. Layout preview + apply + settings.undo.
    let prev = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "layout.preview",
            json!({
                "clock_face": "flip",
                "launcher": "watch",
                "character_visible": true,
                "clock_scale": 1.15
            }),
        )
        .await;
    assert!(prev.ok);
    assert_eq!(prev.output["valid"], true);
    assert_eq!(prev.output["stage_background"], "#03050d");
    let pid = prev.output["preview_id"].as_str().unwrap().to_string();

    let applied = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "layout.apply",
            json!({ "preview_id": pid, "expected_revision": 1 }),
        )
        .await;
    assert!(applied.ok, "{:?}", applied.output);
    assert_eq!(applied.output["settings"]["character_visible"], true);
    assert_eq!(applied.output["settings"]["launcher"], "watch");

    let undone = rt
        .invoke(CallerPrincipal::MaintainerCli, "settings.undo", json!({}))
        .await;
    assert!(undone.ok);
    assert_eq!(undone.output["settings"]["character_visible"], false);
    assert_eq!(undone.output["settings"]["launcher"], "grid");
}

#[tokio::test]
async fn sounds_create_rejects_254x660_and_accepts_1280x800() {
    // Portrait 254x660 rejected cleanly in staging; existing Packs preserved.
    let dir1 = tempdir().unwrap();
    let mut cfg_bad = QuackRuntimeConfig::new(dir1.path());
    cfg_bad.visual_provider = Some(Arc::new(FixtureVisualProvider {
        width: 254,
        height: 660,
        generated: true,
    }));
    cfg_bad.audio_provider = Some(Arc::new(FixtureAudioProvider::default()));
    let rt_bad = QuackRuntime::new(cfg_bad).unwrap();
    let res = rt_bad
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.create",
            json!({ "subject": "alien", "qualifier": "underwater", "wait": true }),
        )
        .await;
    assert!(!res.ok, "a rejected visual is never a successful creation");
    assert_eq!(res.output["error"], "visual_rejected");
    assert!(rt_bad.ctx.jobs.list(None, None).jobs.iter().any(
        |job| job.kind == "sounds.create" && job.status == quack_agent::jobs::JobStatus::Failed
    ));
    // Existing built-in duck Pack remains intact.
    assert!(rt_bad.ctx.sounds.find_pack("duck", None).is_some());

    // Valid 1280x800 accepted, installed atomically, and surfaces Ready prompt when turn matches.
    let dir2 = tempdir().unwrap();
    let mut cfg_ok = QuackRuntimeConfig::new(dir2.path());
    cfg_ok.pack_budget = PackBudget::default();
    let rt_ok = QuackRuntime::new(cfg_ok).unwrap();
    let _t = rt_ok.ctx.sessions.begin_turn();
    let _p = rt_ok.ctx.sessions.begin_presentation();
    let res_ok = rt_ok
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.create",
            json!({ "subject": "alien", "qualifier": "underwater", "wait": true }),
        )
        .await;
    assert!(res_ok.ok);
    assert_eq!(
        serde_json::from_value::<CreateJobState>(res_ok.output["job"]["state"].clone()).unwrap()
            as u8,
        CreateJobState::Installed as u8
    );
    assert_eq!(
        serde_json::from_value::<ReadyPromptDecision>(
            res_ok.output["job"]["ready_decision"].clone()
        )
        .unwrap(),
        ReadyPromptDecision::SurfacePrompt
    );
    assert!(rt_ok
        .ctx
        .sounds
        .find_pack("alien", Some("underwater"))
        .is_some());
}

#[tokio::test]
async fn mcp_http_principal_enforcement_and_schema_hygiene() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    cfg.safety.allowed_ha_entities = ["light.kitchen", "lock.front_door"]
        .into_iter()
        .map(String::from)
        .collect();
    let rt = QuackRuntime::new(cfg).unwrap();

    // Every registered tool must pass Gemini schema safety.
    for tool in rt.list_tools(CallerPrincipal::MaintainerCli) {
        if let Some(schema) = tool.parameters_schema() {
            assert_gemini_safe_schema(&schema, tool.name(), true).unwrap();
        }
    }

    // Default read-only ExternalMcp cannot call maintainer-only `agent.turn`.
    let denied_turn = handle_message(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {
                "name": "agent.turn",
                "arguments": { "text": "כבה את האור במטבח" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(denied_turn["result"]["isError"], true, "{denied_turn}");

    // Serve over Streamable HTTP as MaintainerCli.
    let (listener, addr) = bind_http("127.0.0.1:0").await.unwrap();
    let srv_rt = rt.clone();
    let srv = tokio::spawn(async move {
        let _ = serve_http(srv_rt, CallerPrincipal::MaintainerCli, listener, vec![]).await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");

    // MaintainerCli over MCP can call agent.turn.
    let turn: Value = client
        .post(&url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "agent.turn",
                "arguments": { "text": "כבה את האור במטבח" }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(turn["result"]["isError"], false, "{turn}");
    assert_eq!(
        turn["result"]["structuredContent"]["tool_calls"][0]["name"],
        "home.set"
    );

    // Invisible Unicode chars injected into arguments are sanitized by adk-plugin.
    assert_eq!(
        sanitize_text(&format!("ok{}end", "\u{E0041}\u{200B}"), 64),
        "okend"
    );

    srv.abort();
}

#[tokio::test]
async fn golden_eval_runs_cleanly_and_silently() {
    let report = run_golden_eval().await.unwrap();
    assert_eq!(report.failed, 0);
    assert!(report.passed >= 12);
}

#[test]
fn quackctl_cli_subcommands_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_quackctl");
    let dir = tempdir().unwrap();

    // 1. quackctl tools (no-HA default omits home.*)
    let out = Command::new(bin)
        .env("QUACK_DATA_DIR", dir.path())
        .args(["tools"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["home_configured"], false);
    assert!(v["count"].as_u64().unwrap() >= 20);

    // 2. quackctl tool device.status
    let out = Command::new(bin)
        .env("QUACK_DATA_DIR", dir.path())
        .args(["tool", "device.status"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["output"]["clock_face"], "mint_light");

    // 3. quackctl prompt preview
    let out = Command::new(bin)
        .env("QUACK_DATA_DIR", dir.path())
        .args(["prompt", "preview"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let prompt = String::from_utf8(out.stdout).unwrap();
    assert!(prompt.contains("# Persona"));
    assert!(prompt.contains("# Local Sounds Packs"));
    assert!(prompt.contains("local packs installed"));
    assert!(prompt.contains("baby or toddler babbling"));
    assert!(!prompt.contains("- available:"));

    // 4. quackctl eval
    let out = Command::new(bin)
        .env("QUACK_DATA_DIR", dir.path())
        .args(["eval"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let eval_v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(eval_v["failed"], 0);

    // 5. quackctl mcp-stdio round-trip
    let mut child = Command::new(bin)
        .env("QUACK_DATA_DIR", dir.path())
        .args(["mcp-stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"2025-11-25\"}}}}"
        )
        .unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}}"
        )
        .unwrap();
    }
    let mcp_out = child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let lines: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-11-25");
}

struct CompactOggProvider;
#[async_trait::async_trait]
impl AudioProvider for CompactOggProvider {
    async fn fetch_audio(
        &self,
        _subject: &str,
        _qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        Ok(AudioAsset {
            bytes: encode_minimal_ogg_opus_fixture(48_000, 1, 140),
            generated: true,
            provenance: "test-ogg-opus".into(),
        })
    }
}

#[tokio::test]
async fn dynamic_character_list_set_undo_and_mcp_exposure() {
    let dir = tempdir().unwrap();
    let chars_dir = dir.path().join("characters");

    // Synthesize Alfred + a second family member Pack (`maya` on `#000000`).
    let alfred_dst = chars_dir.join("alfred");
    std::fs::create_dir_all(alfred_dst.join("poses")).unwrap();
    std::fs::write(
        alfred_dst.join("character.toml"),
        "format = 1\nid = \"alfred\"\nname = \"Alfred\"\nwake_word = \"Okay Alfred\"\n[colors]\nbackground = \"#03050d\"\n",
    )
    .unwrap();
    let dummy_pose = encode_solid_png(64, 64, [3, 5, 13]).unwrap();
    std::fs::write(alfred_dst.join("poses/idle.png"), &dummy_pose).unwrap();

    let maya_dst = chars_dir.join("maya");
    std::fs::create_dir_all(maya_dst.join("poses")).unwrap();
    std::fs::write(
        maya_dst.join("character.toml"),
        "format = 1\nid = \"maya\"\nname = \"Maya\"\nwake_word = \"Hey Maya\"\n[colors]\nbackground = \"#000000\"\nidle = \"#5a6e8c\"\n",
    )
    .unwrap();
    std::fs::write(maya_dst.join("poses/idle.png"), &dummy_pose).unwrap();

    let mut cfg = QuackRuntimeConfig::new(dir.path().join("state"));
    cfg.characters_dir = Some(chars_dir);
    let rt = QuackRuntime::new(cfg).unwrap();

    // 1. Default: characters OFF on pure #000000 black, 0 loaded RAM bytes.
    let list = rt
        .invoke(CallerPrincipal::MaintainerCli, "character.list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    assert_eq!(list.output["visible"], false);
    assert_eq!(list.output["stage_background"], "#000000");
    assert_eq!(list.output["characters"].as_array().unwrap().len(), 2);
    assert_eq!(rt.ctx.characters.loaded_ram_bytes(), 0);

    // 2. Enable Alfred -> #03050d stage background.
    let s1 = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.set",
            json!({ "id": "alfred", "visible": true }),
        )
        .await;
    assert!(s1.ok, "{:?}", s1.output);
    assert_eq!(s1.output["id"], "alfred");
    assert_eq!(s1.output["background"], "#03050d");
    assert_eq!(s1.output["effective_stage_background"], "#03050d");
    assert_eq!(s1.output["visible"], true);

    // 3. Switch dynamically to Maya -> #000000 background, Alfred evicted from RAM!
    let s2 = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.set",
            json!({ "id": "maya", "visible": true }),
        )
        .await;
    assert!(s2.ok, "{:?}", s2.output);
    assert_eq!(s2.output["id"], "maya");
    assert_eq!(s2.output["background"], "#000000");
    assert_eq!(s2.output["evicted_previous_id"], "alfred");
    assert_eq!(s2.output["ram_evicted"], true);

    // 4. settings.undo rolls back to Alfred cleanly.
    let undo = rt
        .invoke(CallerPrincipal::MaintainerCli, "settings.undo", json!({}))
        .await;
    assert!(undo.ok);
    assert_eq!(undo.output["settings"]["active_character_id"], "alfred");
    assert_eq!(undo.output["settings"]["character_visible"], true);

    // 5. Maintainer MCP exposes `character.list` and `character.set` (default ExternalMcp does not).
    let mcp_list = handle_message(
        &rt,
        CallerPrincipal::MaintainerCli,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await
    .unwrap();
    let names: Vec<&str> = mcp_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"character.list"));
    assert!(names.contains(&"character.set"));
    assert!(names.contains(&"sounds.search"));
}

#[tokio::test]
async fn fts5_sounds_search_multilingual_under_2ms_and_ram_hygiene() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // Seed two qualified Packs in SQLite FTS5 index.
    rt.ctx
        .pack_index
        .upsert(&PackRecord {
            canonical_id: "duck-in-a-cave".into(),
            subject: "duck".into(),
            title: "Duck (in a cave)".into(),
            aliases_en: "duck quack cave".into(),
            aliases_he: "ברווז במערה".into(),
            aliases_ru: "утка в пещере".into(),
            qualifier: "in a cave".into(),
            tags: "echo cave".into(),
            generated: true,
            pinned: false,
            size_bytes: 12_000,
            last_played_at: 10,
            local_path: Some("packs/duck-in-a-cave".into()),
            thumb_path: Some("packs/duck-in-a-cave/thumb.jpg".into()),
            archive_uri: None,
            sha256: "builtin-duck-cave".into(),
            visual_format: "jpeg".into(),
            audio_format: "opus".into(),
            ..Default::default()
        })
        .unwrap();
    rt.ctx
        .pack_index
        .upsert(&PackRecord {
            canonical_id: "alien-underwater".into(),
            subject: "alien".into(),
            title: "Alien (underwater)".into(),
            aliases_en: "alien sneezing bubbles".into(),
            aliases_he: "חייזר מתחת למים".into(),
            aliases_ru: "пришелец под водой".into(),
            qualifier: "underwater".into(),
            tags: "bubbles underwater".into(),
            category: "fantasy".into(),
            generated: true,
            pinned: false,
            size_bytes: 11_000,
            last_played_at: 11,
            local_path: None,
            thumb_path: None,
            archive_uri: None,
            sha256: "evicted-unarchived".into(),
            visual_format: "jpeg".into(),
            audio_format: "opus".into(),
            ..Default::default()
        })
        .unwrap();

    for (q, expected_id) in [
        ("duck", "duck"),
        ("ברווז", "duck"),
        ("утка", "duck"),
        ("in a cave", "duck-in-a-cave"),
        ("underwater", "alien-underwater"),
    ] {
        let res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "sounds.search",
                json!({ "query": q }),
            )
            .await;
        assert!(res.ok, "{:?}", res.output);
        let query_us = res.output["query_us"].as_u64().unwrap();
        assert!(query_us < 2_000, "query '{q}' took {query_us} us (>= 2ms)");
        let matches = res.output["matches"].as_array().unwrap();
        assert!(
            matches
                .iter()
                .any(|m| m["canonical_id"].as_str() == Some(expected_id)),
            "query '{q}' did not match {expected_id}: {matches:?}"
        );
    }

    // Strict single-active-Pack RAM hygiene: zero preloading before play.
    assert_eq!(rt.ctx.sounds.preloaded_packs_count(), 0);
    assert_eq!(rt.ctx.sounds.active_decoded_bytes(), 0);

    // Play duck via Hebrew alias -> loads ONLY duck into RAM.
    let p1 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "ברווז" }),
        )
        .await;
    assert!(p1.ok, "{:?}", p1.output);
    assert_eq!(p1.output["status"], "playing");
    assert_eq!(p1.output["presentation"]["pack_id"], "duck");
    assert_eq!(p1.output["presentation"]["preloaded_packs_count"], 0);
    assert!(p1.output["presentation"]["active_decoded_bytes"].as_u64().unwrap() > 0);
    assert_eq!(rt.ctx.sounds.active_decoded_pack_id().as_deref(), Some("duck"));

    // Switch to lion -> previous duck buffer dropped immediately.
    let p2 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "lion" }),
        )
        .await;
    assert!(p2.ok);
    assert_eq!(p2.output["presentation"]["pack_id"], "lion");
    assert_eq!(p2.output["presentation"]["previous_dropped"], true);
    assert_eq!(rt.ctx.sounds.active_decoded_pack_id().as_deref(), Some("lion"));

    // media.stop drops active decoded buffer to 0 bytes.
    let stop = rt
        .invoke(CallerPrincipal::TouchUi, "media.stop", json!({}))
        .await;
    assert!(stop.ok);
    assert_eq!(stop.output["active_sound_decoded_bytes"], 0);
    assert_eq!(rt.ctx.sounds.active_decoded_bytes(), 0);

    // Evicted & unarchived Pack falls back cleanly without crashing or regenerating automatically.
    let unarchived = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "alien", "qualifier": "underwater" }),
        )
        .await;
    assert!(unarchived.ok);
    assert_eq!(unarchived.output["status"], "cache_miss");
    assert_eq!(unarchived.output["rehydrate_unavailable"], true);
    assert_eq!(unarchived.output["evicted_from_local_cache"], true);
}

#[tokio::test]
async fn lru_eviction_and_archive_rehydration_via_sounds_play() {
    let dir = tempdir().unwrap();
    let archive_dir = dir.path().join("archive");
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("state"));
    cfg.archive_dir = Some(archive_dir);
    cfg.pack_budget = PackBudget {
        staging_cap_bytes: STAGING_CAP_BYTES,
        installed_cap_bytes: 115_000,
        pinned_reserve_bytes: 38_000,
    };
    cfg.visual_provider = Some(Arc::new(FixtureVisualProvider::default()));
    cfg.audio_provider = Some(Arc::new(CompactOggProvider));
    let rt = QuackRuntime::new(cfg).unwrap();

    // Install 1 pinned pack (`owl`) + 4 unpinned packs -> forces LRU eviction of `frog` locally,
    // while keeping `frog` in SQLite FTS5 (`local_path = NULL`) AND synced in `archive_dir`.
    for (subj, pinned) in [
        ("owl", true),
        ("frog", false),
        ("whale", false),
        ("wolf", false),
        ("alien", false),
    ] {
        let r = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "sounds.create",
                json!({ "subject": subj, "pinned": pinned, "wait": true }),
            )
            .await;
        assert!(r.ok, "{:?}", r.output);
        assert_eq!(r.output["job"]["state"], "installed", "{:?}", r.output);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    // Confirm `owl` (pinned) is still cached locally, while `frog` was evicted locally yet found by FTS5.
    let owl = rt.ctx.pack_index.get("owl").unwrap().unwrap();
    assert!(owl.local_path.is_some());
    let frog = rt.ctx.pack_index.get("frog").unwrap().unwrap();
    assert!(frog.local_path.is_none(), "frog should be LRU-evicted from hot cache");
    assert!(frog.archive_uri.is_some(), "frog should have archive_uri");

    // Calling `sounds.play("frog")` (or Hebrew `"צפרדע"`) re-hydrates atomically from archive
    // WITHOUT regenerating!
    let play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "צפרדע" }),
        )
        .await;
    assert!(play.ok, "{:?}", play.output);
    assert_eq!(play.output["status"], "playing");
    assert_eq!(play.output["rehydrated"], true);
    assert_eq!(play.output["regenerated"], false);
    assert_eq!(play.output["presentation"]["pack_id"], "frog");
    assert!(rt.ctx.pack_index.get("frog").unwrap().unwrap().local_path.is_some());
}

#[tokio::test]
async fn pack_install_generates_320x200_thumb_orders_pinned_first_and_pin_protects_from_lru() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("state"));
    cfg.pack_budget = PackBudget {
        staging_cap_bytes: STAGING_CAP_BYTES,
        installed_cap_bytes: 115_000,
        pinned_reserve_bytes: 38_000,
    };
    cfg.visual_provider = Some(Arc::new(FixtureVisualProvider::default()));
    cfg.audio_provider = Some(Arc::new(CompactOggProvider));
    let rt = QuackRuntime::new(cfg).unwrap();

    // 1. Install `frog` unpinned and verify 320x200 `thumb.jpg` (< 40 KB) + budget accounting.
    let c1 = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.create",
            json!({ "subject": "frog", "pinned": false, "wait": true }),
        )
        .await;
    assert!(c1.ok, "{:?}", c1.output);
    assert_eq!(c1.output["job"]["state"], "installed");

    let frog_rec = rt.ctx.pack_index.get("frog").unwrap().unwrap();
    let thumb_path = std::path::PathBuf::from(frog_rec.thumb_path.as_deref().unwrap());
    assert!(thumb_path.is_file(), "thumb.jpg must exist at {}", thumb_path.display());
    let thumb_bytes = std::fs::read(&thumb_path).unwrap();
    assert!(
        thumb_bytes.len() < 40_000,
        "thumb.jpg must be < 40 KB, got {} B",
        thumb_bytes.len()
    );
    let thumb_img = image::load_from_memory(&thumb_bytes).unwrap();
    assert_eq!((thumb_img.width(), thumb_img.height()), (320, 200));

    // Verify single-source-of-truth `pack.toml` records thumb + thumb_sha256 (no duplicate manifest.json).
    let pack_dir = rt.ctx.sounds_pipeline.installed_dir().join("frog");
    assert!(
        !pack_dir.join("manifest.json").exists(),
        "new packs must use pack.toml as single source of truth"
    );
    let toml_raw = std::fs::read_to_string(pack_dir.join("pack.toml")).unwrap();
    let parsed: quack_agent::state::SoundPackTomlManifest = toml::from_str(&toml_raw).unwrap();
    assert_eq!(parsed.thumb.as_deref(), Some("thumb.jpg"));
    assert_eq!(parsed.thumb_sha256.as_deref().unwrap().len(), 64);

    // 2. Pin `frog` via `sounds.pin` so it becomes a favorite protected from LRU eviction!
    let pin = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "sounds.pin",
            json!({ "canonical_id": "frog", "pinned": true }),
        )
        .await;
    assert!(pin.ok, "{:?}", pin.output);
    assert_eq!(pin.output["pinned"], true);

    // 3. Install 3 more unpinned packs -> forces LRU eviction of oldest UNPINNED (`whale`),
    //    while newly-pinned `frog` is PROTECTED!
    for subj in ["whale", "wolf", "alien"] {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let r = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "sounds.create",
                json!({ "subject": subj, "pinned": false, "wait": true }),
            )
            .await;
        assert!(r.ok, "{:?}", r.output);
        assert_eq!(r.output["job"]["state"], "installed", "{:?}", r.output);
    }

    let frog_after = rt.ctx.pack_index.get("frog").unwrap().unwrap();
    assert!(frog_after.pinned, "frog must remain pinned");
    assert!(frog_after.local_path.is_some(), "pinned frog must be protected from LRU eviction");
    let whale_after = rt.ctx.pack_index.get("whale").unwrap().unwrap();
    assert!(whale_after.local_path.is_none(), "oldest unpinned whale should be evicted");

    // 4. Verify `list_library` / `sounds.search` with empty and wildcard "*" queries order
    //    pinned favorites FIRST (`pinned DESC`), then most recently played (`last_played_at DESC`)!
    rt.ctx.pack_index.mark_played("alien", 9_999_999_999).unwrap();
    rt.ctx.pack_index.mark_played("wolf", 5_000_000_000).unwrap();

    for query in ["", "*"] {
        let lib = rt
            .invoke(
                CallerPrincipal::TouchUi,
                "sounds.search",
                json!({ "query": query, "limit": 50 }),
            )
            .await;
        assert!(lib.ok, "{:?}", lib.output);
        let items = lib.output["matches"].as_array().unwrap();
        // All pinned items must come strictly before all unpinned items.
        let mut seen_unpinned = false;
        let mut unpinned_ids = Vec::new();
        for item in items {
            let pinned = item["pinned"].as_bool().unwrap();
            if pinned {
                assert!(
                    !seen_unpinned,
                    "pinned item '{}' appeared after unpinned item in library (query={query:?})",
                    item["canonical_id"]
                );
            } else {
                seen_unpinned = true;
                unpinned_ids.push(item["canonical_id"].as_str().unwrap().to_string());
            }
        }
        // Among unpinned items, `alien` (most recently played) must precede `wolf`.
        let alien_pos = unpinned_ids.iter().position(|id| id == "alien").unwrap();
        let wolf_pos = unpinned_ids.iter().position(|id| id == "wolf").unwrap();
        assert!(
            alien_pos < wolf_pos,
            "expected recently-played alien before wolf, got {unpinned_ids:?}"
        );
    }
}

#[tokio::test]
async fn discovers_five_character_kits_with_props() {
    let dir = tempdir().unwrap();
    let chars = dir.path().join("characters");
    character_fixtures::install(&chars);
    let mut config = QuackRuntimeConfig::new(dir.path());
    config.characters_dir = Some(chars);
    let rt = QuackRuntime::new(config).unwrap();
    let list = rt
        .invoke(CallerPrincipal::MaintainerCli, "character.list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    let chars = list.output["characters"].as_array().unwrap();
    let ids: Vec<&str> = chars.iter().map(|c| c["id"].as_str().unwrap()).collect();
    for expected in ["alfred", "alex", "kid", "pup", "sam"] {
        assert!(
            ids.contains(&expected),
            "expected character kit '{expected}' in {ids:?}"
        );
        let item = chars
            .iter()
            .find(|c| c["id"].as_str() == Some(expected))
            .unwrap();
        assert_eq!(item["enabled"], true, "{expected} should be enabled by default");
        assert!(
            item["poses_count"].as_u64().unwrap() >= 8,
            "{expected} expected >= 8 poses (retired floating props removed), got {}",
            item["poses_count"]
        );
    }
}

#[tokio::test]
async fn character_set_enabled_rotation_undo_cli_and_mcp() {
    let dir = tempdir().unwrap();
    let chars = dir.path().join("characters");
    character_fixtures::install(&chars);
    let mut config = QuackRuntimeConfig::new(dir.path());
    config.characters_dir = Some(chars);
    let rt = QuackRuntime::new(config).unwrap();

    // 1. Disable an inactive character via the legacy wire alias `character_set_enabled`!
    let dis_kid = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character_set_enabled",
            json!({ "id": "kid", "enabled": false }),
        )
        .await;
    assert!(dis_kid.ok, "{:?}", dis_kid.output);
    assert_eq!(dis_kid.tool, "character.set_enabled");
    assert_eq!(dis_kid.output["enabled"], false);
    let enabled_list: Vec<&str> = dis_kid.output["enabled_characters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!enabled_list.contains(&"kid"));
    assert!(enabled_list.contains(&"alfred"));
    assert!(enabled_list.contains(&"alex"));

    // 2. settings.undo restores `kid` to enabled cleanly.
    let undo = rt
        .invoke(CallerPrincipal::MaintainerCli, "settings.undo", json!({}))
        .await;
    assert!(undo.ok);
    assert!(!rt.ctx.settings.get().disabled_characters.contains("kid"));

    // 3. Activate `alex` visible, then disable `alex` -> automatically switches to next enabled character!
    let act_alex = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.set",
            json!({ "id": "alex", "visible": true }),
        )
        .await;
    assert!(act_alex.ok);
    let dis_alex = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.set_enabled",
            json!({ "id": "alex", "enabled": false }),
        )
        .await;
    assert!(dis_alex.ok, "{:?}", dis_alex.output);
    assert_ne!(dis_alex.output["active_character_id"], "alex");
    assert_eq!(dis_alex.output["visible"], true);

    // 4. Disable all remaining characters -> cleanly hides character and evicts RAM.
    for id in ["alfred", "kid", "pup", "sam"] {
        let r = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "character.set_enabled",
                json!({ "id": id, "enabled": false }),
            )
            .await;
        assert!(r.ok, "{:?}", r.output);
    }
    assert_eq!(rt.ctx.settings.get().character_visible, false);
    assert_eq!(rt.ctx.characters.loaded_ram_bytes(), 0);

    // 5. Maintainer MCP exposes `character.set_enabled` and `character.create` and executes `character.set_enabled`.
    let mcp_list = handle_message(
        &rt,
        CallerPrincipal::MaintainerCli,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await
    .unwrap();
    let names: Vec<&str> = mcp_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"character.set_enabled"));
    assert!(names.contains(&"character.create"));

    let mcp_call = handle_message(
        &rt,
        CallerPrincipal::MaintainerCli,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "character.set_enabled",
                "arguments": { "id": "sam", "enabled": true }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_call["result"]["isError"], false, "{mcp_call}");
    assert_eq!(mcp_call["result"]["structuredContent"]["enabled"], true);
}

struct BadKitProvider;
#[async_trait::async_trait]
impl CharacterKitProvider for BadKitProvider {
    async fn generate_kit(
        &self,
        req: &CharacterKitRequest,
    ) -> Result<GeneratedCharacterKit, String> {
        let mut poses = std::collections::BTreeMap::new();
        // Mismatched dimensions between idle (128x128) and speaking (64x64)!
        poses.insert("idle".into(), encode_solid_png(128, 128, [3, 5, 13])?);
        poses.insert("listening".into(), encode_solid_png(128, 128, [3, 5, 13])?);
        poses.insert("thinking".into(), encode_solid_png(128, 128, [3, 5, 13])?);
        poses.insert("speaking".into(), encode_solid_png(64, 64, [3, 5, 13])?);
        poses.insert("error".into(), encode_solid_png(128, 128, [3, 5, 13])?);
        Ok(GeneratedCharacterKit {
            character_toml: format!(
                "format = 1\nid = \"{}\"\nname = \"{}\"\ncrop = [0,0,128,128]\nmouth = [10,10,20,20]\n[colors]\nbackground = \"#03050d\"\n",
                req.id, req.name
            ),
            poses,
        })
    }
}

#[tokio::test]
async fn character_create_hot_add_coalesce_malformed_rejection_and_turn_fencing() {
    // 1. Malformed kit rejected in staging without touching installed kits.
    let dir1 = tempdir().unwrap();
    let chars1 = dir1.path().join("characters");
    std::fs::create_dir_all(chars1.join("alfred/poses")).unwrap();
    std::fs::write(
        chars1.join("alfred/character.toml"),
        "format = 1\nid = \"alfred\"\nname = \"Alfred\"\n[colors]\nbackground = \"#03050d\"\n",
    )
    .unwrap();
    std::fs::write(
        chars1.join("alfred/poses/idle.png"),
        encode_solid_png(64, 64, [3, 5, 13]).unwrap(),
    )
    .unwrap();

    let mut cfg_bad = QuackRuntimeConfig::new(dir1.path().join("state"));
    cfg_bad.characters_dir = Some(chars1.clone());
    cfg_bad.character_provider = Some(Arc::new(BadKitProvider));
    let rt_bad = QuackRuntime::new(cfg_bad).unwrap();
    let bad = rt_bad
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character_create",
            json!({ "name": "BadBot", "wait": true }),
        )
        .await;
    assert!(bad.ok);
    assert_eq!(bad.output["job"]["state"], "failed");
    assert!(bad.output["job"]["error"].as_str().unwrap().contains("dimension mismatch"));
    assert!(!chars1.join("badbot").exists());
    // Existing Alfred kit remains intact.
    assert!(rt_bad.ctx.characters.get("alfred").is_some());

    // 2. Valid fixture kit: hot-adds with zero restart, selectable immediately via character.set,
    //    and coalesces duplicate pending jobs + fences Ready prompt on turn change.
    let dir2 = tempdir().unwrap();
    let chars2 = dir2.path().join("characters");
    let mut cfg_ok = QuackRuntimeConfig::new(dir2.path().join("state"));
    cfg_ok.characters_dir = Some(chars2);
    cfg_ok.character_provider = Some(Arc::new(FixtureCharacterKitProvider {
        pose_size: 128,
        include_props: true,
        delay: std::time::Duration::from_millis(80),
    }));
    let rt_ok = QuackRuntime::new(cfg_ok).unwrap();
    let _t1 = rt_ok.ctx.sessions.begin_turn();
    let _p1 = rt_ok.ctx.sessions.begin_presentation();

    // Enqueue twice -> second call coalesces to the exact same job_id!
    let j1 = rt_ok
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.create",
            json!({ "name": "Milo", "background": "#000000" }),
        )
        .await;
    let j2 = rt_ok
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.create",
            json!({ "name": "Milo", "id": "milo" }),
        )
        .await;
    assert!(j1.ok && j2.ok);
    assert_eq!(j1.output["coalesced"], false);
    assert_eq!(j2.output["coalesced"], true);
    assert_eq!(j1.output["job"]["job_id"], j2.output["job"]["job_id"]);

    // Advance turn while pending -> Ready notification MUST be fenced!
    let _t2 = rt_ok.ctx.sessions.begin_turn();
    let jid = j1.output["job"]["job_id"].as_str().unwrap().to_string();
    let mut rec = rt_ok.ctx.character_pipeline.job_status(&jid).unwrap();
    for _ in 0..300 {
        rec = rt_ok.ctx.character_pipeline.job_status(&jid).unwrap();
        if !matches!(rec.state, CreateJobState::Pending) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(matches!(rec.state, CreateJobState::Installed), "{rec:?}");
    assert_eq!(
        rec.ready_decision,
        Some(ReadyPromptDecision::BackgroundInstalledFenced)
    );

    // Immediately visible in `character.list` and selectable via `character.set` with ZERO restart!
    let list = rt_ok
        .invoke(CallerPrincipal::MaintainerCli, "character.list", json!({}))
        .await;
    let milo = list.output["characters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some("milo"))
        .expect("milo hot-added into character.list");
    assert_eq!(milo["background"], "#000000");
    assert!(milo["thumb_path"].as_str().is_some());

    let sel = rt_ok
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.set",
            json!({ "id": "milo", "visible": true }),
        )
        .await;
    assert!(sel.ok, "{:?}", sel.output);
    assert_eq!(sel.output["id"], "milo");
    assert_eq!(sel.output["effective_stage_background"], "#000000");
}

#[tokio::test]
async fn unified_jobs_list_and_cancel_across_pipelines_voice_mcp_and_cli() {
    let dir = tempdir().unwrap();
    let chars_dir = dir.path().join("characters");
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("state"));
    cfg.characters_dir = Some(chars_dir.clone());
    cfg.visual_provider = Some(Arc::new(FixtureVisualProvider::default()));
    cfg.audio_provider = Some(Arc::new(CompactOggProvider));
    cfg.character_provider = Some(Arc::new(FixtureCharacterKitProvider {
        pose_size: 128,
        include_props: true,
        delay: std::time::Duration::from_millis(120),
    }));
    let rt = QuackRuntime::new(cfg).unwrap();

    // 1. Run `sounds.create` and `character.create` to completion; both populate unified `jobs.list`.
    let sound_create = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.create",
            json!({ "subject": "duck", "qualifier": "in a cave", "wait": true }),
        )
        .await;
    assert!(sound_create.ok, "{:?}", sound_create.output);
    let sound_job_id = sound_create.output["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let char_create = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.create",
            json!({ "name": "Grandma", "wait": true }),
        )
        .await;
    assert!(char_create.ok, "{:?}", char_create.output);
    let char_job_id = char_create.output["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Verify `jobs.list` via FamilyVoice wire alias (`jobs_list`), TouchUi (`jobs.list`), and MCP.
    let voice_list = rt
        .invoke(CallerPrincipal::FamilyVoice, "jobs_list", json!({}))
        .await;
    assert!(voice_list.ok, "{:?}", voice_list.output);
    assert_eq!(voice_list.tool, "jobs.list");
    assert_eq!(voice_list.output["active_count"], 0);
    assert_eq!(voice_list.output["ready_count"], 1);
    let jobs = voice_list.output["jobs"].as_array().unwrap();
    let sj = jobs
        .iter()
        .find(|j| j["job_id"].as_str() == Some(sound_job_id.as_str()))
        .expect("sounds.create job present in jobs.list");
    assert_eq!(sj["kind"], "sounds.create");
    assert_eq!(sj["label"], "Creating \"Duck in a cave\"");
    assert_eq!(sj["status"], "ready");
    assert_eq!(sj["stage"], "Ready");
    assert_eq!(sj["progress"], 1.0);
    assert_eq!(sj["result_ref"], "duck-in-a-cave");

    assert!(jobs.iter().all(|j| j["job_id"] != char_job_id.as_str()));
    let backstage = rt.invoke(CallerPrincipal::MaintainerCli, "jobs.list", json!({})).await;
    let cj = backstage.output["jobs"].as_array().unwrap()
        .iter()
        .find(|j| j["job_id"].as_str() == Some(char_job_id.as_str()))
        .expect("character.create job present in jobs.list");
    assert_eq!(cj["kind"], "character.create");
    assert_eq!(cj["label"], "Creating \"Grandma\"");
    assert_eq!(cj["status"], "ready");
    assert_eq!(cj["stage"], "Ready");
    assert_eq!(cj["progress"], 1.0);
    assert_eq!(cj["result_ref"], "grandma");

    // Verify prompt_preview, device.status, and device.snapshot include unified job summary.
    let prompt = rt.prompt_preview(None);
    assert!(prompt.contains("background_jobs:"), "{prompt}");
    assert!(!prompt.contains("Grandma"));

    let status = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert_eq!(status.output["active_jobs_count"], 0);
    assert_eq!(status.output["ready_jobs_count"], 1);

    let snap = rt
        .invoke(CallerPrincipal::MaintainerCli, "device.snapshot", json!({}))
        .await;
    assert_eq!(snap.output["ready_jobs_count"], 2);
    assert_eq!(snap.output["jobs"].as_array().unwrap().len(), 2);

    // 2. Refuses cancelling an already-terminal job cleanly.
    let bad_cancel = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "jobs.cancel",
            json!({ "job_id": char_job_id }),
        )
        .await;
    assert!(!bad_cancel.ok);
    assert!(bad_cancel.output["error"].as_str().unwrap().contains("terminal"));

    // 3. Enqueue a slow `character.create` job and cancel it while active via `jobs.cancel` (voice alias `jobs_cancel`).
    let pending = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "character.create",
            json!({ "name": "CancelMe", "wait": false }),
        )
        .await;
    assert!(pending.ok, "{:?}", pending.output);
    let cancel_id = pending.output["job"]["job_id"].as_str().unwrap().to_string();

    // Confirm it appears first (active-first ordering) in `jobs.list`.
    let active_list = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "jobs.list",
            json!({ "status": "running", "kind": "character.create" }),
        )
        .await;
    assert!(active_list.ok, "{:?}", active_list.output);
    let all_list = rt
        .invoke(CallerPrincipal::MaintainerCli, "jobs.list", json!({}))
        .await;
    assert_eq!(all_list.output["active_count"], 1);
    assert_eq!(all_list.output["jobs"][0]["job_id"], cancel_id);

    // Cancel via the legacy wire alias `jobs_cancel`.
    let denied = rt.invoke(CallerPrincipal::FamilyVoice, "jobs_cancel", json!({"job_id": cancel_id})).await;
    assert!(!denied.ok);
    let cancelled = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "jobs_cancel",
            json!({ "job_id": cancel_id }),
        )
        .await;
    assert!(cancelled.ok, "{:?}", cancelled.output);
    assert_eq!(cancelled.tool, "jobs.cancel");
    assert_eq!(cancelled.output["cancelled"], true);
    assert_eq!(cancelled.output["job"]["status"], "cancelled");
    assert_eq!(cancelled.output["job"]["stage"], "Cancelled");

    // Wait for background task to finish unwinding; verify CancelMe was NOT installed
    // and existing installed Packs (`duck-in-a-cave`, `grandma`) remain completely intact!
    tokio::time::sleep(std::time::Duration::from_millis(180)).await;
    assert!(
        !chars_dir.join("cancelme").exists(),
        "cancelled character must not be installed"
    );
    assert!(chars_dir.join("grandma/character.toml").is_file());
    assert!(rt.ctx.pack_index.get("duck-in-a-cave").unwrap().is_some());

    // 4. Verify `agent.turn` routes both progress inquiry and cancel command cleanly.
    let turn_list = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "agent.turn",
            json!({ "text": "How's the new character coming along?" }),
        )
        .await;
    assert!(turn_list.ok, "{:?}", turn_list.output);
    assert_eq!(turn_list.output["tool_calls"][0]["name"], "jobs.list");

    // 5. Verify scoped inbound MCP exposes `jobs.list` and `jobs.cancel` and executes `jobs.list`.
    rt.ctx
        .set_mcp_scope(quack_agent::McpClientScope::with_domains(["jobs"]));
    let mcp_list = handle_message(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list" }),
    )
    .await
    .unwrap();
    let mcp_names: Vec<&str> = mcp_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(mcp_names.contains(&"jobs.list"));
    assert!(mcp_names.contains(&"jobs.cancel"));

    let mcp_call = handle_message(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "jobs.list",
                "arguments": { "kind": "sounds.create" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_call["result"]["isError"], false, "{mcp_call}");
    let mcp_jobs = mcp_call["result"]["structuredContent"]["jobs"]
        .as_array()
        .unwrap();
    assert_eq!(mcp_jobs.len(), 1);
    assert_eq!(mcp_jobs[0]["result_ref"], "duck-in-a-cave");
}

/// Tiny HTTP/1.1 test helper on a local `tokio::net::TcpListener` (zero extra deps).
async fn spawn_mock_http_server<F>(handler: F) -> String
where
    F: Fn(String, String, String, String) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let h = handler.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                let Some(end) = header_end else {
                    return;
                };
                let hdr_str = String::from_utf8_lossy(&buf[..end]).to_string();
                let body_str = String::from_utf8_lossy(&buf[end..]).to_string();
                let first_line = hdr_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let (status, content_type, resp_body) = h(method, path, hdr_str, body_str);
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_home_assistant_rest_adapter_end_to_end_with_mock_server() {
    use quack_agent::home_ha::HttpHomeAssistantAdapter;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let entities = Arc::new(Mutex::new(HashMap::from([
        (
            "light.kitchen".to_string(),
            json!({
                "entity_id": "light.kitchen",
                "state": "on",
                "attributes": { "friendly_name": "Kitchen\u{200B} Light\u{202E}", "device_class": "" }
            }),
        ),
        (
            "light.hidden_bedroom".to_string(),
            json!({
                "entity_id": "light.hidden_bedroom",
                "state": "off",
                "attributes": { "friendly_name": "Hidden Bedroom", "device_class": "" }
            }),
        ),
        (
            "cover.living_room_shutter".to_string(),
            json!({
                "entity_id": "cover.living_room_shutter",
                "state": "open",
                "attributes": { "friendly_name": "Living Room Shutter", "device_class": "shutter" }
            }),
        ),
        (
            "lock.front_door".to_string(),
            json!({
                "entity_id": "lock.front_door",
                "state": "locked",
                "attributes": { "friendly_name": "Front Door Lock", "device_class": "" }
            }),
        ),
        (
            "alarm_control_panel.home".to_string(),
            json!({
                "entity_id": "alarm_control_panel.home",
                "state": "armed_home",
                "attributes": { "friendly_name": "Home Alarm", "device_class": "" }
            }),
        ),
        (
            "scene.movie_night".to_string(),
            json!({
                "entity_id": "scene.movie_night",
                "state": "ready",
                "attributes": { "friendly_name": "Movie Night", "device_class": "" }
            }),
        ),
    ])));
    let state_reads = Arc::new(AtomicUsize::new(0));
    let ent_clone = entities.clone();
    let reads_clone = state_reads.clone();

    let base_url = spawn_mock_http_server(move |method, path, headers, body| {
        if !headers.contains("Bearer test-ha-tok")
            && !headers.contains("bearer test-ha-tok")
        {
            return (401, "application/json".into(), b"{\"error\":\"unauthorized\"}".to_vec());
        }
        if method == "GET" && path == "/api/states" {
            let list: Vec<Value> = ent_clone.lock().unwrap().values().cloned().collect();
            return (200, "application/json".into(), serde_json::to_vec(&list).unwrap());
        }
        if method == "GET"
            && let Some(eid) = path.strip_prefix("/api/states/")
        {
            reads_clone.fetch_add(1, Ordering::SeqCst);
            return match ent_clone.lock().unwrap().get(eid) {
                Some(v) => (200, "application/json".into(), serde_json::to_vec(v).unwrap()),
                None => (404, "application/json".into(), b"{}".to_vec()),
            };
        }
        if method == "POST"
            && let Some(svc) = path.strip_prefix("/api/services/")
        {
            let parsed: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
            let eid = parsed["entity_id"].as_str().unwrap_or("");
            let mut map = ent_clone.lock().unwrap();
            if let Some(ent) = map.get_mut(eid) {
                let next_state = match svc {
                    "light/turn_off" => "off",
                    "light/turn_on" => "on",
                    "cover/close_cover" => "closed",
                    "cover/open_cover" => "open",
                    "scene/turn_on" => "2026-11-25T20:00:00Z",
                    _ => "updated",
                };
                ent["state"] = json!(next_state);
                return (200, "application/json".into(), b"[]".to_vec());
            }
            return (404, "application/json".into(), b"{}".to_vec());
        }
        (404, "application/json".into(), b"{}".to_vec())
    })
    .await;

    let adapter =
        HttpHomeAssistantAdapter::new(&base_url, "test-ha-tok", None).unwrap();

    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("with_ha"));
    cfg.home_adapter = Some(Arc::new(adapter));
    cfg.safety.allowed_ha_entities = [
        "light.kitchen",
        "cover.living_room_shutter",
        "lock.front_door",
        "alarm_control_panel.home",
        "scene.movie_night",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let rt = QuackRuntime::new(cfg).unwrap();

    // 1. home.list returns only allowlisted entities & strips invisible Unicode chars!
    let list = rt
        .invoke(CallerPrincipal::FamilyVoice, "home.list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    let list_ents = list.output["entities"].as_array().unwrap();
    assert!(!list_ents.iter().any(|e| e["entity_id"] == "light.hidden_bedroom"));
    let kitchen = list_ents
        .iter()
        .find(|e| e["entity_id"] == "light.kitchen")
        .unwrap();
    assert_eq!(kitchen["friendly_name"], "Kitchen Light");

    // 2. home.get fetches observed state.
    let get = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.get",
            json!({ "entity_id": "light.kitchen" }),
        )
        .await;
    assert!(get.ok, "{:?}", get.output);
    assert_eq!(get.output["entity"]["state"], "on");

    // 3. home.set mutates via POST /api/services/light/turn_off AND reads back observed state!
    let before_reads = state_reads.load(Ordering::SeqCst);
    let set = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "light.kitchen", "action": "off" }),
        )
        .await;
    assert!(set.ok, "{:?}", set.output);
    assert_eq!(set.output["observed"]["state"], "off");
    assert!(
        state_reads.load(Ordering::SeqCst) > before_reads,
        "home.set must perform observed-state GET readback"
    );

    // 4. home.scene activates scene and reads back observed state.
    let before_scene_reads = state_reads.load(Ordering::SeqCst);
    let scene = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.scene",
            json!({ "scene_id": "scene.movie_night" }),
        )
        .await;
    assert!(scene.ok, "{:?}", scene.output);
    assert_eq!(scene.output["observed"]["state"], "2026-11-25T20:00:00Z");
    assert!(state_reads.load(Ordering::SeqCst) > before_scene_reads);

    // 5. Never-by-voice lock and alarm are denied even when allowlisted.
    for blocked in ["lock.front_door", "alarm_control_panel.home"] {
        let denied = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": blocked, "action": "off", "confirmed": true }),
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.output["code"], "quack.policy.never_domain");
    }

    // 6. Confirm-required shutter asks for confirmation first, then closes on confirmed=true.
    let ask = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "close" }),
        )
        .await;
    assert!(ask.ok);
    assert_eq!(ask.output["status"], "confirmation_required");

    let confirmed = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "close", "confirmed": true }),
        )
        .await;
    assert!(confirmed.ok, "{:?}", confirmed.output);
    assert_eq!(confirmed.output["observed"]["state"], "closed");

    // 7. Clean no-HA boot when unconfigured: zero home.* tools and no `home` app.
    let rt_no_ha = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("no_ha"))).unwrap();
    assert!(!rt_no_ha.home_configured());
    assert!(
        !rt_no_ha
            .list_tools(CallerPrincipal::MaintainerCli)
            .iter()
            .any(|t| t.name().starts_with("home."))
    );
}

#[tokio::test]
async fn youtube_invidious_device_flow_and_single_mixer_with_mock_server() {
    use quack_agent::youtube::{
        HttpInvidiousProvider, YouTubeDeviceFlowConfig, YouTubeLinkState, YouTubeService,
        YouTubeStatus, YouTubeViewerBackend,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let poll_count = Arc::new(AtomicUsize::new(0));
    let polls = poll_count.clone();

    let base_url = spawn_mock_http_server(move |method, path, _headers, body| {
        if method == "GET" && path.starts_with("/api/v1/search") {
            let items = json!([
                {
                    "videoId": "inv12345678",
                    "title": "Relaxing Kitchen Guitar",
                    "author": "Acoustic Kitchen",
                    "lengthSeconds": 420,
                    "videoThumbnails": [
                        { "url": "https://img.example/small.jpg", "width": 120, "height": 90 },
                        { "url": "https://img.example/hd16x9.jpg", "width": 1280, "height": 720 }
                    ]
                }
            ]);
            return (200, "application/json".into(), serde_json::to_vec(&items).unwrap());
        }
        if method == "POST" && path == "/device/code" {
            assert!(
                !body.to_ascii_lowercase().contains("calendar"),
                "device_code request must NEVER request calendar scopes: {body}"
            );
            let resp = json!({
                "device_code": "dev-code-xyz",
                "user_code": "ABCD-EFGH",
                "verification_url": "https://www.google.com/device",
                "expires_in": 1800,
                "interval": 5
            });
            return (200, "application/json".into(), serde_json::to_vec(&resp).unwrap());
        }
        if method == "POST" && path == "/token" {
            let n = polls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    400,
                    "application/json".into(),
                    b"{\"error\":\"authorization_pending\"}".to_vec(),
                );
            }
            let resp = json!({
                "access_token": "mock-yt-access-token",
                "token_type": "Bearer",
                "account_label": "Family Kitchen TV"
            });
            return (200, "application/json".into(), serde_json::to_vec(&resp).unwrap());
        }
        (404, "application/json".into(), b"{}".to_vec())
    })
    .await;

    let provider = Arc::new(HttpInvidiousProvider::new(&base_url, None).unwrap());
    let mut flow = YouTubeDeviceFlowConfig::google_default("quack-tv-client", None);
    flow.device_code_url = format!("{base_url}/device/code");
    flow.token_url = format!("{base_url}/token");
    let yt_svc = Arc::new(
        YouTubeService::with_backend(provider, YouTubeViewerBackend::WpeTv, Some(flow)).unwrap(),
    );

    // 1. Device Flow TV-code sign-in state machine: Unlinked -> PendingCode -> Linked.
    assert_eq!(yt_svc.link_state(), YouTubeLinkState::Unlinked);
    let pending = yt_svc.start_device_link().await.unwrap();
    match pending {
        YouTubeLinkState::PendingCode {
            ref user_code,
            ref verification_url,
            ..
        } => {
            assert_eq!(user_code, "ABCD-EFGH");
            assert_eq!(verification_url, "https://www.google.com/device");
        }
        other => panic!("expected PendingCode, got {other:?}"),
    }
    let still_pending = yt_svc.poll_device_link().await.unwrap();
    assert!(matches!(still_pending, YouTubeLinkState::PendingCode { .. }));
    let linked = yt_svc.poll_device_link().await.unwrap();
    assert_eq!(
        linked,
        YouTubeLinkState::Linked {
            account_label: "Family Kitchen TV".into()
        }
    );

    // 2. Wire into QuackRuntime and test youtube.search, youtube.play, youtube.control, and single-mixer!
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.youtube_service = Some(yt_svc);
    let rt = QuackRuntime::new(cfg).unwrap();

    // Start a Sound Pack first so we verify single-mixer handoff when YouTube starts.
    let s1 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck" }),
        )
        .await;
    assert!(s1.ok);
    assert!(rt.ctx.sounds.active_decoded_bytes() > 0);

    // Search via the legacy wire alias `youtube_search` -> selects 16:9 thumbnail.
    let search = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube_search",
            json!({ "query": "guitar", "limit": 5 }),
        )
        .await;
    assert!(search.ok, "{:?}", search.output);
    assert_eq!(search.output["results"][0]["video_id"], "inv12345678");
    assert_eq!(
        search.output["results"][0]["thumb_url"],
        "https://img.example/hd16x9.jpg"
    );

    // Play YouTube video -> stops active Sound Pack cleanly and prepares native GStreamer player.
    let play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube_play",
            json!({ "video_id": "inv12345678" }),
        )
        .await;
    assert!(play.ok, "{:?}", play.output);
    assert_eq!(play.output["stopped_sound"], true);
    assert_eq!(rt.ctx.sounds.active_decoded_bytes(), 0);
    assert_eq!(play.output["playback"]["status"], "playing");
    assert_eq!(play.output["playback"]["viewer_backend"], "native_gstreamer");
    assert_eq!(
        play.output["playback"]["viewer_url"],
        "https://www.youtube.com/tv?v=inv12345678"
    );

    // Pause, seek, resume via `youtube.control`.
    let seek = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "youtube.control",
            json!({ "action": "seek", "position_secs": 95 }),
        )
        .await;
    assert!(seek.ok);
    assert_eq!(seek.output["playback"]["position_secs"], 95);

    let pause = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube_control",
            json!({ "action": "pause" }),
        )
        .await;
    assert!(pause.ok);
    assert_eq!(pause.output["playback"]["status"], "paused");

    // `media.stop` stops active YouTube playback too!
    let stop = rt
        .invoke(CallerPrincipal::TouchUi, "media.stop", json!({}))
        .await;
    assert!(stop.ok);
    assert_eq!(stop.output["stopped_youtube"], true);
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
}

#[tokio::test]
async fn calendar_ical_http_feed_next_event_and_hidden_when_unlinked() {
    use quack_agent::calendar_ical::CalendarService;

    // 1. Unlinked calendar: cleanly omitted from device.status, device.snapshot, and prompt!
    let dir = tempdir().unwrap();
    let rt_unlinked =
        QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("unlinked"))).unwrap();
    let st0 = rt_unlinked
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert!(st0.output.get("calendar_next").is_none());
    let prompt0 = rt_unlinked.prompt_preview(None);
    assert!(!prompt0.contains("calendar_next:"));
    let cal0 = rt_unlinked
        .invoke(CallerPrincipal::FamilyVoice, "calendar.next", json!({}))
        .await;
    assert!(cal0.ok);
    assert_eq!(cal0.output["linked"], false);
    assert!(cal0.output["event"].is_null());

    // 2. Linked private `.ics` feed hosted on local mock HTTP server.
    let future_ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VEVENT\r\n",
        "SUMMARY:Old Past Event\r\n",
        "DTSTART:20200101T090000Z\r\n",
        "DTEND:20200101T100000Z\r\n",
        "END:VEVENT\r\n",
        "BEGIN:VEVENT\r\n",
        "SUMMARY:Kids Soccer Practice at\r\n",
        "  Central Park\r\n",
        "DTSTART:20991215T160000Z\r\n",
        "DTEND:20991215T173000Z\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n"
    );
    let ics_bytes = future_ics.as_bytes().to_vec();
    let base_url = spawn_mock_http_server(move |_method, _path, _headers, _body| {
        (200, "text/calendar; charset=utf-8".into(), ics_bytes.clone())
    })
    .await;

    let cal_svc =
        Arc::new(CalendarService::from_feed_url(format!("{base_url}/private.ics"), None).unwrap());
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("linked"));
    cfg.calendar_service = Some(cal_svc);
    let rt_linked = QuackRuntime::new(cfg).unwrap();

    let cal1 = rt_linked
        .invoke(CallerPrincipal::FamilyVoice, "calendar_next", json!({}))
        .await;
    assert!(cal1.ok, "{:?}", cal1.output);
    assert_eq!(cal1.output["linked"], true);
    assert_eq!(
        cal1.output["event"]["title"],
        "Kids Soccer Practice at Central Park"
    );
    assert_eq!(cal1.output["event"]["all_day"], false);

    // After refresh, device.status, device.snapshot, and prompt_preview surface `calendar_next`!
    let st1 = rt_linked
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert_eq!(
        st1.output["calendar_next"]["title"],
        "Kids Soccer Practice at Central Park"
    );
    let prompt1 = rt_linked.prompt_preview(None);
    assert!(prompt1.contains("calendar_next: Kids Soccer Practice at Central Park"));
}

#[tokio::test]
async fn cloud_media_http_providers_end_to_end_sounds_create_pipeline() {
    use quack_agent::cloud_media::{HttpAudioProvider, HttpVisualProvider};
    use quack_agent::sounds_pipeline::{encode_pcm16_wav, encode_solid_jpeg};

    let jpeg_bytes = encode_solid_jpeg(1280, 800, [18, 42, 64], 82).unwrap();
    let pcm = vec![1200i16; 16_000]; // 1000 ms @ 16 kHz (Nest-grade >= 0.65 s)
    let wav_bytes = encode_pcm16_wav(&pcm, 16_000, 1);

    let j_clone = jpeg_bytes.clone();
    let w_clone = wav_bytes.clone();
    let base_url = spawn_mock_http_server(move |_method, path, _headers, _body| {
        if path.starts_with("/visual") {
            return (200, "image/jpeg".into(), j_clone.clone());
        }
        if path.starts_with("/audio") {
            return (200, "audio/wav".into(), w_clone.clone());
        }
        (404, "text/plain".into(), b"not found".to_vec())
    })
    .await;

    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.visual_provider = Some(Arc::new(
        HttpVisualProvider::direct_url(format!("{base_url}/visual")).unwrap(),
    ));
    cfg.audio_provider = Some(Arc::new(
        HttpAudioProvider::direct_url(format!("{base_url}/audio")).unwrap(),
    ));
    let rt = QuackRuntime::new(cfg).unwrap();

    // Parallel HTTP fetch -> staging validation -> compact JPEG + 320x200 thumb.jpg ->
    // atomic install -> SQLite FTS5 indexing -> unified jobs.list "ready"!
    let create = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.create",
            json!({ "subject": "otter", "qualifier": "splashing", "wait": true }),
        )
        .await;
    assert!(create.ok, "{:?}", create.output);
    assert_eq!(create.output["job"]["state"], "installed");
    let job_id = create.output["job"]["job_id"].as_str().unwrap().to_string();

    // Verify 320x200 thumb.jpg and full 1280x800 visual.jpg installed on disk.
    let pack = rt
        .ctx
        .pack_index
        .get("otter-splashing")
        .unwrap()
        .expect("otter-splashing indexed in SQLite FTS5");
    let thumb_path = std::path::PathBuf::from(pack.thumb_path.as_deref().unwrap());
    assert!(thumb_path.is_file());
    let thumb_img = image::open(&thumb_path).unwrap();
    assert_eq!((thumb_img.width(), thumb_img.height()), (320, 200));

    // Verify FTS5 search finds it cleanly.
    let search = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "sounds.search",
            json!({ "query": "otter" }),
        )
        .await;
    assert!(search.ok);
    assert!(
        search.output["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["canonical_id"] == "otter-splashing")
    );

    // Verify unified `jobs.list` reports Ready + result_ref.
    let jobs = rt
        .invoke(CallerPrincipal::TouchUi, "jobs.list", json!({}))
        .await;
    assert!(jobs.ok);
    let rec = jobs.output["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job_id"].as_str() == Some(job_id.as_str()))
        .expect("sounds.create HTTP job in jobs.list");
    assert_eq!(rec["status"], "ready");
    assert_eq!(rec["progress"], 1.0);
    assert_eq!(rec["result_ref"], "otter-splashing");
}

#[tokio::test]
async fn unconfigured_media_tools_are_gated_from_voice_facade_and_fail_honestly() {
    use quack_agent::voice_facade::{
        MAX_FACADE_SCHEMA_BYTES, measure_tool_definitions, voice_facade_tool_definitions,
    };

    let dir = tempdir().unwrap();
    let rt_unconfigured =
        QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("unconfigured"))).unwrap();
    assert!(!rt_unconfigured.youtube_configured());
    assert!(!rt_unconfigured.music_configured());

    let unconf_defs = voice_facade_tool_definitions(&rt_unconfigured);
    assert!(!unconf_defs.iter().any(|d| d.name == "youtube"));
    assert!(!unconf_defs.iter().any(|d| d.name == "music"));
    assert!(unconf_defs.iter().any(|d| d.name == "media_stop"));
    assert!(measure_tool_definitions(&unconf_defs).schema_bytes <= MAX_FACADE_SCHEMA_BYTES);

    let yt_err = rt_unconfigured
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "Five Little Ducks" }),
        )
        .await;
    assert!(!yt_err.ok);
    let music_err = rt_unconfigured
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Midnight Kitchen Jazz" }),
        )
        .await;
    assert!(!music_err.ok);

    let mut cfg_configured = QuackRuntimeConfig::new(dir.path().join("configured"));
    cfg_configured.allow_media_fixtures = true;
    let rt_configured = QuackRuntime::new(cfg_configured).unwrap();
    assert!(rt_configured.youtube_configured());
    assert!(rt_configured.music_configured());

    let conf_defs = voice_facade_tool_definitions(&rt_configured);
    assert!(conf_defs.iter().any(|d| d.name == "youtube"));
    assert!(conf_defs.iter().any(|d| d.name == "music"));
    assert!(conf_defs.iter().any(|d| d.name == "media_stop"));
    assert!(measure_tool_definitions(&conf_defs).schema_bytes <= MAX_FACADE_SCHEMA_BYTES);
}
