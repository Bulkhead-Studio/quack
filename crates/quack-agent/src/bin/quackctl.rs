// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! `quackctl` — Project Quack CLI for inspecting tools, running governed actions,
//! previewing prompts, reading turn traces, running golden evals, hosting inbound MCP
//! (stdio + Streamable HTTP), and running the silent Gemini Live validation spike.

use std::path::PathBuf;
use std::sync::Arc;

use quack_agent::eval::{run_facade_ab_eval, run_golden_eval};
use quack_agent::mcp_server::{bind_http, serve_http, serve_stdio};
use quack_agent::memory_eval::{
    run_live_memory_eval, run_memory_eval_negative_control, run_memory_policy_eval,
};
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::MockHomeAdapter;
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use quack_agent::voice::{DEFAULT_GEMINI_LIVE_MODEL, run_live_spike};
use serde_json::{Value, json};

fn default_data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("QUACK_DATA_DIR")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("quack-agent-data")
}

fn build_runtime(enable_mock_home: bool) -> Result<Arc<QuackRuntime>, String> {
    let mut cfg = QuackRuntimeConfig::new(default_data_dir());
    if enable_mock_home {
        cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        cfg.safety.allowed_ha_entities = [
            "light.kitchen",
            "cover.living_room_shutter",
            "scene.movie_night",
        ]
        .into_iter()
        .map(String::from)
        .collect();
    }
    QuackRuntime::new(cfg)
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn print_usage() {
    eprintln!(
        "\
quackctl — Project Quack CLI

USAGE:
  quackctl tools [--principal maintainer|family|touch|mcp] [--mock-home]
  quackctl tool <name> [json_args] [--principal maintainer|family|touch|mcp] [--mock-home]
  quackctl prompt preview [--query <hint>] [--mock-home]
  quackctl trace [--limit <N>]
  quackctl traces [--state-dir <dir>] [--last <N>] [--json] [--export-eval]
  quackctl eval [--compare-facade]
  quackctl memory-eval [--offline] [--negative-control] [--model <id>] [--out-dir <path>]
  quackctl mcp-stdio [--principal mcp|maintainer] [--mock-home]
  quackctl mcp-http [--bind 127.0.0.1:0] [--principal mcp|maintainer] [--mock-home]
  quackctl cameras <sources|list|test <id>|presets [list|save|delete]> [--config <path>]
  quackctl backup <keygen [--rotate]|hash|export|restore> [--state-dir <dir>] [--config <path>] [--out <file>] [--in <file>] [--key <recovery_key>] [--no-packs]
  quackctl live-spike [--model <id>] [--out-dir <path>]
  quackctl packs <sync-stock|stamp-stock|status> [--packs-dir <dir>] [--file <tar>] [--url <url>] [--sha256 <hex>] [--version <ver>] [--pack-count <n>] [--force] [--json]
"
    );
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    if let Err(e) = run_cli().await {
        die(&e);
    }
}

async fn run_cli() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        std::process::exit(2);
    }

    let mock_home = has_flag(&args, "--mock-home");
    let principal = parse_flag(&args, "--principal")
        .and_then(|s| CallerPrincipal::parse_cli(&s))
        .unwrap_or(CallerPrincipal::MaintainerCli);

    match args[0].as_str() {
        "tools" => {
            let rt = build_runtime(mock_home)?;
            let list: Vec<Value> = rt
                .list_tools(principal)
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name(),
                        "description": t.description(),
                        "read_only": t.is_read_only(),
                        "parameters": t.parameters_schema(),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "principal": principal.as_str(),
                    "home_configured": rt.home_configured(),
                    "count": list.len(),
                    "tools": list,
                }))
                .unwrap()
            );
            Ok(())
        }
        "tool" => {
            if args.len() < 2 {
                Err("missing tool name".into())
            } else {
                let name = &args[1];
                let json_arg = args
                    .get(2)
                    .filter(|s| !s.starts_with("--"))
                    .map(String::as_str)
                    .unwrap_or("{}");
                let parsed: Value = serde_json::from_str(json_arg)
                    .map_err(|e| format!("invalid JSON args: {e}"))?;
                let rt = build_runtime(mock_home)?;
                let res = rt.invoke(principal, name, parsed).await;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "tool": res.tool,
                        "ok": res.ok,
                        "duration_ms": res.duration_ms,
                        "output": res.output,
                    }))
                    .unwrap()
                );
                if res.ok {
                    Ok(())
                } else {
                    Err("tool invocation returned error".into())
                }
            }
        }
        "prompt" => {
            if args.get(1).map(String::as_str) == Some("preview") {
                let rt = build_runtime(mock_home)?;
                let query = parse_flag(&args, "--query");
                println!("{}", rt.prompt_preview(query.as_deref()));
                Ok(())
            } else {
                Err("expected `quackctl prompt preview`".into())
            }
        }
        "trace" => {
            let rt = build_runtime(mock_home)?;
            let limit = parse_flag(&args, "--limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(16);
            let res = rt
                .invoke(
                    CallerPrincipal::MaintainerCli,
                    "device.diagnostics",
                    json!({ "limit": limit }),
                )
                .await;
            println!("{}", serde_json::to_string_pretty(&res.output).unwrap());
            Ok(())
        }
        "traces" => run_traces_cli(&args[1..]),
        "packs" => run_packs_cli(&args[1..]).await,
        "eval" => {
            if has_flag(&args, "--compare-facade") {
                match run_facade_ab_eval().await {
                    Ok(report) => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                        if report.failed == 0 && report.policy_parity_ok {
                            Ok(())
                        } else {
                            Err(format!(
                                "{} facade A/B eval case(s) failed (policy_parity_ok={})",
                                report.failed, report.policy_parity_ok
                            ))
                        }
                    }
                    Err(e) => Err(e),
                }
            } else {
                match run_golden_eval().await {
                    Ok(report) => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                        if report.failed == 0 {
                            Ok(())
                        } else {
                            Err(format!("{} golden eval case(s) failed", report.failed))
                        }
                    }
                    Err(e) => Err(e),
                }
            }
        }
        "mcp-stdio" => {
            let mcp_principal = parse_flag(&args, "--principal")
                .and_then(|s| CallerPrincipal::parse_cli(&s))
                .unwrap_or(CallerPrincipal::ExternalMcp);
            let rt = build_runtime(mock_home)?;
            serve_stdio(rt, mcp_principal, tokio::io::stdin(), tokio::io::stdout())
                .await
                .map_err(|e| format!("mcp-stdio io error: {e}"))
        }
        "mcp-http" => {
            let mcp_principal = parse_flag(&args, "--principal")
                .and_then(|s| CallerPrincipal::parse_cli(&s))
                .unwrap_or(CallerPrincipal::ExternalMcp);
            let bind = parse_flag(&args, "--bind").unwrap_or_else(|| "127.0.0.1:0".into());
            let rt = build_runtime(mock_home)?;
            let (listener, addr) = bind_http(&bind)
                .await
                .map_err(|e| format!("bind {bind}: {e}"))?;
            println!("{}", json!({ "listening": addr.to_string() }));
            serve_http(rt, mcp_principal, listener, vec![])
                .await
                .map_err(|e| format!("mcp-http error: {e}"))
        }
        "cameras" => run_cameras_cli(&args[1..]).await,
        "backup" => run_backup_cli(&args[1..]),
        "live-spike" => {
            let api_key = std::env::var("GEMINI_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    "GEMINI_API_KEY not set in environment (pass --env-file /etc/quack/quack-secrets.env)"
                        .to_string()
                })?;
            let model = parse_flag(&args, "--model")
                .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_string());
            let out_dir = parse_flag(&args, "--out-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/work/out/live-spike"));
            match run_live_spike(&api_key, &model, &out_dir).await {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    let all_ok = report.turns.iter().all(|t| t.passed) && report.barge_in_passed;
                    if all_ok {
                        Ok(())
                    } else {
                        Err("live-spike completed with one or more failed checks".into())
                    }
                }
                Err(e) => Err(e),
            }
        }
        "memory-eval" => {
            if has_flag(&args, "--negative-control") {
                let report = run_memory_eval_negative_control();
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                if report.failed == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "{} negative-control check(s) failed to reject broken agent traces",
                        report.failed
                    ))
                }
            } else if has_flag(&args, "--offline") {
                let report = run_memory_policy_eval().await?;
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                if report.failed == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "{} offline memory policy eval case(s) failed",
                        report.failed
                    ))
                }
            } else {
                let api_key = std::env::var("GEMINI_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        "GEMINI_API_KEY not set in environment (use --offline or --negative-control without API key)"
                            .to_string()
                    })?;
                let model = parse_flag(&args, "--model")
                    .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_string());
                let out_dir = parse_flag(&args, "--out-dir")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| std::env::temp_dir().join("quack-memory-eval"));
                let report = run_live_memory_eval(&api_key, &model, &out_dir).await?;
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                if report.failed == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "{} live memory agentic eval case(s) failed",
                        report.failed
                    ))
                }
            }
        }
        other => {
            print_usage();
            Err(format!("unknown subcommand '{other}'"))
        }
    }
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1);
}

