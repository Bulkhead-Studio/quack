// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Spec-compliant inbound JSON-RPC 2.0 MCP Server (stdio + Streamable HTTP).
//!
//! Speaks protocol versions `2025-11-25`, `2025-06-18`, and `2025-03-26`, extending the
//! lean pattern of `crates/brain/src/mcp.rs` with zero extra web-framework
//! bloat. Exposes Quack's exact unified Rust Tool Registry with caller principal enforcement
//! and Gemini-safe JSON schema verification.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::policy::CallerPrincipal;
use crate::tools::QuackRuntime;

pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_HTTP_BODY: usize = 1 << 20;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_JSONRPC_BATCH: usize = 32;
const MAX_CONCURRENT_HTTP_CONNS: usize = 32;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(15);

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
            if batch.len() > MAX_JSONRPC_BATCH {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": format!("batch exceeds max length of {MAX_JSONRPC_BATCH}"),
                    }
                }));
            }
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
    serve_http_with_options(runtime, principal, listener, allow_ips, None, loopback_tool).await
}

fn is_peer_allowed(peer_ip: IpAddr, allow_ips: &[IpAddr], has_bearer_token: bool) -> bool {
    if !allow_ips.is_empty() {
        allow_ips.contains(&peer_ip)
    } else {
        peer_ip.is_loopback() || has_bearer_token
    }
}

use crate::security::constant_time_eq;

pub async fn serve_http_with_options(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    listener: TcpListener,
    allow_ips: Vec<IpAddr>,
    bearer_token: Option<String>,
    loopback_tool: Option<LoopbackTool>,
) -> std::io::Result<()> {
    let bearer_token: Option<Arc<str>> = bearer_token
        .filter(|t| !t.trim().is_empty())
        .map(Arc::<str>::from);
    let listener_is_loopback = listener.local_addr().is_ok_and(|addr| addr.ip().is_loopback());
    let loopback_tool = loopback_tool.filter(|_| listener_is_loopback);
    let conn_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNS));
    loop {
        let (mut stream, peer) = listener.accept().await?;
        if !is_peer_allowed(peer.ip(), &allow_ips, bearer_token.is_some()) {
            continue;
        }
        let permit = match conn_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    write_http_response(&mut stream, "503 Service Unavailable", ""),
                )
                .await;
                continue;
            }
        };
        let rt = runtime.clone();
        let tool = loopback_tool.clone().filter(|_| peer.ip().is_loopback());
        let expected_bearer = bearer_token.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = handle_http_conn(
                rt,
                principal,
                stream,
                tool,
                listener_is_loopback,
                expected_bearer,
            )
            .await;
        });
    }
}

struct ParsedHttpRequest {
    method: String,
    qa_content_type: bool,
    body: Vec<u8>,
}

