// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Spec-compliant inbound JSON-RPC 2.0 MCP Server (stdio + Streamable HTTP).
//!
//! Speaks protocol versions `2025-11-25`, `2025-06-18`, and `2025-03-26`, extending the
//! lean pattern of `crates/brain/src/mcp.rs` with zero extra web-framework
//! bloat. Exposes Quack's exact unified Rust Tool Registry with caller principal enforcement
//! and Gemini-safe JSON schema verification.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::policy::CallerPrincipal;
use crate::tools::QuackRuntime;

pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_HTTP_BODY: usize = 1 << 20;

/// Process one JSON-RPC 2.0 MCP message. Returns `None` for notifications.
pub async fn handle_message(
    runtime: &QuackRuntime,
    principal: CallerPrincipal,
    msg: &Value,
) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications (e.g. notifications/initialized) get no response
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let ok = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let err = |code: i64, message: &str| {
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    };

    Some(match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = MCP_PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .copied()
                .unwrap_or(MCP_PROTOCOL_VERSIONS[0]);
            ok(json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "quack-agent",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "Project Quack typed Rust Tools (App, Tool, Pack, Integration).",
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => {
            let tools: Vec<Value> = runtime
                .list_tools(principal)
                .into_iter()
                .map(|t| {
                    let schema = t
                        .parameters_schema()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    let mut entry = json!({
                        "name": t.name(),
                        "description": t.description(),
                        "inputSchema": schema,
                    });
                    if t.is_read_only() {
                        entry["annotations"] = json!({ "readOnlyHint": true });
                    }
                    entry
                })
                .collect();
            ok(json!({ "tools": tools }))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(err(-32602, "missing params.name"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = runtime.invoke(principal, name, args).await;
            let text = match &res.output {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": res.output,
                "isError": !res.ok,
            }))
        }
        _ => err(-32601, "method not found"),
    })
}

/// Process a JSON-RPC message or batch array.
pub async fn handle_payload(
    runtime: &QuackRuntime,
    principal: CallerPrincipal,
    payload: &Value,
) -> Option<Value> {
    match payload {
        Value::Array(batch) => {
            let mut answers = Vec::new();
            for item in batch {
                if let Some(ans) = handle_message(runtime, principal, item).await {
                    answers.push(ans);
                }
            }
            (!answers.is_empty()).then_some(Value::Array(answers))
        }
        single => handle_message(runtime, principal, single).await,
    }
}

/// Validate that a JSON Schema is Gemini-safe:
/// - No empty string enum values
/// - No empty enum arrays
/// - No nested `"type": "object"` without non-empty `"properties"`
pub fn assert_gemini_safe_schema(schema: &Value, path: &str, top_level: bool) -> Result<(), String> {
    if let Some(e) = schema.get("enum").and_then(Value::as_array) {
        if e.is_empty() {
            return Err(format!("{path}: empty enum array"));
        }
        if e.iter().any(|x| x.as_str() == Some("")) {
            return Err(format!("{path}: empty enum value"));
        }
    }
    if schema.get("type").and_then(Value::as_str) == Some("object") && !top_level {
        let has_props = schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| !p.is_empty());
        if !has_props {
            return Err(format!("{path}: nested object without properties"));
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, sub) in props {
            assert_gemini_safe_schema(sub, &format!("{path}.{k}"), false)?;
        }
    }
    if let Some(items) = schema.get("items") {
        assert_gemini_safe_schema(items, &format!("{path}[]"), false)?;
    }
    Ok(())
}

/// Serve MCP over newline-delimited JSON-RPC stdio (used by `quackctl mcp-stdio`).
pub async fn serve_stdio<R, W>(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_payload(&runtime, principal, &msg).await,
            Err(_) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "parse error" }
            })),
        };
        if let Some(resp) = response {
            let out = format!("{resp}\n");
            writer.write_all(out.as_bytes()).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

/// Bind a Streamable HTTP MCP listener (supports `127.0.0.1:0` for ephemeral test ports).
pub async fn bind_http(bind_addr: &str) -> std::io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    Ok((listener, local_addr))
}

/// Serve Streamable HTTP MCP requests until the listener fails or task is aborted.
pub type LoopbackTool = Arc<
    dyn Fn(String, Value) -> std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>
        + Send + Sync,
>;

pub async fn serve_http(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    listener: TcpListener,
    allow_ips: Vec<IpAddr>,
) -> std::io::Result<()> {
    serve_http_with_loopback_tool(runtime, principal, listener, allow_ips, None).await
}

pub async fn serve_http_with_loopback_tool(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    listener: TcpListener,
    allow_ips: Vec<IpAddr>,
    loopback_tool: Option<LoopbackTool>,
) -> std::io::Result<()> {
    let loopback_tool = loopback_tool.filter(|_| {
        listener.local_addr().is_ok_and(|addr| addr.ip().is_loopback())
    });
    loop {
        let (stream, peer) = listener.accept().await?;
        if !allow_ips.is_empty() && !allow_ips.contains(&peer.ip()) {
            continue;
        }
        let rt = runtime.clone();
        let tool = loopback_tool.clone().filter(|_| peer.ip().is_loopback());
        tokio::spawn(async move {
            let _ = handle_http_conn(rt, principal, stream, tool).await;
        });
    }
}