#[derive(Default, serde::Deserialize)]
struct CliRootConfig {
    #[serde(default)]
    quack: CliQuackCamerasSection,
    #[serde(default)]
    home_assistant: CliHaSection,
}

#[derive(Default, serde::Deserialize)]
struct CliQuackCamerasSection {
    #[serde(default)]
    cameras: quack_agent::cameras::CamerasConfig,
    #[serde(default)]
    go2rtc: Option<quack_agent::cameras::Go2RtcConfig>,
}

#[derive(Default, serde::Deserialize)]
struct CliHaSection {
    #[serde(default)]
    url: String,
}

fn load_cameras_cli_config(path: Option<String>) -> Result<CliRootConfig, String> {
    let resolved = path
        .map(PathBuf::from)
        .or_else(|| {
            let primary = PathBuf::from("/etc/quack/quack.toml");
            if primary.exists() {
                return Some(primary);
            }
            let legacy = PathBuf::from("/etc/home-companion/home-companion.toml");
            legacy.exists().then_some(legacy)
        });
    let Some(cfg_path) = resolved else {
        return Ok(CliRootConfig::default());
    };
    let raw = std::fs::read_to_string(&cfg_path)
        .map_err(|e| format!("read {}: {e}", cfg_path.display()))?;
    toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", cfg_path.display()))
}