enum HttpReject {
    Close,
    Unauthorized,
    Status(&'static str, String),
}

fn is_valid_loopback_host(host_header: &str) -> bool {
    let h = host_header.trim();
    if h.is_empty() {
        return false;
    }
    let host_part = if let Some(rest) = h.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let after = &rest[end + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        if let Some(port_str) = after.strip_prefix(':')
            && (port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        &h[..=end + 1]
    } else {
        match h.rsplit_once(':') {
            Some((name, port_str)) => {
                if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                name
            }
            None => h,
        }
    };
    host_part.eq_ignore_ascii_case("localhost")
        || host_part == "127.0.0.1"
        || host_part == "[::1]"
}

async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Result<Option<String>, ()>> {
    let mut raw = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if raw.is_empty() {
                return Ok(Ok(None));
            }
            return Ok(Ok(Some(String::from_utf8_lossy(&raw).into_owned())));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if raw.len() + take > max_bytes {
                return Ok(Err(()));
            }
            raw.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Ok(Some(String::from_utf8_lossy(&raw).into_owned())));
        }
        let len = available.len();
        if raw.len() + len > max_bytes {
            return Ok(Err(()));
        }
        raw.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn read_http_request<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    listener_is_loopback: bool,
    expected_bearer: Option<&str>,
) -> Result<ParsedHttpRequest, HttpReject> {
    let mut remaining_hdr = MAX_HTTP_HEADER_BYTES;
    let req_line = match read_line_bounded(reader, remaining_hdr).await {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) | Err(_) => return Err(HttpReject::Close),
        Ok(Err(())) => {
            return Err(HttpReject::Status(
                "431 Request Header Fields Too Large",
                String::new(),
            ));
        }
    };
    remaining_hdr = remaining_hdr.saturating_sub(req_line.len());
    let method = req_line.split_whitespace().next().unwrap_or("").to_string();

    let mut content_length = 0usize;
    let mut chunked = false;
    let mut qa_content_type = false;
    let mut has_origin = false;
    let mut host_header: Option<String> = None;
    let mut duplicate_host = false;
    let mut auth_header: Option<String> = None;
    let mut duplicate_auth = false;
    let mut header_count = 0usize;

    loop {
        let hdr = match read_line_bounded(reader, remaining_hdr).await {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) | Err(_) => return Err(HttpReject::Close),
            Ok(Err(())) => {
                return Err(HttpReject::Status(
                    "431 Request Header Fields Too Large",
                    String::new(),
                ));
            }
        };
        remaining_hdr = remaining_hdr.saturating_sub(hdr.len());
        let trimmed = hdr.trim_end();
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HTTP_HEADERS {
            return Err(HttpReject::Status(
                "431 Request Header Fields Too Large",
                String::new(),
            ));
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "origin" => has_origin = true,
                "host" => {
                    if host_header.is_some() {
                        duplicate_host = true;
                    } else {
                        host_header = Some(v.trim().to_string());
                    }
                }
                "authorization" => {
                    if auth_header.is_some() {
                        duplicate_auth = true;
                    } else {
                        auth_header = Some(v.trim().to_string());
                    }
                }
                "content-type" => {
                    qa_content_type = v
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json");
                }
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                _ => {}
            }
        }
    }

    // Reject cross-origin browser requests (CSRF) and DNS-rebinding Host headers on loopback.
    if has_origin || duplicate_host {
        return Err(HttpReject::Status("403 Forbidden", String::new()));
    }
    if listener_is_loopback
        && host_header
            .as_deref()
            .is_some_and(|h| !is_valid_loopback_host(h))
    {
        return Err(HttpReject::Status("403 Forbidden", String::new()));
    }

    if let Some(expected) = expected_bearer {
        let authorized = !duplicate_auth
            && auth_header.as_deref().is_some_and(|raw| {
                raw.as_bytes()
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"bearer "))
                    && constant_time_eq(&raw.as_bytes()[7..], expected.as_bytes())
            });
        if !authorized {
            return Err(HttpReject::Unauthorized);
        }
    }

    if method != "POST" {
        return Err(HttpReject::Status("405 Method Not Allowed", String::new()));
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let size_line = match read_line_bounded(reader, 1024).await {
                Ok(Ok(Some(line))) => line,
                _ => return Err(HttpReject::Close),
            };
            let n = usize::from_str_radix(
                size_line.trim().split(';').next().unwrap_or("0"),
                16,
            )
            .unwrap_or(0);
            if n == 0 {
                let _ = read_line_bounded(reader, 1024).await;
                break;
            }
            if body.len().saturating_add(n) > MAX_HTTP_BODY {
                return Err(HttpReject::Status("413 Payload Too Large", String::new()));
            }
            let mut chunk = vec![0u8; n];
            if reader.read_exact(&mut chunk).await.is_err() {
                return Err(HttpReject::Close);
            }
            body.extend_from_slice(&chunk);
            if !matches!(read_line_bounded(reader, 1024).await, Ok(Ok(Some(_)))) {
                return Err(HttpReject::Close);
            }
        }
    } else if content_length > 0 {
        if content_length > MAX_HTTP_BODY {
            return Err(HttpReject::Status("413 Payload Too Large", String::new()));
        }
        body.resize(content_length, 0);
        if reader.read_exact(&mut body).await.is_err() {
            return Err(HttpReject::Close);
        }
    }

    Ok(ParsedHttpRequest {
        method,
        qa_content_type,
        body,
    })
}

