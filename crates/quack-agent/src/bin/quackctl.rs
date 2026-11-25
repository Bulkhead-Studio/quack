// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! `quackctl` — Project Quack CLI for inspecting tools, running governed actions,
//! previewing prompts, reading turn traces, running golden evals, hosting inbound MCP
//! (stdio + Streamable HTTP), and running the silent Gemini Live validation spike.

use std::path::PathBuf;
use std::sync::Arc;

use quack_agent::eval::run_golden_eval;
use quack_agent::mcp_server::{bind_http, serve_http, serve_stdio};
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
  quackctl eval
  quackctl mcp-stdio [--principal mcp|maintainer] [--mock-home]
  quackctl mcp-http [--bind 127.0.0.1:0] [--principal mcp|maintainer] [--mock-home]
  quackctl live-spike [--model <id>] [--out-dir <path>]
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
        "eval" => match run_golden_eval().await {
            Ok(report) => {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                if report.failed == 0 {
                    Ok(())
                } else {
                    Err(format!("{} golden eval case(s) failed", report.failed))
                }
            }
            Err(e) => Err(e),
        },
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
        "live-spike" => {
            let api_key = std::env::var("GEMINI_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    "GEMINI_API_KEY not set in environment (pass --env-file /etc/home-companion/quack-secrets.env)"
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