fn build_cli_camera_aggregator(root: &CliRootConfig) -> quack_agent::cameras::CameraAggregator {
    let ha_url = std::env::var("QUACK_HA_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!root.home_assistant.url.trim().is_empty()).then(|| root.home_assistant.url.clone()));
    let ha_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let ha_auth = match (ha_url, ha_token) {
        (Some(base_url), Some(tok)) => Some(quack_agent::cameras::HaCameraAuth {
            base_url,
            token_provider: Arc::new(move || Ok(tok.clone())),
            token_refresher: None,
        }),
        _ => None,
    };
    quack_agent::cameras::CameraAggregator::from_config(
        &root.quack.cameras,
        root.quack.go2rtc.as_ref(),
        ha_auth,
    )
}

async fn run_cameras_cli(args: &[String]) -> Result<(), String> {
    use quack_agent::cameras::{CameraLayout, CameraPreset, CameraPresetStore, slugify_camera_id};

    let sub = args.first().map(String::as_str).unwrap_or("list");
    let config_path = parse_flag(args, "--config");
    let root = load_cameras_cli_config(config_path)?;

    match sub {
        "sources" => {
            let agg = build_cli_camera_aggregator(&root);
            let (_, health) = agg.refresh_all().await;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "sources": health })).unwrap()
            );
            Ok(())
        }
        "list" => {
            let agg = build_cli_camera_aggregator(&root);
            let (cameras, health) = agg.refresh_all().await;
            let entries: Vec<Value> = cameras
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "name": c.name,
                        "room": c.room,
                        "source": c.source,
                        "provider_id": c.provider_id,
                        "source_badge": c.source_badge,
                        "has_audio": c.has_audio,
                        "always_on": c.always_on,
                        "has_sub_stream": c.sub_url.is_some() || c.fallback_sources.iter().any(|f| f.has_sub_stream),
                        "fallback_count": c.fallback_sources.len(),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "count": entries.len(),
                    "cameras": entries,
                    "sources": health,
                }))
                .unwrap()
            );
            Ok(())
        }
        "test" => {
            let target = args
                .get(1)
                .filter(|s| !s.starts_with("--"))
                .ok_or_else(|| "usage: quackctl cameras test <camera_id> [--config <path>]".to_string())?;
            let agg = build_cli_camera_aggregator(&root);
            let (cameras, _) = agg.refresh_all().await;
            let cam = cameras
                .iter()
                .find(|c| c.id == *target || c.name.eq_ignore_ascii_case(target))
                .ok_or_else(|| format!("camera '{target}' not found"))?;
            let main_stream = agg.resolve_stream_for(cam, CameraLayout::OneUp).await;
            let sub_stream = agg.resolve_stream_for(cam, CameraLayout::FourUp).await;
            let snapshot = agg.fetch_snapshot_for(cam).await;
            let snapshot_dims = snapshot.as_ref().ok().and_then(|bytes| {
                image::ImageReader::new(std::io::Cursor::new(bytes))
                    .with_guessed_format()
                    .ok()?
                    .into_dimensions()
                    .ok()
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "id": cam.id,
                    "name": cam.name,
                    "room": cam.room,
                    "provider_id": cam.provider_id,
                    "main_stream": match &main_stream {
                        Ok(Some(t)) => json!({"ok": true, "transport": t.kind_str()}),
                        Ok(None) => json!({"ok": false, "detail": "none"}),
                        Err(e) => json!({"ok": false, "error": e.to_string()}),
                    },
                    "sub_stream": match &sub_stream {
                        Ok(Some(t)) => json!({"ok": true, "transport": t.kind_str()}),
                        Ok(None) => json!({"ok": false, "detail": "none"}),
                        Err(e) => json!({"ok": false, "error": e.to_string()}),
                    },
                    "snapshot": match &snapshot {
                        Ok(bytes) => json!({
                            "ok": true,
                            "bytes": bytes.len(),
                            "dimensions": snapshot_dims.map(|(w, h)| format!("{w}x{h}")),
                        }),
                        Err(e) => json!({"ok": false, "error": e.to_string()}),
                    },
                }))
                .unwrap()
            );
            Ok(())
        }
        "presets" => {
            let store = CameraPresetStore::open(&default_data_dir().join("cameras.db"))?;
            let action = args.get(1).map(String::as_str).unwrap_or("list");
            match action {
                "list" => {
                    let presets = store.list()?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "presets": presets })).unwrap()
                    );
                    Ok(())
                }
                "save" => {
                    let name = args
                        .get(2)
                        .filter(|s| !s.starts_with("--"))
                        .ok_or_else(|| {
                            "usage: quackctl cameras presets save <name> --slots id1,id2 [--layout 2] [--audio id1]"
                                .to_string()
                        })?;
                    let slots_raw = parse_flag(args, "--slots").ok_or_else(|| {
                        "missing --slots id1,id2".to_string()
                    })?;
                    let slots: Vec<String> = slots_raw
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect();
                    if slots.is_empty() || slots.len() > 4 {
                        return Err("provide 1 to 4 camera IDs in --slots".into());
                    }
                    let layout_num = parse_flag(args, "--layout")
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or(slots.len() as u8);
                    let layout = CameraLayout::try_from(layout_num).map_err(|e| e.to_string())?;
                    let unmuted: Vec<String> = parse_flag(args, "--audio")
                        .map(|raw| {
                            raw.split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default();
                    let id = slugify_camera_id(name);
                    if id.is_empty() {
                        return Err("preset name must contain alphanumeric characters".into());
                    }
                    let preset = CameraPreset {
                        id,
                        name: name.to_string(),
                        layout,
                        slots,
                        unmuted,
                    };
                    store.upsert(&preset)?;
                    println!("{}", serde_json::to_string_pretty(&preset).unwrap());
                    Ok(())
                }
                "delete" => {
                    let id = args
                        .get(2)
                        .filter(|s| !s.starts_with("--"))
                        .ok_or_else(|| "usage: quackctl cameras presets delete <id>".to_string())?;
                    let deleted = store.delete(id)?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "id": id, "deleted": deleted }))
                            .unwrap()
                    );
                    Ok(())
                }
                other => Err(format!("unknown cameras presets action '{other}'")),
            }
        }
        other => Err(format!(
            "unknown cameras subcommand '{other}' (expected sources, list, test, or presets)"
        )),
    }
}