async fn handle_http_conn(
    runtime: Arc<QuackRuntime>,
    principal: CallerPrincipal,
    stream: TcpStream,
    loopback_tool: Option<LoopbackTool>,
    listener_is_loopback: bool,
    expected_bearer: Option<Arc<str>>,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let parsed = match tokio::time::timeout(
        HTTP_IO_TIMEOUT,
        read_http_request(&mut reader, listener_is_loopback, expected_bearer.as_deref()),
    )
    .await
    {
        Ok(Ok(req)) => req,
        Ok(Err(HttpReject::Unauthorized)) => {
            return write_http_response_timed_with_headers(
                &mut write_half,
                "401 Unauthorized",
                "WWW-Authenticate: Bearer\r\n",
                "",
            )
            .await;
        }
        Ok(Err(HttpReject::Status(status, body))) => {
            return write_http_response_timed(&mut write_half, status, &body).await;
        }
        Ok(Err(HttpReject::Close)) | Err(_) => return Ok(()),
    };
    let _ = parsed.method;

    let payload: Value = match serde_json::from_slice(&parsed.body) {
        Ok(v) => v,
        Err(_) => {
            let e = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "parse error" }
            });
            return write_http_response_timed(&mut write_half, "400 Bad Request", &e.to_string())
                .await;
        }
    };

    let method = payload["method"].as_str();
    let name = payload["params"]["name"].as_str().unwrap_or("");
    let id = &payload["id"];
    let response = if let Some(tool) = loopback_tool.as_ref()
        && parsed.qa_content_type
        && method == Some("tools/call")
        && name.starts_with("qa.")
        && !id.is_null()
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
    } else if let Some(tool) = loopback_tool.as_ref()
        && parsed.qa_content_type
        && method == Some("tools/list")
        && !id.is_null()
    {
        let mut resp = handle_payload(&runtime, principal, &payload).await;
        if let Some(ref mut resp_val) = resp
            && let Some(tools) = resp_val
                .get_mut("result")
                .and_then(|r| r.get_mut("tools"))
                .and_then(Value::as_array_mut)
            && let Ok(Value::Array(qa_tools)) = tool("qa.tools_list".to_string(), json!({})).await
        {
            let mut seen: std::collections::HashSet<String> = tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
                .collect();
            for entry in qa_tools {
                if let Some(tname) = entry.get("name").and_then(Value::as_str)
                    && seen.insert(tname.to_string())
                {
                    tools.push(entry);
                }
            }
        }
        resp
    } else {
        handle_payload(&runtime, principal, &payload).await
    };
    match response {
        Some(v) => write_http_response_timed(&mut write_half, "200 OK", &v.to_string()).await,
        None => write_http_response_timed(&mut write_half, "202 Accepted", "").await,
    }
}

async fn write_http_response_timed<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    write_http_response_timed_with_headers(w, status, "", body).await
}

async fn write_http_response_timed_with_headers<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    extra_headers: &str,
    body: &str,
) -> std::io::Result<()> {
    match tokio::time::timeout(
        HTTP_IO_TIMEOUT,
        write_http_response_with_headers(w, status, extra_headers, body),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "HTTP response write timed out",
        )),
    }
}

async fn write_http_response<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    write_http_response_with_headers(w, status, "", body).await
}

