// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! `quackctl` — Project Quack CLI for inspecting tools, running governed actions,
//! previewing prompts, reading turn traces, running golden evals, hosting inbound MCP
//! (stdio + Streamable HTTP), and running the silent Gemini Live validation spike.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, Timelike, Utc};
use quack_agent::cast_satellite::{
    APP_ID_BACKDROP, APP_ID_DASHCAST, CastSatelliteClient, CastSatelliteConfig,
    DEFAULT_CAST_PORT, DEFAULT_LAUNCH_GRACE_SECS, SilentLaunchMode, WatchdogAction,
    evaluate_audio_safety, evaluate_watchdog_tick, redact_url_for_log, validate_display_url,
    watchdog_retry_backoff,
};
use quack_agent::companion::{CompanionConfig, start_companion_server};
use quack_agent::weather::{AutoLocationWeatherProvider, DiscoveredLocation, geocode_place};
use quack_agent::eval::{run_facade_ab_eval, run_golden_eval};
use quack_agent::health::{HealthScorecard, evaluate_health_window, export_failure_fixtures};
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

/// Strict flag parser: if `flag` appears in `args`, requires a following non-empty value that does
/// not start with `--` so unset shell vars (e.g. `--pin-sha256 "$PIN"`) fail closed instead of
/// silently disabling security flags.
fn parse_flag_strict(args: &[String], flag: &str) -> Result<Option<String>, String> {
    let Some(idx) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    let Some(val) = args.get(idx + 1) else {
        return Err(format!("missing value for {flag}"));
    };
    if val.trim().is_empty() || val.starts_with("--") {
        return Err(format!("missing or invalid value for {flag}"));
    }
    Ok(Some(val.clone()))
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
  quackctl traces [--state-dir <dir>] [--last <N>] [--json]
  quackctl health [--state-dir <dir>] [--since <hours>h] [--sha <sha>] [--json] [--strict] [--export-failures <dir>]
  quackctl eval [--compare-facade]
  quackctl memory-eval [--offline] [--negative-control] [--model <id>] [--out-dir <path>]
  quackctl mcp-stdio [--principal mcp|maintainer] [--mock-home]
  quackctl mcp-http [--bind 127.0.0.1:0] [--principal mcp|maintainer] [--mock-home]
  quackctl cameras <sources|list|test <id>|presets [list|save|delete]> [--config <path>]
  quackctl backup <keygen [--rotate]|hash|export|restore> [--state-dir <dir>] [--config <path>] [--out <file>] [--in <file>] [--key <recovery_key>] [--no-packs]
  quackctl live-spike [--model <id>] [--out-dir <path>]
  quackctl packs <sync-stock|stamp-stock|status> [--packs-dir <dir>] [--file <tar>] [--url <url>] [--sha256 <hex>] [--version <ver>] [--pack-count <n>] [--force] [--json]
  quackctl cast-satellite <status|launch|stop|keep> --host <lan-ip> [--port 8009] [--url <http://.../display>] [--pin-sha256 <hex>|--allow-unpinned-tofu] [--mute-mode require-muted|mute-before-cast|allow-audible-daytime] [--impatient] [--interval-secs 30] [--json]
  quackctl satellite-serve [--bind 0.0.0.0:8088] [--state-dir <dir>] [--name <label>] [--mdns-host <host>] [--weather-location <city>] [--cast-host <lan-ip> --cast-pin <hex> --cast-url <http://.../display>] [--mute-mode require-muted|mute-before-cast] [--cast-interval-secs 30]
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
        "health" => run_health_cli(&args[1..]),
        "packs" => run_packs_cli(&args[1..]).await,
        "cast-satellite" => run_cast_satellite_cli(&args[1..]).await,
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
        "satellite-serve" => run_satellite_serve_cli(&args[1..]).await,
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
    if var_lib.join(quack_agent::trace::VOICE_TRACES_FILE).exists()
        || var_lib.join(quack_agent::trace::WAKE_TELEMETRY_FILE).exists()
    {
        return var_lib;
    }
    default_data_dir()
}

fn format_traces_output(
    state_dir: &Path,
    last: usize,
    as_json: bool,
) -> Result<String, String> {
    let path = state_dir.join(quack_agent::trace::VOICE_TRACES_FILE);
    let traces = quack_agent::trace::TraceStore::load_jsonl(&path, last)?;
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
            "turn={} at={} sha={} status={} resumed={} lang={} ws={:?}ms eos={:?}ms audio={:?}ms total={:?}ms chunks=pre:{}/post:{} dup_suppressed={} dropped_pcm={} ws_close={:?} go_away={} err={:?}{} tools=[{}]\n",
            t.turn_id,
            t.started_at.to_rfc3339(),
            t.git_sha.as_deref().unwrap_or("-"),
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
    if has_flag(args, "--export-eval") {
        return Err(
            "`--export-eval` was removed; use `quackctl health --export-failures <dir>` instead"
                .to_string(),
        );
    }
    let state_dir = parse_flag(args, "--state-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_traces_state_dir);
    let last = parse_flag(args, "--last")
        .or_else(|| parse_flag(args, "--limit"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let as_json = has_flag(args, "--json");
    let rendered = format_traces_output(&state_dir, last, as_json)?;
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn parse_since_hours(raw: &str) -> Result<f64, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("missing --since duration (expected e.g. 24h, 6h, 30m, 7d)".into());
    }
    let hours = if let Some(h) = trimmed.strip_suffix('h') {
        h.trim().parse::<f64>().ok()
    } else if let Some(m) = trimmed.strip_suffix('m') {
        m.trim().parse::<f64>().ok().map(|v| v / 60.0)
    } else if let Some(d) = trimmed.strip_suffix('d') {
        d.trim().parse::<f64>().ok().map(|v| v * 24.0)
    } else {
        trimmed.parse::<f64>().ok()
    };
    match hours {
        Some(h) if h.is_finite() && h > 0.0 => Ok(h),
        _ => Err(format!(
            "invalid --since duration '{raw}' (expected e.g. 24h, 6h, 30m, 7d)"
        )),
    }
}

fn matches_sha_filter(record_sha: Option<&str>, filter: &str) -> bool {
    let want = filter.trim().to_ascii_lowercase();
    if want.is_empty() {
        return true;
    }
    let actual = record_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_ascii_lowercase();
    actual == want || actual.starts_with(&want)
}

fn format_health_human(scorecard: &HealthScorecard, exported: &[PathBuf]) -> String {
    let fmt_opt_u64 = |v: Option<u64>| v.map_or_else(|| "-".to_string(), |n| format!("{n}ms"));
    let fmt_opt_pct = |v: Option<f32>| v.map_or_else(|| "-".to_string(), |n| format!("{n:.1}%"));
    let fmt_opt_f32 = |v: Option<f32>| v.map_or_else(|| "-".to_string(), |n| format!("{n:+.3}"));

    let mut out = format!(
        "health: status={} window={:.1}h turns={} wakes={} non_prod_wakes={} faph={:.2}/h\n",
        scorecard.status,
        scorecard.window_hours,
        scorecard.total_turns,
        scorecard.total_wakes,
        scorecard.non_productive_wakes,
        scorecard.faph_proxy,
    );
    out.push_str(&format!(
        "  latency: ttfa_p50={} ttfa_p95={} wake_duty_p95={} adapt_min_neg_margin={}\n",
        fmt_opt_u64(scorecard.ttfa_p50_ms),
        fmt_opt_u64(scorecard.ttfa_p95_ms),
        fmt_opt_pct(scorecard.wake_eval_duty_p95_pct),
        fmt_opt_f32(scorecard.adapt_min_neg_margin),
    ));
    out.push_str(&format!(
        "  defects: self_echo={} dup_tts={} ooh_asr={} empty_said={} wedged={}(no_tx={}) pcm_drop={} pcm24k_zero={} overlap={} mic_during_sound={}\n",
        scorecard.self_echo_count,
        scorecard.duplicate_tts_count,
        scorecard.out_of_household_asr_count,
        scorecard.empty_said_reply_count,
        scorecard.wedged_resume_count,
        scorecard.wedged_resume_without_transcript_count,
        scorecard.pcm_dropped_total,
        scorecard.pcm24k_zero_dropout_count,
        scorecard.voice_sound_overlap_count,
        scorecard.mic_open_during_sound_count,
    ));
    out.push_str(&format!(
        "  barge_in: total={} local_retract={} premature_tc={}\n",
        scorecard.barge_in_count,
        scorecard.local_barge_in_retract_count,
        scorecard.premature_turn_complete_count,
    ));
    if !scorecard.tool_error_rates.is_empty() {
        let tools: Vec<String> = scorecard
            .tool_error_rates
            .iter()
            .map(|(name, rate)| {
                format!(
                    "{name}={}/{}({:.0}%)",
                    rate.errors,
                    rate.calls,
                    rate.error_rate * 100.0
                )
            })
            .collect();
        out.push_str(&format!("  tools: {}\n", tools.join(", ")));
    }
    if !scorecard.by_git_sha.is_empty() {
        let shas: Vec<String> = scorecard
            .by_git_sha
            .values()
            .map(|r| {
                format!(
                    "{}(status={} turns={} wakes={} hard={})",
                    r.git_sha,
                    r.status,
                    r.total_turns,
                    r.total_wakes,
                    r.hard_violations.len()
                )
            })
            .collect();
        out.push_str(&format!("  by_sha: {}\n", shas.join(", ")));
    }
    if !scorecard.hard_violations.is_empty() {
        out.push_str("  hard_violations:\n");
        for v in &scorecard.hard_violations {
            out.push_str(&format!(
                "    - [{}] count={} turns={:?} {}\n",
                v.code, v.count, v.sample_turn_ids, v.message
            ));
        }
    }
    if !scorecard.warnings.is_empty() {
        out.push_str("  warnings:\n");
        for w in &scorecard.warnings {
            out.push_str(&format!(
                "    - [{}] count={} turns={:?} {}\n",
                w.code, w.count, w.sample_turn_ids, w.message
            ));
        }
    }
    if !exported.is_empty() {
        out.push_str(&format!("  exported_fixtures: {}\n", exported.len()));
        for path in exported {
            out.push_str(&format!("    - {}\n", path.display()));
        }
    }
    out
}

fn evaluate_health_cli_report(
    state_dir: &Path,
    since_hours: f64,
    sha_filter: Option<&str>,
    as_json: bool,
    export_dir: Option<&Path>,
) -> Result<(HealthScorecard, String, Vec<PathBuf>), String> {
    let cutoff = Utc::now() - Duration::milliseconds((since_hours * 3_600_000.0).round() as i64);
    let traces_path = state_dir.join(quack_agent::trace::VOICE_TRACES_FILE);
    let wake_path = state_dir.join(quack_agent::trace::WAKE_TELEMETRY_FILE);

    let mut traces =
        quack_agent::trace::TraceStore::load_jsonl_with_rotated(&traces_path, Some(cutoff), 0)?;
    let mut wake_events = quack_agent::trace::WakeTelemetryStore::load_jsonl_with_rotated(
        &wake_path,
        Some(cutoff),
        0,
    )?;

    if let Some(sha) = sha_filter {
        traces.retain(|t| matches_sha_filter(t.git_sha.as_deref(), sha));
        wake_events.retain(|e| matches_sha_filter(e.git_sha.as_deref(), sha));
    }

    let scorecard = evaluate_health_window(&traces, &wake_events, None, since_hours);
    let exported = match export_dir {
        Some(dir) => export_failure_fixtures(&scorecard, &traces, dir)?,
        None => Vec::new(),
    };
    let rendered = if as_json {
        serde_json::to_string_pretty(&scorecard).unwrap()
    } else {
        format_health_human(&scorecard, &exported)
    };
    Ok((scorecard, rendered, exported))
}

fn run_health_cli(args: &[String]) -> Result<(), String> {
    let state_dir = match parse_flag(args, "--state-dir") {
        Some(p) if !p.starts_with("--") => PathBuf::from(p),
        _ if has_flag(args, "--state-dir") => {
            return Err("missing <dir> argument for --state-dir".into());
        }
        _ => default_traces_state_dir(),
    };
    let since_hours = match parse_flag(args, "--since") {
        Some(raw) if !raw.starts_with("--") => parse_since_hours(&raw)?,
        _ if has_flag(args, "--since") => {
            return Err("missing <hours>h argument for --since".into());
        }
        _ => 24.0,
    };
    let sha_filter = match parse_flag(args, "--sha") {
        Some(raw) if !raw.starts_with("--") => Some(raw),
        _ if has_flag(args, "--sha") => {
            return Err("missing <sha> argument for --sha".into());
        }
        _ => None,
    };
    let export_dir = match parse_flag(args, "--export-failures") {
        Some(raw) if !raw.starts_with("--") => Some(PathBuf::from(raw)),
        _ if has_flag(args, "--export-failures") => {
            return Err("missing <dir> argument for --export-failures".into());
        }
        _ => None,
    };
    let as_json = has_flag(args, "--json");
    let strict = has_flag(args, "--strict");

    let (scorecard, rendered, exported) = evaluate_health_cli_report(
        &state_dir,
        since_hours,
        sha_filter.as_deref(),
        as_json,
        export_dir.as_deref(),
    )?;
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    if as_json && let Some(dir) = export_dir.as_deref() {
        eprintln!(
            "exported {} failure fixture(s) to {}",
            exported.len(),
            dir.display()
        );
    }
    if strict && !scorecard.hard_violations.is_empty() {
        let codes: Vec<&str> = scorecard
            .hard_violations
            .iter()
            .map(|v| v.code.as_str())
            .collect();
        return Err(format!(
            "health check failed (--strict) with {} hard violation(s): {}",
            scorecard.hard_violations.len(),
            codes.join(", ")
        ));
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

async fn run_cast_satellite_cli(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: quackctl cast-satellite <status|launch|stop|keep> --host <lan-ip> [--port 8009] [--url <http://.../display>] [--pin-sha256 <hex>|--allow-unpinned-tofu] [--mute-mode require-muted|mute-before-cast|allow-audible-daytime] [--impatient] [--interval-secs 30] [--max-ticks <n>] [--json]";
    let sub = args.first().map(String::as_str).unwrap_or("");
    if !matches!(sub, "status" | "launch" | "stop" | "keep") {
        return Err(USAGE.to_string());
    }
    let rest = &args[1..];
    let as_json = has_flag(rest, "--json");
    let host_raw = parse_flag_strict(rest, "--host")?.ok_or_else(|| {
        "missing --host <lan-ip> (example: quackctl cast-satellite status --host 192.0.2.10 --json)"
            .to_string()
    })?;
    let host: std::net::IpAddr = host_raw
        .parse()
        .map_err(|e| format!("invalid --host '{host_raw}': {e}"))?;
    let port = parse_flag_strict(rest, "--port")?
        .map(|s| s.parse::<u16>().map_err(|e| format!("invalid --port '{s}': {e}")))
        .transpose()?
        .unwrap_or(DEFAULT_CAST_PORT);
    let pin = parse_flag_strict(rest, "--pin-sha256")?;
    let allow_tofu = has_flag(rest, "--allow-unpinned-tofu");
    let mode = match parse_flag_strict(rest, "--mute-mode")? {
        Some(raw) => SilentLaunchMode::parse_cli(&raw).ok_or_else(|| {
            format!(
                "invalid --mute-mode '{raw}' (expected require-muted|mute-before-cast|allow-audible-daytime)"
            )
        })?,
        None => SilentLaunchMode::RequireAlreadyMuted,
    };

    let mut cfg = CastSatelliteConfig::new(host);
    cfg.port = port;
    cfg.expected_cert_sha256 = pin;
    // Read-only `status` may discover the initial device fingerprint when unpinned; mutating
    // subcommands (`launch`, `stop`, `keep`) fail closed without `--pin-sha256` unless the user
    // explicitly opts into `--allow-unpinned-tofu`.
    cfg.allow_unpinned_tls = (sub == "status" && cfg.expected_cert_sha256.is_none()) || allow_tofu;
    cfg.validate().map_err(|e| e.to_string())?;

    match sub {
        "status" => {
            let mut client = CastSatelliteClient::connect(&cfg)
                .await
                .map_err(|e| e.to_string())?;
            let status = client.get_status().await.map_err(|e| e.to_string())?;
            let avail = client
                .get_app_availability(&[APP_ID_DASHCAST, APP_ID_BACKDROP])
                .await
                .map_err(|e| e.to_string())?;
            if as_json {
                let out = serde_json::to_string_pretty(&json!({
                    "status": status,
                    "availability": avail,
                }))
                .map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                let app_name = status
                    .primary_app()
                    .map(|a| a.display_name.as_str())
                    .unwrap_or("Idle");
                println!(
                    "cast-satellite: app={} muted={} volume={:.2} dashcast={} cert_sha256={}",
                    app_name,
                    status.volume_muted,
                    status.volume_level,
                    avail
                        .get(APP_ID_DASHCAST)
                        .map(String::as_str)
                        .unwrap_or("UNKNOWN"),
                    status.peer_cert_sha256,
                );
            }
            Ok(())
        }
        "launch" => {
            let url = parse_flag_strict(rest, "--url")?
                .ok_or_else(|| "missing --url <http://.../display>".to_string())?;
            validate_display_url(&url).map_err(|e| e.to_string())?;
            let force = !has_flag(rest, "--no-force");
            let mut client = CastSatelliteClient::connect(&cfg)
                .await
                .map_err(|e| e.to_string())?;
            let app = client
                .launch_dashcast_url(&url, force, mode)
                .await
                .map_err(|e| e.to_string())?;
            let safe_url = redact_url_for_log(&url);
            if as_json {
                let out = serde_json::to_string_pretty(&json!({
                    "launched": true,
                    "app": app,
                    "url": safe_url,
                    "force": force,
                    "peer_cert_sha256": client.peer_cert_sha256(),
                }))
                .map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                println!(
                    "cast-satellite: launched app={} session={} url={}",
                    app.display_name, app.session_id, safe_url
                );
            }
            Ok(())
        }
        "stop" => {
            let explicit_session = parse_flag_strict(rest, "--session-id")?;
            let stop_any = has_flag(rest, "--any-app");
            let mut client = CastSatelliteClient::connect(&cfg)
                .await
                .map_err(|e| e.to_string())?;
            let target_session = match explicit_session {
                Some(s) => Some(s),
                None => {
                    let st = client.get_status().await.map_err(|e| e.to_string())?;
                    st.applications
                        .into_iter()
                        .find(|a| {
                            if stop_any {
                                !a.is_idle_screen && a.app_id != APP_ID_BACKDROP
                            } else {
                                a.app_id == APP_ID_DASHCAST
                            }
                        })
                        .map(|a| a.session_id)
                }
            };
            let after = match target_session {
                Some(sid) => client
                    .stop_session(&sid)
                    .await
                    .map_err(|e| e.to_string())?,
                None => client.get_status().await.map_err(|e| e.to_string())?,
            };
            if as_json {
                let out = serde_json::to_string_pretty(&after).map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                println!(
                    "cast-satellite: stopped; muted={} volume={:.2}",
                    after.volume_muted, after.volume_level
                );
            }
            Ok(())
        }
        "keep" => {
            let url = parse_flag_strict(rest, "--url")?
                .ok_or_else(|| "missing --url <http://.../display>".to_string())?;
            validate_display_url(&url).map_err(|e| e.to_string())?;
            let interval_secs = parse_flag_strict(rest, "--interval-secs")?
                .map(|s| s.parse::<u64>().map_err(|e| format!("invalid --interval-secs '{s}': {e}")))
                .transpose()?
                .unwrap_or(30)
                .clamp(5, 300);
            let patient = !has_flag(rest, "--impatient");
            let max_ticks = parse_flag_strict(rest, "--max-ticks")?
                .map(|s| s.parse::<u64>().map_err(|e| format!("invalid --max-ticks '{s}': {e}")))
                .transpose()?;
            let mut failures = 0u32;
            let mut last_launch: Option<std::time::Instant> = None;
            let mut tick_count = 0u64;
            loop {
                tick_count += 1;
                let tick_res: Result<(WatchdogAction, String), String> = async {
                    let mut client = CastSatelliteClient::connect(&cfg)
                        .await
                        .map_err(|e| e.to_string())?;
                    let observed_pin = client.peer_cert_sha256().to_string();
                    let st = client.get_status().await.map_err(|e| e.to_string())?;
                    let action = evaluate_watchdog_tick(
                        &st,
                        APP_ID_DASHCAST,
                        patient,
                        false,
                        last_launch.map(|t| t.elapsed()),
                        std::time::Duration::from_secs(DEFAULT_LAUNCH_GRACE_SECS),
                    );
                    if action == WatchdogAction::LaunchTarget {
                        client
                            .launch_dashcast_url(&url, true, mode)
                            .await
                            .map_err(|e| e.to_string())?;
                        last_launch = Some(std::time::Instant::now());
                    }
                    Ok((action, observed_pin))
                }
                .await;

                let wait = match tick_res {
                    Ok((action, observed_pin)) => {
                        failures = 0;
                        // TOFU-pin after the first successful connection so subsequent ticks fail
                        // closed on any certificate substitution.
                        if cfg.expected_cert_sha256.is_none() && observed_pin.len() == 64 {
                            cfg.expected_cert_sha256 = Some(observed_pin);
                            cfg.allow_unpinned_tls = false;
                        }
                        if as_json {
                            let out = serde_json::to_string(&json!({
                                "tick": tick_count,
                                "decision": action,
                            }))
                            .map_err(|e| e.to_string())?;
                            println!("{out}");
                        } else {
                            eprintln!("cast-satellite keep tick={tick_count}: {action:?}");
                        }
                        std::time::Duration::from_secs(interval_secs)
                    }
                    Err(err) => {
                        failures = failures.saturating_add(1);
                        let backoff = watchdog_retry_backoff(failures);
                        eprintln!(
                            "cast-satellite keep tick={tick_count} err={err} backoff={}s",
                            backoff.as_secs()
                        );
                        backoff
                    }
                };
                if max_ticks.is_some_and(|m| tick_count >= m) {
                    return Ok(());
                }
                tokio::time::sleep(wait).await;
            }
        }
        _ => Err(USAGE.to_string()),
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[derive(Debug, Clone)]
struct SatelliteServeArgs {
    bind_addr: String,
    state_dir: PathBuf,
    friendly_name: String,
    mdns_hostname: String,
    weather_location: Option<String>,
    cast: Option<(CastSatelliteConfig, String, SilentLaunchMode, u64, bool)>,
}

fn parse_satellite_serve_args(args: &[String]) -> Result<SatelliteServeArgs, String> {
    let bind_addr = parse_flag_strict(args, "--bind")?
        .or_else(|| env_nonempty("QUACK_BIND_ADDR"))
        .unwrap_or_else(|| "0.0.0.0:8088".to_string());
    let state_dir = parse_flag_strict(args, "--state-dir")?
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let friendly_name = parse_flag_strict(args, "--name")?
        .or_else(|| env_nonempty("QUACK_UNIT_NAME"))
        .unwrap_or_else(|| "Quack Satellite".to_string());
    let mdns_hostname = parse_flag_strict(args, "--mdns-host")?
        .or_else(|| env_nonempty("QUACK_MDNS_HOST"))
        .unwrap_or_else(|| "quack-satellite".to_string());
    let weather_location = parse_flag_strict(args, "--weather-location")?
        .or_else(|| env_nonempty("QUACK_WEATHER_LOCATION"));

    let cast_host_raw = parse_flag_strict(args, "--cast-host")?
        .or_else(|| env_nonempty("QUACK_CAST_HOST"));
    let cast = if let Some(host_raw) = cast_host_raw {
        let host: std::net::IpAddr = host_raw
            .parse()
            .map_err(|e| format!("invalid --cast-host '{host_raw}': {e}"))?;
        let port = parse_flag_strict(args, "--cast-port")?
            .or_else(|| env_nonempty("QUACK_CAST_PORT"))
            .map(|s| s.parse::<u16>().map_err(|e| format!("invalid --cast-port '{s}': {e}")))
            .transpose()?
            .unwrap_or(DEFAULT_CAST_PORT);
        let cast_pin_flag = parse_flag_strict(args, "--cast-pin")?;
        let pin_sha_flag = parse_flag_strict(args, "--pin-sha256")?;
        let pin = cast_pin_flag
            .or(pin_sha_flag)
            .or_else(|| env_nonempty("QUACK_CAST_PIN_SHA256"));
        let allow_tofu = has_flag(args, "--allow-unpinned-tofu");
        let url = parse_flag_strict(args, "--cast-url")?
            .or_else(|| env_nonempty("QUACK_CAST_URL"))
            .ok_or_else(|| "missing --cast-url (or QUACK_CAST_URL) when --cast-host is set".to_string())?;
        validate_display_url(&url).map_err(|e| e.to_string())?;
        let mode_raw = parse_flag_strict(args, "--mute-mode")?
            .or_else(|| env_nonempty("QUACK_CAST_MUTE_MODE"));
        let mode = match mode_raw {
            Some(raw) => match SilentLaunchMode::parse_cli(&raw) {
                Some(SilentLaunchMode::RequireAlreadyMuted) => SilentLaunchMode::RequireAlreadyMuted,
                Some(SilentLaunchMode::MuteBeforeCast) => {
                    if env_nonempty("TZ").is_none() {
                        return Err(
                            "mute-before-cast in satellite-serve requires an explicit TZ env var (e.g. TZ=Asia/Jerusalem) so quiet hours (20:00-09:00) match local household time"
                                .to_string(),
                        );
                    }
                    SilentLaunchMode::MuteBeforeCast
                }
                Some(SilentLaunchMode::AllowAudibleDaytime) | None => {
                    return Err(format!(
                        "invalid --mute-mode '{raw}' for satellite-serve (expected require-muted|mute-before-cast)"
                    ));
                }
            },
            None => SilentLaunchMode::RequireAlreadyMuted,
        };
        let interval_secs = parse_flag_strict(args, "--cast-interval-secs")?
            .or_else(|| env_nonempty("QUACK_CAST_INTERVAL_SECS"))
            .map(|s| {
                s.parse::<u64>()
                    .map_err(|e| format!("invalid --cast-interval-secs '{s}': {e}"))
            })
            .transpose()?
            .unwrap_or(30)
            .clamp(5, 300);
        let patient = !has_flag(args, "--impatient");

        let mut cfg = CastSatelliteConfig::new(host);
        cfg.port = port;
        cfg.expected_cert_sha256 = pin;
        cfg.allow_unpinned_tls = allow_tofu;
        cfg.validate().map_err(|e| e.to_string())?;
        Some((cfg, url, mode, interval_secs, patient))
    } else {
        None
    };

    Ok(SatelliteServeArgs {
        bind_addr,
        state_dir,
        friendly_name,
        mdns_hostname,
        weather_location,
        cast,
    })
}

async fn run_satellite_serve_cli(args: &[String]) -> Result<(), String> {
    let parsed = parse_satellite_serve_args(args)?;
    let rt = Arc::new(QuackRuntime::new(QuackRuntimeConfig::new(
        parsed.state_dir.join("runtime"),
    ))?);

    // Wire Open-Meteo auto-location weather provider + optional explicit city override so
    // headless satellite containers display live local weather without requiring API keys.
    rt.ctx
        .weather
        .add_fallback_provider(Arc::new(AutoLocationWeatherProvider::new(None, None)));
    if let Some(city) = parsed.weather_location.clone() {
        let rt_geo = Arc::clone(&rt);
        tokio::spawn(async move {
            match geocode_place(&city).await {
                Ok(place) => {
                    rt_geo.ctx.weather.set_home_override(Some(DiscoveredLocation {
                        latitude: place.latitude,
                        longitude: place.longitude,
                        location_name: place.name,
                        fahrenheit: false,
                    }));
                    let _ = rt_geo.ctx.weather.refresh().await;
                }
                Err(err) => {
                    tracing::warn!(
                        event = "satellite_weather_geocode_failed",
                        error = %err,
                        "failed to geocode configured satellite weather location"
                    );
                }
            }
        });
    }
    let rt_weather = Arc::clone(&rt);
    tokio::spawn(async move {
        loop {
            let _ = rt_weather.ctx.weather.refresh().await;
            tokio::time::sleep(std::time::Duration::from_secs(900)).await;
        }
    });

    let handle = start_companion_server(
        Arc::clone(&rt),
        CompanionConfig {
            bind_addr: parsed.bind_addr.clone(),
            friendly_name: parsed.friendly_name.clone(),
            mdns_hostname: parsed.mdns_hostname.clone(),
            state_dir: parsed.state_dir.join("companion"),
            ui_dirty: None,
        },
    )
    .await?;

    let cast_enabled = parsed.cast.is_some();
    tracing::info!(
        event = "satellite_serve_started",
        bind = %handle.local_addr(),
        cast_enabled,
        "quack satellite display server listening"
    );
    eprintln!(
        "quack-satellite listening on http://{} (cast_keeper={})",
        handle.local_addr(),
        cast_enabled
    );

    if let Some((mut cfg, base_url, mode, interval_secs, patient)) = parsed.cast {
        let cast_handle = handle.clone();
        let display_name = parsed.friendly_name.clone();
        tokio::spawn(async move {
            let mut failures = 0u32;
            let mut last_launch: Option<std::time::Instant> = None;
            loop {
                let tick_res: Result<(WatchdogAction, String), String> = async {
                    let mut client = CastSatelliteClient::connect(&cfg)
                        .await
                        .map_err(|e| e.to_string())?;
                    let observed_pin = client.peer_cert_sha256().to_string();
                    let st = client.get_status().await.map_err(|e| e.to_string())?;
                    let action = evaluate_watchdog_tick(
                        &st,
                        APP_ID_DASHCAST,
                        patient,
                        false,
                        last_launch.map(|t| t.elapsed()),
                        std::time::Duration::from_secs(DEFAULT_LAUNCH_GRACE_SECS),
                    );
                    if action == WatchdogAction::LaunchTarget {
                        // Pre-check 0 dB / quiet-hours safety BEFORE minting a single-use nonce so
                        // blocked quiet-hours ticks never churn or evict active nonces.
                        let local_hour = chrono::Local::now().hour();
                        evaluate_audio_safety(mode, &st, local_hour).map_err(|e| e.to_string())?;
                        let nonce =
                            cast_handle.mint_display_bootstrap_nonce(&display_name, Some(cfg.host))?;
                        let base_no_frag = base_url.split('#').next().unwrap_or(&base_url);
                        let launch_url = format!("{base_no_frag}#bootstrap={nonce}");
                        client
                            .launch_dashcast_url_at_hour(&launch_url, true, mode, local_hour)
                            .await
                            .map_err(|e| e.to_string())?;
                        last_launch = Some(std::time::Instant::now());
                    }
                    Ok((action, observed_pin))
                }
                .await;

                let wait = match tick_res {
                    Ok((action, observed_pin)) => {
                        failures = 0;
                        if cfg.expected_cert_sha256.is_none() && observed_pin.len() == 64 {
                            cfg.expected_cert_sha256 = Some(observed_pin);
                            cfg.allow_unpinned_tls = false;
                        }
                        tracing::info!(
                            event = "satellite_cast_keeper_tick",
                            action = ?action,
                            "cast keeper tick completed"
                        );
                        std::time::Duration::from_secs(interval_secs)
                    }
                    Err(err) => {
                        failures = failures.saturating_add(1);
                        let backoff = watchdog_retry_backoff(failures);
                        tracing::warn!(
                            event = "satellite_cast_keeper_error",
                            backoff_secs = backoff.as_secs(),
                            error = %err,
                            "cast keeper tick failed"
                        );
                        backoff
                    }
                };
                tokio::time::sleep(wait).await;
            }
        });
    }

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|e| format!("register SIGTERM handler: {e}"))?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    handle.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::trace::{
        ActiveTurnTimer, ToolTraceEntry, TraceStore, TranscriptClass, VOICE_TRACES_FILE,
        WAKE_TELEMETRY_FILE, WakeTelemetryEvent, WakeTelemetryStore,
    };
    use tempfile::tempdir;

    #[test]
    fn traces_cli_formats_json_and_text_without_legacy_export_eval() {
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

        let json_out = format_traces_output(dir.path(), 5, true).unwrap();
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["count"], 1);
        assert_eq!(parsed["traces"][0]["turn_id"], 42);
        assert_eq!(parsed["traces"][0]["duplicate_leadin_suppressed"], true);
        assert_eq!(parsed["traces"][0]["tools"][0]["action_summary"], "play");

        let text_out = format_traces_output(dir.path(), 5, false).unwrap();
        assert!(text_out.contains("turn=42"));
        assert!(text_out.contains("dup_suppressed=true"));
        assert!(text_out.contains("sounds.play(play)=playing"));

        let err = run_traces_cli(&["--export-eval".to_string()]).unwrap_err();
        assert!(err.contains("quackctl health --export-failures"));
    }

    #[test]
    fn health_cli_loads_rotated_files_filters_sha_exports_fixtures_and_strict_fails() {
        let dir = tempdir().unwrap();
        let traces_path = dir.path().join(VOICE_TRACES_FILE);
        let wake_path = dir.path().join(WAKE_TELEMETRY_FILE);
        let trace_store = TraceStore::open_jsonl(&traces_path, 200);
        let wake_store = WakeTelemetryStore::open_jsonl(&wake_path, 200);

        // Write one older rotated daily trace from 2 hours ago on good SHA.
        let mut t_good = ActiveTurnTimer::start(10, 1);
        t_good.trace.started_at = Utc::now() - Duration::hours(2);
        t_good.trace.git_sha = Some("good11112222".into());
        t_good.trace.trigger = Some("wake".into());
        t_good.trace.saw_input_transcript = true;
        t_good.trace.input_transcript_class = Some(TranscriptClass::En);
        t_good.trace.output_transcript_class = Some(TranscriptClass::En);
        t_good.trace.first_audio_ms = Some(550);
        trace_store.push(t_good.finish("ok"));

        // Write a failing trace + high wake eval duty on bad SHA.
        let mut t_bad = ActiveTurnTimer::start(11, 2);
        t_bad.trace.started_at = Utc::now() - Duration::minutes(10);
        t_bad.trace.git_sha = Some("deadbeef9999".into());
        t_bad.trace.self_echo_ratio = Some(0.95);
        t_bad.trace.duplicate_tts_phrase = true;
        t_bad.trace.saw_input_transcript = true;
        trace_store.push(t_bad.finish("ok"));

        let mut wake_ev = WakeTelemetryEvent::new("wake_rollup");
        wake_ev.recorded_at = Utc::now() - Duration::minutes(5);
        wake_ev.git_sha = Some("deadbeef9999".into());
        wake_ev.eval_duty_pct = Some(72.0);
        wake_ev.adapt_max_neg_margin = Some(0.01);
        wake_store.push(wake_ev);

        // 1. Overall 24h JSON report merges without duplicates and flags hard violations.
        let export_dir = dir.path().join("fixtures");
        let (scorecard, json_out, exported) =
            evaluate_health_cli_report(dir.path(), 24.0, None, true, Some(&export_dir)).unwrap();
        let parsed: HealthScorecard = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed.total_turns, 2);
        assert_eq!(parsed.status, "fail");
        assert_eq!(scorecard.self_echo_count, 1);
        assert_eq!(scorecard.duplicate_tts_count, 1);
        assert_eq!(scorecard.wake_eval_duty_p95_pct, Some(72.0));
        assert_eq!(scorecard.adapt_min_neg_margin, Some(0.01));
        assert_eq!(exported.len(), scorecard.hard_violations.len());
        assert!(exported.iter().all(|p| p.is_file()));

        // 2. `--sha good1111` prefix filter isolates the passing SHA.
        let (good_only, human_out, _) =
            evaluate_health_cli_report(dir.path(), 24.0, Some("good1111"), false, None).unwrap();
        assert_eq!(good_only.total_turns, 1);
        assert_eq!(good_only.status, "pass");
        assert!(good_only.hard_violations.is_empty());
        assert!(human_out.contains("status=pass"));

        // 3. `--strict` returns Err when hard violations exist, Ok when scoped to good SHA.
        let strict_fail = run_health_cli(&[
            "--state-dir".to_string(),
            dir.path().display().to_string(),
            "--since".to_string(),
            "24h".to_string(),
            "--json".to_string(),
            "--strict".to_string(),
        ]);
        assert!(strict_fail.is_err());

        let strict_pass = run_health_cli(&[
            "--state-dir".to_string(),
            dir.path().display().to_string(),
            "--since".to_string(),
            "24h".to_string(),
            "--sha".to_string(),
            "good1111".to_string(),
            "--strict".to_string(),
        ]);
        assert!(strict_pass.is_ok());

        // 4. Duration parsing checks.
        assert_eq!(parse_since_hours("24h").unwrap(), 24.0);
        assert_eq!(parse_since_hours("30m").unwrap(), 0.5);
        assert_eq!(parse_since_hours("7d").unwrap(), 168.0);
        assert!(parse_since_hours("0h").is_err());
        assert!(parse_since_hours("bogus").is_err());
    }

    #[tokio::test]
    async fn cast_satellite_cli_validates_subcommand_ssrf_pin_and_url() {
        let missing = run_cast_satellite_cli(&[]).await.unwrap_err();
        assert!(missing.contains("usage: quackctl cast-satellite"));

        let ssrf = run_cast_satellite_cli(&[
            "status".into(),
            "--host".into(),
            "8.8.8.8".into(),
        ])
        .await
        .unwrap_err();
        assert!(ssrf.contains("outside allowed private LAN"), "got: {ssrf}");

        let imds_ip = std::net::Ipv4Addr::new(169, 254, 169, 254).to_string();
        let imds = run_cast_satellite_cli(&[
            "status".into(),
            "--host".into(),
            imds_ip,
        ])
        .await
        .unwrap_err();
        assert!(imds.contains("outside allowed private LAN"), "got: {imds}");

        // Dangling --pin-sha256 without value MUST fail closed (never downgrade to unpinned).
        let dangling_pin = run_cast_satellite_cli(&[
            "status".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--pin-sha256".into(),
        ])
        .await
        .unwrap_err();
        assert!(dangling_pin.contains("missing value for --pin-sha256"), "got: {dangling_pin}");

        // Mutating launch without --pin-sha256 or --allow-unpinned-tofu MUST fail closed.
        let unpinned_launch = run_cast_satellite_cli(&[
            "launch".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--url".into(),
            "http://192.0.2.10:8080/display".into(),
        ])
        .await
        .unwrap_err();
        assert!(
            unpinned_launch.contains("unpinned Cast TLS connection blocked"),
            "got: {unpinned_launch}"
        );

        let bad_pin = run_cast_satellite_cli(&[
            "status".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--pin-sha256".into(),
            "not-a-sha256".into(),
        ])
        .await
        .unwrap_err();
        assert!(bad_pin.contains("invalid certificate SHA-256"), "got: {bad_pin}");

        let bad_mode = run_cast_satellite_cli(&[
            "status".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--mute-mode".into(),
            "loud".into(),
        ])
        .await
        .unwrap_err();
        assert!(bad_mode.contains("invalid --mute-mode"), "got: {bad_mode}");

        let bad_url = run_cast_satellite_cli(&[
            "launch".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--allow-unpinned-tofu".into(),
            "--url".into(),
            "javascript:alert(1)".into(),
        ])
        .await
        .unwrap_err();
        assert!(bad_url.contains("scheme must be http:// or https://"), "got: {bad_url}");

        // satellite-serve fails closed on unpinned cast-host or missing cast-url.
        let unpinned_serve = parse_satellite_serve_args(&[
            "--cast-host".into(),
            "127.0.0.1".into(),
            "--cast-url".into(),
            "http://192.0.2.10:8088/display".into(),
        ])
        .unwrap_err();
        assert!(
            unpinned_serve.contains("unpinned Cast TLS connection blocked"),
            "got: {unpinned_serve}"
        );

        let pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let ok_serve = parse_satellite_serve_args(&[
            "--bind".into(),
            "127.0.0.1:8088".into(),
            "--cast-host".into(),
            "127.0.0.1".into(),
            "--cast-pin".into(),
            pin.into(),
            "--cast-url".into(),
            "http://192.0.2.10:8088/display".into(),
            "--mute-mode".into(),
            "require-muted".into(),
        ])
        .unwrap();
        assert_eq!(ok_serve.bind_addr, "127.0.0.1:8088");
        assert!(ok_serve.cast.is_some());

        // Dangling --pin-sha256 must fail closed even in satellite-serve.
        let dangling_serve = parse_satellite_serve_args(&[
            "--cast-host".into(),
            "127.0.0.1".into(),
            "--cast-url".into(),
            "http://192.0.2.10:8088/display".into(),
            "--pin-sha256".into(),
        ])
        .unwrap_err();
        assert!(dangling_serve.contains("missing value for --pin-sha256"), "got: {dangling_serve}");

        // Audible daytime mode is disallowed on headless satellite-serve.
        let audible_serve = parse_satellite_serve_args(&[
            "--cast-host".into(),
            "127.0.0.1".into(),
            "--cast-pin".into(),
            pin.into(),
            "--cast-url".into(),
            "http://192.0.2.10:8088/display".into(),
            "--mute-mode".into(),
            "allow-audible-daytime".into(),
        ])
        .unwrap_err();
        assert!(audible_serve.contains("invalid --mute-mode"), "got: {audible_serve}");
    }
}