fn run_backup_cli(args: &[String]) -> Result<(), String> {
    use quack_agent::backup::{
        BackupOptions, backup_status, ensure_recovery_key, export_encrypted_backup,
        force_rotate_recovery_key, restore_encrypted_backup, write_file_atomic_durable,
    };

    let sub = args.first().map(String::as_str).unwrap_or("");
    let state_dir = parse_flag(args, "--state-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let config_path = parse_flag(args, "--config").map(PathBuf::from);
    let include_packs = !has_flag(args, "--no-packs");

    match sub {
        "keygen" => {
            let rotate = has_flag(args, "--rotate");
            let key = if rotate {
                force_rotate_recovery_key(&state_dir)?
            } else {
                ensure_recovery_key(&state_dir)?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "state_dir": state_dir.display().to_string(),
                    "recovery_key_file": state_dir.join("backup-recovery.key").display().to_string(),
                    "recovery_key": key,
                    "rotated": rotate,
                }))
                .unwrap()
            );
            Ok(())
        }
        "hash" => {
            let opts = BackupOptions {
                include_packs,
                config_path,
            };
            let status = backup_status(&state_dir, &opts)?;
            println!("{}", serde_json::to_string_pretty(&status).unwrap());
            Ok(())
        }
        "export" => {
            let out_path = parse_flag(args, "--out")
                .map(PathBuf::from)
                .ok_or_else(|| {
                    "usage: quackctl backup export --out <file> [--state-dir <dir>] [--config <path>] [--no-packs]"
                        .to_string()
                })?;
            let opts = BackupOptions {
                include_packs,
                config_path,
            };
            let exported = export_encrypted_backup(&state_dir, &opts)?;
            write_file_atomic_durable(&out_path, &exported.bytes, 0o600)
                .map_err(|e| format!("write {}: {e}", out_path.display()))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "out": out_path.display().to_string(),
                    "etag": exported.etag,
                    "created_at_unix": exported.created_at_unix,
                    "include_packs": exported.include_packs,
                    "file_count": exported.file_count,
                    "bytes": exported.bytes.len(),
                }))
                .unwrap()
            );
            Ok(())
        }
        "restore" => {
            let in_path = parse_flag(args, "--in")
                .map(PathBuf::from)
                .ok_or_else(|| {
                    "usage: quackctl backup restore --in <file> --key <recovery_key> [--state-dir <dir>] [--config <path>]"
                        .to_string()
                })?;
            let key = parse_flag(args, "--key")
                .or_else(|| std::env::var("QUACK_BACKUP_KEY").ok())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "missing --key <recovery_key> (or QUACK_BACKUP_KEY env)".to_string())?;
            let encrypted_bytes = std::fs::read(&in_path)
                .map_err(|e| format!("read {}: {e}", in_path.display()))?;
            let summary = restore_encrypted_backup(
                &state_dir,
                &encrypted_bytes,
                &key,
                config_path.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            Ok(())
        }
        _ => Err(
            "usage: quackctl backup <keygen|hash|export|restore> [--state-dir <dir>] [--config <path>] [--out <file>] [--in <file>] [--key <recovery_key>] [--no-packs]"
                .to_string(),
        ),
    }
}