async fn write_http_response_with_headers<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    extra_headers: &str,
    body: &str,
) -> std::io::Result<()> {
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\n{extra_headers}{ctype}X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        for principal in [CallerPrincipal::MaintainerCli, CallerPrincipal::ExternalMcp] {
            for tool in rt.list_tools(principal) {
                if let Some(schema) = tool.parameters_schema() {
                    assert_gemini_safe_schema(&schema, tool.name(), true)
                        .unwrap_or_else(|e| panic!("schema check failed for {}: {e}", tool.name()));
                }
            }
        }
    }

    #[tokio::test]
    async fn stdio_and_streamable_http_roundtrip() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

        // 0. Default ReadOnly ExternalMcp exposes `screen.look` + read-only queries and denies `sounds.play`.
        let ro_list = handle_message(
            &rt,
            CallerPrincipal::ExternalMcp,
            &json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/list" }),
        )
        .await
        .unwrap();
        let ro_names: Vec<&str> = ro_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(ro_names.contains(&"screen.look"));
        assert!(!ro_names.contains(&"screen.act"));
        assert!(!ro_names.contains(&"sounds.play"));
        let ro_denied = handle_message(
            &rt,
            CallerPrincipal::ExternalMcp,
            &json!({ "jsonrpc": "2.0", "id": 101, "method": "tools/call", "params": { "name": "sounds.play", "arguments": { "subject": "duck" } } }),
        )
        .await
        .unwrap();
        assert_eq!(ro_denied["result"]["isError"], true);
        assert_eq!(ro_denied["result"]["structuredContent"]["code"], "quack.policy.mcp_read_only");

        // 0b. `screen.look` over MCP returns redacted affordances on non-private surfaces and refuses private ones.
        rt.ctx.observe_screen(crate::screen_context::ScreenObservation::new(
            "apps",
            "",
            vec!["Weather".into()],
            Default::default(),
        ));
        let look_ok = handle_message(
            &rt,
            CallerPrincipal::ExternalMcp,
            &json!({ "jsonrpc": "2.0", "id": 102, "method": "tools/call", "params": { "name": "screen.look", "arguments": {} } }),
        )
        .await
        .unwrap();
        assert_eq!(look_ok["result"]["isError"], false);
        assert_eq!(look_ok["result"]["structuredContent"]["affordances"][0]["id"], "e1");
        rt.ctx.observe_screen(crate::screen_context::ScreenObservation::new(
            "clock",
            "photos",
            vec!["Secret".into()],
            Default::default(),
        ));
        let look_priv = handle_message(
            &rt,
            CallerPrincipal::ExternalMcp,
            &json!({ "jsonrpc": "2.0", "id": 103, "method": "tools/call", "params": { "name": "screen.look", "arguments": {} } }),
        )
        .await
        .unwrap();
        assert_eq!(look_priv["result"]["isError"], true);
        assert_eq!(look_priv["result"]["structuredContent"]["code"], "quack.screen.private_surface");

        // 1. Explicit opt-in scope enables `sounds.play` and `screen.act` for stdio/HTTP round-trip.
        rt.ctx.set_mcp_scope(crate::policy::McpClientScope::with_tools([
            "sounds.play",
            "screen.act",
        ]));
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
        let listed_names: Vec<&str> = lines[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(listed_names.contains(&"screen.look"));
        assert!(listed_names.contains(&"screen.act"));
        assert!(listed_names.contains(&"sounds.play"));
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

    async fn send_raw_http_request(addr: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut resp))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn http_rejects_dns_rebinding_host_csrf_origin_and_oversized_headers() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let (listener, addr) = bind_http("127.0.0.1:0").await.unwrap();
        let handle = tokio::spawn(async move {
            let _ = serve_http(rt, CallerPrincipal::ExternalMcp, listener, vec![]).await;
        });

        let list_body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

        // 1. DNS rebinding Host header on loopback -> 403 Forbidden
        let bad_host_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: attacker.example:8765\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list_body}",
            list_body.len()
        );
        let bad_host_resp = send_raw_http_request(addr, &bad_host_req).await;
        assert!(
            bad_host_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected Host rejection response: {bad_host_resp}"
        );

        // 2. Origin header on regular tools/list -> 403 Forbidden (CSRF defense)
        let origin_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list_body}",
            addr.port(),
            list_body.len()
        );
        let origin_resp = send_raw_http_request(addr, &origin_req).await;
        assert!(
            origin_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected Origin rejection response: {origin_resp}"
        );

        // 3. Valid Host: 127.0.0.1:<port> and Host: localhost:<port> without Origin -> 200 OK
        for valid_host in [
            format!("127.0.0.1:{}", addr.port()),
            format!("localhost:{}", addr.port()),
        ] {
            let ok_req = format!(
                "POST /mcp HTTP/1.1\r\nHost: {valid_host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list_body}",
                list_body.len()
            );
            let ok_resp = send_raw_http_request(addr, &ok_req).await;
            assert!(
                ok_resp.starts_with("HTTP/1.1 200 OK"),
                "expected 200 OK for Host {valid_host}, got: {ok_resp}"
            );
        }

        // 4. Oversized headers (>16 KiB) -> 431 Request Header Fields Too Large
        let big_hdr_val = "a".repeat(MAX_HTTP_HEADER_BYTES + 128);
        let big_hdr_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Pad: {big_hdr_val}\r\nContent-Length: 2\r\n\r\n{{}}",
            addr.port()
        );
        let big_hdr_resp = send_raw_http_request(addr, &big_hdr_req).await;
        assert!(
            big_hdr_resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large")
                || big_hdr_resp.is_empty(),
            "expected 431 or close for oversized headers, got: {big_hdr_resp}"
        );

        handle.abort();
    }

    #[test]
    fn is_peer_allowed_enforces_loopback_allowlist_and_bearer_guard() {
        let loopback_v4: IpAddr = "127.0.0.1".parse().unwrap();
        let loopback_v6: IpAddr = "::1".parse().unwrap();
        let lan_peer: IpAddr = "192.0.2.50".parse().unwrap();
        let other_lan: IpAddr = "192.0.2.99".parse().unwrap();

        // Empty allowlist and no bearer token: only loopback is allowed.
        assert!(is_peer_allowed(loopback_v4, &[], false));
        assert!(is_peer_allowed(loopback_v6, &[], false));
        assert!(!is_peer_allowed(lan_peer, &[], false));

        // Empty allowlist with bearer token: non-loopback peers can reach HTTP auth check.
        assert!(is_peer_allowed(lan_peer, &[], true));
        assert!(is_peer_allowed(loopback_v4, &[], true));

        // Explicit allowlist: only listed peers are allowed, regardless of bearer token.
        assert!(is_peer_allowed(lan_peer, &[lan_peer], false));
        assert!(!is_peer_allowed(other_lan, &[lan_peer], false));
        assert!(!is_peer_allowed(other_lan, &[lan_peer], true));
        assert!(!is_peer_allowed(loopback_v4, &[lan_peer], true));
    }

    #[tokio::test]
    async fn http_bearer_token_enforces_401_and_allows_matching_token() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let (listener, addr) = bind_http("127.0.0.1:0").await.unwrap();
        let handle = tokio::spawn(async move {
            let _ = serve_http_with_options(
                rt,
                CallerPrincipal::ExternalMcp,
                listener,
                vec![],
                Some("test-token".to_string()),
                None,
            )
            .await;
        });

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // 1. Missing Authorization header -> 401 Unauthorized with WWW-Authenticate: Bearer
        let no_auth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        let no_auth_resp = send_raw_http_request(addr, &no_auth_req).await;
        assert!(
            no_auth_resp.starts_with("HTTP/1.1 401 Unauthorized\r\n")
                && no_auth_resp.contains("WWW-Authenticate: Bearer\r\n"),
            "expected 401 with WWW-Authenticate: Bearer, got: {no_auth_resp}"
        );

        // 2. Wrong Bearer token -> 401 Unauthorized
        let bad_auth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer wrong-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        let bad_auth_resp = send_raw_http_request(addr, &bad_auth_req).await;
        assert!(
            bad_auth_resp.starts_with("HTTP/1.1 401 Unauthorized\r\n")
                && bad_auth_resp.contains("WWW-Authenticate: Bearer\r\n"),
            "expected 401 for wrong token, got: {bad_auth_resp}"
        );

        // 3. Duplicate Authorization headers -> 401 Unauthorized
        let dup_auth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer test-token\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        let dup_auth_resp = send_raw_http_request(addr, &dup_auth_req).await;
        assert!(
            dup_auth_resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "expected 401 for duplicate Authorization header, got: {dup_auth_resp}"
        );

        // 4. Matching Authorization: Bearer <token> (case-insensitive scheme) -> 200 OK
        let ok_auth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: bearer test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        let ok_auth_resp = send_raw_http_request(addr, &ok_auth_req).await;
        assert!(
            ok_auth_resp.starts_with("HTTP/1.1 200 OK\r\n"),
            "expected 200 OK for valid bearer token, got: {ok_auth_resp}"
        );
        assert!(ok_auth_resp.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(ok_auth_resp.contains("Cache-Control: no-store\r\n"));

        // 5. Multi-byte UTF-8 Authorization header crossing byte index 7 must return 401 without panicking.
        let utf8_auth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: aaaaaaé\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        let utf8_auth_resp = send_raw_http_request(addr, &utf8_auth_req).await;
        assert!(
            utf8_auth_resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "expected clean 401 for non-ASCII Authorization header, got: {utf8_auth_resp}"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn jsonrpc_batch_above_cap_returns_invalid_request() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

        let oversized: Vec<Value> = (0..=MAX_JSONRPC_BATCH)
            .map(|i| json!({ "jsonrpc": "2.0", "id": i, "method": "ping" }))
            .collect();
        let resp = handle_payload(&rt, CallerPrincipal::ExternalMcp, &Value::Array(oversized))
            .await
            .expect("oversized batch must return JSON-RPC error");
        assert_eq!(resp["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn loopback_qa_tools_list_exposed_only_when_loopback_tool_and_json_content_type() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

        let qa_tool: LoopbackTool = Arc::new(|name, _args| {
            Box::pin(async move {
                if name == "qa.tools_list" {
                    Ok(json!([
                        {
                            "name": "qa.snapshot",
                            "description": "QA snapshot",
                            "inputSchema": { "type": "object", "properties": {} },
                            "annotations": { "readOnlyHint": true }
                        },
                        {
                            "name": "qa.snapshot",
                            "description": "Duplicate entry must be deduped",
                            "inputSchema": { "type": "object", "properties": {} }
                        },
                        {
                            "name": "device.status",
                            "description": "Existing runtime tool must not be duplicated",
                            "inputSchema": { "type": "object", "properties": {} }
                        },
                        {
                            "name": "qa.audit_layout",
                            "description": "Layout audit",
                            "inputSchema": { "type": "object", "properties": {} },
                            "annotations": { "readOnlyHint": true }
                        }
                    ]))
                } else {
                    Err("unexpected".into())
                }
            })
        });

        // (a) Loopback + application/json + Some(loopback_tool) exposes qa.* tools deduplicated.
        let (listener_qa, addr_qa) = bind_http("127.0.0.1:0").await.unwrap();
        let rt_qa = rt.clone();
        let handle_qa = tokio::spawn(async move {
            let _ = serve_http_with_loopback_tool(
                rt_qa,
                CallerPrincipal::ExternalMcp,
                listener_qa,
                vec![],
                Some(qa_tool),
            )
            .await;
        });

        let list_body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let ok_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list_body}",
            addr_qa.port(),
            list_body.len()
        );
        let ok_resp = send_raw_http_request(addr_qa, &ok_req).await;
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{ok_resp}");
        let ok_body = ok_resp.split_once("\r\n\r\n").unwrap().1;
        let ok_json: Value = serde_json::from_str(ok_body).unwrap();
        let names: Vec<&str> = ok_json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"qa.snapshot"), "missing qa.snapshot: {names:?}");
        assert!(names.contains(&"qa.audit_layout"), "missing qa.audit_layout: {names:?}");
        assert_eq!(
            names.iter().filter(|&&n| n == "qa.snapshot").count(),
            1,
            "duplicate qa.snapshot must be deduplicated"
        );
        assert_eq!(
            names.iter().filter(|&&n| n == "device.status").count(),
            1,
            "existing runtime tool must not be duplicated"
        );

        // Non-application/json Content-Type must NOT expose qa.* tools.
        let non_json_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{list_body}",
            addr_qa.port(),
            list_body.len()
        );
        let non_json_resp = send_raw_http_request(addr_qa, &non_json_req).await;
        assert!(non_json_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{non_json_resp}");
        let non_json_body = non_json_resp.split_once("\r\n\r\n").unwrap().1;
        let non_json_val: Value = serde_json::from_str(non_json_body).unwrap();
        let non_json_names: Vec<&str> = non_json_val["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            !non_json_names.iter().any(|n| n.starts_with("qa.")),
            "non-JSON content-type must never expose qa.* tools: {non_json_names:?}"
        );
        handle_qa.abort();

        // (b) Negative control: loopback_tool = None must NOT expose qa.* tools.
        let (listener_none, addr_none) = bind_http("127.0.0.1:0").await.unwrap();
        let handle_none = tokio::spawn(async move {
            let _ = serve_http_with_loopback_tool(
                rt,
                CallerPrincipal::ExternalMcp,
                listener_none,
                vec![],
                None,
            )
            .await;
        });
        let none_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list_body}",
            addr_none.port(),
            list_body.len()
        );
        let none_resp = send_raw_http_request(addr_none, &none_req).await;
        assert!(none_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{none_resp}");
        let none_body = none_resp.split_once("\r\n\r\n").unwrap().1;
        let none_json: Value = serde_json::from_str(none_body).unwrap();
        let none_names: Vec<&str> = none_json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            !none_names.iter().any(|n| n.starts_with("qa.")),
            "loopback_tool=None must never expose qa.* tools: {none_names:?}"
        );
        handle_none.abort();
    }
}