async fn handle_http_conn(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    stream: TcpStream,
    loopback_tool: Option<LoopbackTool>,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await? == 0 {
        return Ok(());
    }
    let method = req_line.split_whitespace().next().unwrap_or("");
    let mut content_length = 0usize;
    let mut chunked = false;
    let mut qa_content_type = false;
    let mut has_origin = false;

    loop {
        let mut hdr = String::new();
        if reader.read_line(&mut hdr).await? == 0 {
            return Ok(());
        }
        let trimmed = hdr.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "origin" => has_origin = true,
                "content-type" => {
                    qa_content_type = v.split(';').next().unwrap_or("").trim()
                        .eq_ignore_ascii_case("application/json");
                }
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                _ => {}
            }
        }
    }

    if method != "POST" {
        return write_http_response(&mut write_half, "405 Method Not Allowed", "").await;
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line).await?;
            let n = usize::from_str_radix(
                size_line.trim().split(';').next().unwrap_or("0"),
                16,
            )
            .unwrap_or(0);
            if n == 0 || body.len() + n > MAX_HTTP_BODY {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer).await;
                break;
            }
            let mut chunk = vec![0u8; n];
            reader.read_exact(&mut chunk).await?;
            body.extend_from_slice(&chunk);
            let mut crlf = String::new();
            reader.read_line(&mut crlf).await?;
        }
    } else if content_length > 0 {
        if content_length > MAX_HTTP_BODY {
            return write_http_response(&mut write_half, "413 Payload Too Large", "").await;
        }
        body.resize(content_length, 0);
        reader.read_exact(&mut body).await?;
    }

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            let e = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "parse error" }
            });
            return write_http_response(&mut write_half, "400 Bad Request", &e.to_string()).await;
        }
    };

    let method = payload["method"].as_str();
    let name = payload["params"]["name"].as_str().unwrap_or("");
    let id = &payload["id"];
    let response = if let Some(tool) = loopback_tool
        && qa_content_type && !has_origin
        && method == Some("tools/call") && name.starts_with("qa.") && !id.is_null()
    {
        let (value, error) = match tool(name.to_string(), payload["params"]["arguments"].clone()).await {
            Ok(value) => (value, false),
            Err(error) => (json!({"error": error}), true),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": {
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
            "isError": error,
        }}))
    } else {
        handle_payload(&runtime, principal, &payload).await
    };
    match response {
        Some(v) => write_http_response(&mut write_half, "200 OK", &v.to_string()).await,
        None => write_http_response(&mut write_half, "202 Accepted", "").await,
    }
}

async fn write_http_response<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\n{ctype}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    w.write_all(resp.as_bytes()).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::MockHomeAdapter;
    use crate::tools::QuackRuntimeConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn all_tool_schemas_are_gemini_safe() {
        let dir = tempdir().unwrap();
        let mut cfg = QuackRuntimeConfig::new(dir.path());
        cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        let rt = QuackRuntime::new(cfg).unwrap();
        for tool in rt.list_tools(CallerPrincipal::ExternalMcp) {
            if let Some(schema) = tool.parameters_schema() {
                assert_gemini_safe_schema(&schema, tool.name(), true)
                    .unwrap_or_else(|e| panic!("schema check failed for {}: {e}", tool.name()));
            }
        }
    }

    #[tokio::test]
    async fn stdio_and_streamable_http_roundtrip() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

        // 1. Stdio round-trip (initialize + notifications/initialized + tools/list + tools/call)
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"sounds.play\",\"arguments\":{\"subject\":\"duck\"}}}\n",
        );
        let mut out = Vec::new();
        serve_stdio(rt.clone(), CallerPrincipal::ExternalMcp, input.as_bytes(), &mut out)
            .await
            .unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "notification must produce no response");
        assert_eq!(lines[0]["result"]["protocolVersion"], "2025-11-25");
        assert!(lines[1]["result"]["tools"].as_array().unwrap().len() >= 19);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert_eq!(lines[2]["result"]["structuredContent"]["status"], "playing");

        // 2. Streamable HTTP round-trip on 127.0.0.1:0
        let (listener, addr) = bind_http("127.0.0.1:0").await.unwrap();
        let srv_rt = rt.clone();
        let handle = tokio::spawn(async move {
            let _ = serve_http(srv_rt, CallerPrincipal::ExternalMcp, listener, vec![]).await;
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");
        let resp: Value = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": "device.status", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["structuredContent"]["active_app"], "sounds");

        // Notification returns 202 Accepted.
        let notif_status = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(notif_status.as_u16(), 202);

        handle.abort();
    }
}