fn default_traces_state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("QUACK_STATE_DIR")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("QUACK_DATA_DIR")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    let var_lib = PathBuf::from("/var/lib/quack");
    if var_lib.join(quack_agent::trace::VOICE_TRACES_FILE).exists() {
        return var_lib;
    }
    default_data_dir()
}

fn format_traces_output(
    state_dir: &std::path::Path,
    last: usize,
    as_json: bool,
    export_eval: bool,
) -> Result<String, String> {
    let path = state_dir.join(quack_agent::trace::VOICE_TRACES_FILE);
    let traces = quack_agent::trace::TraceStore::load_jsonl(&path, last)?;
    if export_eval {
        let cases: Vec<Value> = traces.iter().map(|t| t.to_golden_eval_stub()).collect();
        return Ok(serde_json::to_string_pretty(&json!({
            "path": path.display().to_string(),
            "count": cases.len(),
            "cases": cases,
        }))
        .unwrap());
    }
    if as_json {
        return Ok(serde_json::to_string_pretty(&json!({
            "path": path.display().to_string(),
            "count": traces.len(),
            "traces": traces,
        }))
        .unwrap());
    }
    if traces.is_empty() {
        return Ok(format!("No voice traces found at {}", path.display()));
    }
    let mut out = String::new();
    for t in &traces {
        let tools_str: Vec<String> = t
            .tools
            .iter()
            .map(|e| {
                let mut label = e.tool.clone();
                if let Some(ref s) = e.action_summary {
                    label.push('(');
                    label.push_str(s);
                    label.push(')');
                }
                if let Some(ref st) = e.status {
                    label.push('=');
                    label.push_str(st);
                }
                if !e.ok {
                    label.push_str("[ERR]");
                }
                label
            })
            .collect();
        let spatial_str = t.spatial.as_ref().map_or_else(String::new, |sp| {
            format!(
                " spatial[health={} tdoa={:+.2}(pk={:+.2}) coh={:.3}(pk={:.3}) mvdr={:.2}(pk={:.2})dB cdr={:.3}(min={:.3}) aec={}(any={}) fail={} rb=+{}]",
                sp.health,
                sp.tdoa_samples,
                sp.tdoa_at_peak_coherence,
                sp.coherence,
                sp.peak_coherence,
                sp.mvdr_suppression_db,
                sp.peak_mvdr_suppression_db,
                sp.cdr_avg_gain,
                sp.min_cdr_gain,
                sp.aec_active,
                sp.aec_active_any,
                sp.failover_any,
                sp.rollbacks_delta,
            )
        });
        out.push_str(&format!(
            "turn={} at={} status={} resumed={} lang={} ws={:?}ms eos={:?}ms audio={:?}ms total={:?}ms chunks=pre:{}/post:{} dup_suppressed={} dropped_pcm={} ws_close={:?} go_away={} err={:?}{} tools=[{}]\n",
            t.turn_id,
            t.started_at.to_rfc3339(),
            t.status,
            t.resumed,
            t.language_hint.as_deref().unwrap_or("-"),
            t.ws_ready_ms,
            t.end_of_speech_ms,
            t.first_audio_ms,
            t.total_ms,
            t.audio_chunks_pre_tool,
            t.audio_chunks_post_tool,
            t.duplicate_leadin_suppressed,
            t.dropped_pcm_frames,
            t.ws_close_code,
            t.go_away,
            t.error_kind,
            spatial_str,
            tools_str.join(", "),
        ));
    }
    Ok(out)
}

