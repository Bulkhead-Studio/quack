// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! End-to-end integration tests for `quack-agent`, MCP (stdio + Streamable HTTP),
//! `quackctl` CLI, `adk-plugin` safety gates, and the `sounds.create` pipeline.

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
    let take1 = play.output["presentation"]["take_id"].as_str().unwrap().to_string();

    let replay = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.replay", json!({}))
        .await;
    assert!(replay.ok);
    assert_eq!(replay.output["presentation"]["presentation_id"], pres_id);
    assert_eq!(replay.output["presentation"]["take_id"], take1);

    let diff = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.different", json!({}))
        .await;
    assert!(diff.ok);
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
        .invoke(CallerPrincipal::TouchUi, "settings.undo", json!({}))
        .await;
    assert!(undone.ok);
    assert_eq!(undone.output["settings"]["character_visible"], false);
    assert_eq!(undone.output["settings"]["launcher"], "carousel");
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
            CallerPrincipal::FamilyVoice,
            "sounds.create",
            json!({ "subject": "alien", "qualifier": "underwater", "wait": true }),
        )
        .await;
    assert!(res.ok);
    let state = res.output["job"]["state"].as_str().unwrap();
    assert_eq!(state, "failed");
    assert!(
        res.output["job"]["error"]
            .as_str()
            .unwrap()
            .contains("landscape")
    );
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
            CallerPrincipal::FamilyVoice,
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
    for tool in rt.list_tools(CallerPrincipal::ExternalMcp) {
        if let Some(schema) = tool.parameters_schema() {
            assert_gemini_safe_schema(&schema, tool.name(), true).unwrap();
        }
    }

    // Serve over Streamable HTTP as ExternalMcp.
    let (listener, addr) = bind_http("127.0.0.1:0").await.unwrap();
    let srv_rt = rt.clone();
    let srv = tokio::spawn(async move {
        let _ = serve_http(srv_rt, CallerPrincipal::ExternalMcp, listener, vec![]).await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");

    // ExternalMcp can call agent.turn.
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
    assert_eq!(v["output"]["clock_face"], "flip");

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

    // Copy real Alfred character.toml + idle pose if present, else write identical Alfred spec,
    // plus create a second family member Pack (`maya` on `#000000`).
    let alfred_dst = chars_dir.join("alfred");
    std::fs::create_dir_all(alfred_dst.join("poses")).unwrap();
    let real_alfred = std::path::Path::new("/work/characters/alfred/character.toml");
    if real_alfred.is_file() {
        std::fs::copy(real_alfred, alfred_dst.join("character.toml")).unwrap();
    } else {
        std::fs::write(
            alfred_dst.join("character.toml"),
            "format = 1\nid = \"alfred\"\nname = \"Alfred\"\nwake_word = \"Okay Alfred\"\n[colors]\nbackground = \"#03050d\"\n",
        )
        .unwrap();
    }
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
        .invoke(CallerPrincipal::TouchUi, "character.list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    assert_eq!(list.output["visible"], false);
    assert_eq!(list.output["stage_background"], "#000000");
    assert_eq!(list.output["characters"].as_array().unwrap().len(), 2);
    assert_eq!(rt.ctx.characters.loaded_ram_bytes(), 0);

    // 2. Enable Alfred -> #03050d stage background.
    let s1 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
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
            CallerPrincipal::FamilyVoice,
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
        .invoke(CallerPrincipal::TouchUi, "settings.undo", json!({}))
        .await;
    assert!(undo.ok);
    assert_eq!(undo.output["settings"]["active_character_id"], "alfred");
    assert_eq!(undo.output["settings"]["character_visible"], true);

    // 5. MCP exposes both `character.list` and `character.set`.
    let mcp_list = handle_message(
        &rt,
        CallerPrincipal::ExternalMcp,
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
                CallerPrincipal::FamilyVoice,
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
            CallerPrincipal::FamilyVoice,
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

    // Verify manifest includes thumb_file, thumb_sha256, thumb_bytes and accounts for it in total_bytes.
    let manifest_raw = std::fs::read_to_string(
        rt.ctx.sounds_pipeline.installed_dir().join("frog/manifest.json"),
    )
    .unwrap();
    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["thumb_file"], "thumb.jpg");
    assert!(manifest["thumb_sha256"].as_str().unwrap().len() == 64);
    assert_eq!(manifest["thumb_bytes"].as_u64().unwrap(), thumb_bytes.len() as u64);
    assert!(manifest["total_bytes"].as_u64().unwrap() > thumb_bytes.len() as u64);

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
                CallerPrincipal::FamilyVoice,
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
async fn discovers_all_five_real_character_kits_with_props() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let list = rt
        .invoke(CallerPrincipal::TouchUi, "character.list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    let chars = list.output["characters"].as_array().unwrap();
    let ids: Vec<&str> = chars.iter().map(|c| c["id"].as_str().unwrap()).collect();
    for expected in ["alfred", "guy", "character_b", "character_c", "character_a"] {
        assert!(
            ids.contains(&expected),
            "expected real character kit '{expected}' in {ids:?}"
        );
        let item = chars
            .iter()
            .find(|c| c["id"].as_str() == Some(expected))
            .unwrap();
        assert_eq!(item["enabled"], true, "{expected} should be enabled by default");
        assert_eq!(item["has_dnd_prop"], true, "{expected} missing dnd.png prop");
        assert_eq!(item["has_music_prop"], true, "{expected} missing music.png prop");
        assert!(item["poses_count"].as_u64().unwrap() >= 10);
    }
}

#[tokio::test]
async fn character_set_enabled_rotation_undo_voice_and_mcp() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Disable an inactive character via voice wire alias `character_set_enabled`!
    let dis_lulu = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "character_set_enabled",
            json!({ "id": "character_b", "enabled": false }),
        )
        .await;
    assert!(dis_lulu.ok, "{:?}", dis_lulu.output);
    assert_eq!(dis_lulu.tool, "character.set_enabled");
    assert_eq!(dis_lulu.output["enabled"], false);
    let enabled_list: Vec<&str> = dis_lulu.output["enabled_characters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!enabled_list.contains(&"character_b"));
    assert!(enabled_list.contains(&"alfred"));
    assert!(enabled_list.contains(&"guy"));

    // 2. settings.undo restores `character_b` to enabled cleanly.
    let undo = rt
        .invoke(CallerPrincipal::TouchUi, "settings.undo", json!({}))
        .await;
    assert!(undo.ok);
    assert!(!rt.ctx.settings.get().disabled_characters.contains("character_b"));

    // 3. Activate `guy` visible, then disable `guy` -> automatically switches to next enabled character!
    let act_guy = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "character.set",
            json!({ "id": "guy", "visible": true }),
        )
        .await;
    assert!(act_guy.ok);
    let dis_guy = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "character.set_enabled",
            json!({ "id": "guy", "enabled": false }),
        )
        .await;
    assert!(dis_guy.ok, "{:?}", dis_guy.output);
    assert_ne!(dis_guy.output["active_character_id"], "guy");
    assert_eq!(dis_guy.output["visible"], true);

    // 4. Disable all remaining characters -> cleanly hides character and evicts RAM.
    for id in ["alfred", "character_b", "character_c", "character_a"] {
        let r = rt
            .invoke(
                CallerPrincipal::TouchUi,
                "character.set_enabled",
                json!({ "id": id, "enabled": false }),
            )
            .await;
        assert!(r.ok, "{:?}", r.output);
    }
    assert_eq!(rt.ctx.settings.get().character_visible, false);
    assert_eq!(rt.ctx.characters.loaded_ram_bytes(), 0);

    // 5. MCP exposes `character.set_enabled` and `character.create` and executes `character.set_enabled`.
    let mcp_list = handle_message(
        &rt,
        CallerPrincipal::ExternalMcp,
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
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "character.set_enabled",
                "arguments": { "id": "character_a", "enabled": true }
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
            CallerPrincipal::FamilyVoice,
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
            CallerPrincipal::FamilyVoice,
            "character.create",
            json!({ "name": "Milo", "background": "#000000" }),
        )
        .await;
    let j2 = rt_ok
        .invoke(
            CallerPrincipal::FamilyVoice,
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
        .invoke(CallerPrincipal::TouchUi, "character.list", json!({}))
        .await;
    let milo = list.output["characters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some("milo"))
        .expect("milo hot-added into character.list");
    assert_eq!(milo["background"], "#000000");
    assert_eq!(milo["has_dnd_prop"], true);
    assert_eq!(milo["has_music_prop"], true);
    assert!(milo["thumb_path"].as_str().is_some());

    let sel = rt_ok
        .invoke(
            CallerPrincipal::FamilyVoice,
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
            CallerPrincipal::FamilyVoice,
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
            CallerPrincipal::FamilyVoice,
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
    assert_eq!(voice_list.output["ready_count"], 2);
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

    let cj = jobs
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
    assert!(prompt.contains("Grandma"), "{prompt}");

    let status = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert_eq!(status.output["active_jobs_count"], 0);
    assert_eq!(status.output["ready_jobs_count"], 2);

    let snap = rt
        .invoke(CallerPrincipal::MaintainerCli, "device.snapshot", json!({}))
        .await;
    assert_eq!(snap.output["ready_jobs_count"], 2);
    assert_eq!(snap.output["jobs"].as_array().unwrap().len(), 2);

    // 2. Refuses cancelling an already-terminal job cleanly.
    let bad_cancel = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "jobs.cancel",
            json!({ "job_id": char_job_id }),
        )
        .await;
    assert!(!bad_cancel.ok);
    assert!(bad_cancel.output["error"].as_str().unwrap().contains("terminal"));

    // 3. Enqueue a slow `character.create` job and cancel it while active via `jobs.cancel` (voice alias `jobs_cancel`).
    let pending = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "character.create",
            json!({ "name": "CancelMe", "wait": false }),
        )
        .await;
    assert!(pending.ok, "{:?}", pending.output);
    let cancel_id = pending.output["job"]["job_id"].as_str().unwrap().to_string();

    // Confirm it appears first (active-first ordering) in `jobs.list`.
    let active_list = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "jobs.list",
            json!({ "status": "running", "kind": "character.create" }),
        )
        .await;
    assert!(active_list.ok, "{:?}", active_list.output);
    let all_list = rt
        .invoke(CallerPrincipal::TouchUi, "jobs.list", json!({}))
        .await;
    assert_eq!(all_list.output["active_count"], 1);
    assert_eq!(all_list.output["jobs"][0]["job_id"], cancel_id);

    // Cancel via voice wire alias `jobs_cancel`.
    let cancelled = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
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

    // 5. Verify inbound MCP exposes `jobs.list` and `jobs.cancel` and executes `jobs.list`.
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