fn run_traces_cli(args: &[String]) -> Result<(), String> {
    let state_dir = parse_flag(args, "--state-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_traces_state_dir);
    let last = parse_flag(args, "--last")
        .or_else(|| parse_flag(args, "--limit"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let as_json = has_flag(args, "--json");
    let export_eval = has_flag(args, "--export-eval");
    let rendered = format_traces_output(&state_dir, last, as_json, export_eval)?;
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    Ok(())
}

async fn run_packs_cli(args: &[String]) -> Result<(), String> {
    use quack_agent::stock_packs::{
        DEFAULT_STOCK_PACKS_DIR, STOCK_PACKS_COUNT, STOCK_PACKS_RELEASE_URL, STOCK_PACKS_SHA256,
        STOCK_PACKS_VERSION,
        StockPacksSyncConfig, stamp_local_stock_packs, stock_packs_status, sync_stock_packs,
    };

    let sub = args.first().map(String::as_str).unwrap_or("");
    let packs_dir = parse_flag(args, "--packs-dir")
        .or_else(|| {
            std::env::var("QUACK_PACKS_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_STOCK_PACKS_DIR));
    let as_json = has_flag(args, "--json");

    match sub {
        "sync-stock" => {
            let cfg = StockPacksSyncConfig {
                packs_dir,
                version: parse_flag(args, "--version")
                    .unwrap_or_else(|| STOCK_PACKS_VERSION.to_string()),
                url: parse_flag(args, "--url")
                    .unwrap_or_else(|| STOCK_PACKS_RELEASE_URL.to_string()),
                sha256: parse_flag(args, "--sha256")
                    .unwrap_or_else(|| STOCK_PACKS_SHA256.to_string()),
                local_tar: parse_flag(args, "--file").map(PathBuf::from),
                force: has_flag(args, "--force"),
                allow_http_for_tests: false,
            };
            let report = sync_stock_packs(&cfg).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "stock-packs: status={} version={} installed={} updated={} skipped_user={} skipped_existing={} bytes_verified={}",
                    report.status,
                    report.version,
                    report.installed_packs,
                    report.updated_packs,
                    report.skipped_user_generated,
                    report.skipped_existing,
                    report.bytes_verified,
                );
            }
            Ok(())
        }
        "stamp-stock" => {
            let version = parse_flag(args, "--version")
                .unwrap_or_else(|| STOCK_PACKS_VERSION.to_string());
            let sha256 =
                parse_flag(args, "--sha256").unwrap_or_else(|| STOCK_PACKS_SHA256.to_string());
            let pack_count = match parse_flag(args, "--pack-count") {
                Some(count) => count.parse().map_err(|_| "invalid --pack-count".to_string())?,
                None if has_flag(args, "--pack-count") => return Err("missing --pack-count".into()),
                None if version == STOCK_PACKS_VERSION => STOCK_PACKS_COUNT,
                None => return Err("--pack-count is required for a custom stock release".into()),
            };
            let report = stamp_local_stock_packs(&packs_dir, &version, &sha256, pack_count)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "stock-packs: status={} version={} installed={} skipped_user={}",
                    report.status,
                    report.version,
                    report.installed_packs,
                    report.skipped_user_generated,
                );
            }
            Ok(())
        }
        "status" => {
            let status = stock_packs_status(&packs_dir);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&status).unwrap());
            } else {
                println!(
                    "stock-packs: synced={} packs_dir={} pack_count={} stock={} user_generated={} expected_version={} has_attribution={}",
                    status["synced"],
                    status["packs_dir"].as_str().unwrap_or(""),
                    status["pack_count"],
                    status["stock_pack_count"],
                    status["user_generated_pack_count"],
                    status["expected_version"].as_str().unwrap_or(""),
                    status["has_attribution"],
                );
            }
            Ok(())
        }
        _ => Err(
            "usage: quackctl packs <sync-stock|stamp-stock|status> [--packs-dir <dir>] [--file <tar>] [--url <url>] [--sha256 <hex>] [--version <ver>] [--pack-count <n>] [--force] [--json]"
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::trace::{ActiveTurnTimer, ToolTraceEntry, TraceStore, VOICE_TRACES_FILE};
    use tempfile::tempdir;

    #[test]
    fn traces_cli_formats_json_and_eval_export() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open_jsonl(dir.path().join(VOICE_TRACES_FILE), 200);
        let mut timer = ActiveTurnTimer::start(42, 7);
        timer.trace.trigger = Some("wake".into());
        timer.trace.language_hint = Some("he".into());
        timer.trace.resumed = true;
        timer.trace.audio_chunks_pre_tool = 3;
        timer.trace.audio_chunks_post_tool = 2;
        timer.trace.duplicate_leadin_suppressed = true;
        timer.trace.tools.push(ToolTraceEntry {
            tool: "sounds.play".into(),
            principal: "family_voice".into(),
            action_summary: Some("play".into()),
            status: Some("playing".into()),
            started_ms: 50,
            duration_ms: 9,
            ok: true,
        });
        store.push(timer.finish("ok"));

        let json_out = format_traces_output(dir.path(), 5, true, false).unwrap();
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["count"], 1);
        assert_eq!(parsed["traces"][0]["turn_id"], 42);
        assert_eq!(parsed["traces"][0]["duplicate_leadin_suppressed"], true);
        assert_eq!(parsed["traces"][0]["tools"][0]["action_summary"], "play");

        let eval_out = format_traces_output(dir.path(), 5, false, true).unwrap();
        let eval_parsed: Value = serde_json::from_str(&eval_out).unwrap();
        assert_eq!(eval_parsed["count"], 1);
        assert_eq!(eval_parsed["cases"][0]["expected_tools"], json!(["sounds.play"]));

        let text_out = format_traces_output(dir.path(), 5, false, false).unwrap();
        assert!(text_out.contains("turn=42"));
        assert!(text_out.contains("dup_suppressed=true"));
        assert!(text_out.contains("sounds.play(play)=playing"));
    }
}
