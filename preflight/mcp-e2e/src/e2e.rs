//! End-to-end driver for Go/No-Go #2.
//!
//! Everything here talks to real transports:
//! - Streamable HTTP: the probe server runs as a **separate OS process**
//!   (`--serve-http <profile>`) on an ephemeral loopback port; requests are real
//!   `reqwest` HTTP/1.1 requests (plus raw TCP for the Host-header case so the
//!   client cannot rewrite `Host`).
//! - stdio: the probe server runs as a **separate OS process** (`--stdio`) with
//!   piped stdin/stdout; frames are written and read as JSON lines.
//!
//! Negative cases are raw HTTP on purpose: they assert the wire status codes a
//! non-rmcp peer would observe, not what an rmcp client library tolerates.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, Context};
use rmcp::{
    model::{CallToolRequestParams, CallToolResult, ProtocolVersion as RmcpProtocolVersion},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, ConfigureCommandExt,
        StreamableHttpClientTransport, TokioChildProcess,
    },
    ClientLifecycleMode, ClientServiceExt,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::report::{CaseResult, Report};
use crate::server::{Profile, PROTOCOL_VERSION};

type Checker = fn(&HttpResp) -> Result<String, String>;

enum Expect {
    /// HTTP 200 + JSON body + a case-specific assertion.
    Ok(Checker),
    /// Exact HTTP status + JSON-RPC error code.
    StatusCode(u16, i64),
}

/// One HTTP response, decoded once so cases can inspect status/headers/body.
struct HttpResp {
    status: u16,
    json: Option<Value>,
    raw: String,
    headers: reqwest::header::HeaderMap,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    fn jsonrpc_error_code(&self) -> Option<i64> {
        self.json.as_ref()?.get("error")?.get("code")?.as_i64()
    }

    fn body_snippet(&self) -> Value {
        match &self.json {
            Some(value) => {
                let encoded = serde_json::to_string(value).unwrap_or_default();
                if encoded.len() <= 4000 {
                    value.clone()
                } else {
                    json!({ "truncated": truncate(&encoded, 4000) })
                }
            }
            None => json!({ "text": truncate(&self.raw, 800) }),
        }
    }
}

// ---------------------------------------------------------------------------
// Request bodies / headers for the 2026-07-28 stateless lifecycle
// ---------------------------------------------------------------------------

/// Per-request `_meta` required by SEP-2567 for the 2026-07-28 lifecycle.
/// Required keys: `io.modelcontextprotocol/protocolVersion` and
/// `io.modelcontextprotocol/clientCapabilities`.
fn meta_for(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {
            "name": "grain-e2e-driver",
            "version": "0.1.0"
        },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn discover_body(id: i64, meta: Option<Value>) -> Value {
    let params = match meta {
        Some(meta) => json!({ "_meta": meta }),
        None => json!({}),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "server/discover",
        "params": params
    })
}

fn tools_list_body(id: i64, meta: Option<Value>) -> Value {
    let params = match meta {
        Some(meta) => json!({ "_meta": meta }),
        None => json!({}),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/list",
        "params": params
    })
}

fn tools_call_body(id: i64, name: &str, arguments: Value, meta: Option<Value>) -> Value {
    let mut params = json!({ "name": name, "arguments": arguments });
    if let Some(meta) = meta {
        params["_meta"] = meta;
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": params
    })
}

const HEADER_PROTOCOL_VERSION: &str = "MCP-Protocol-Version";
const HEADER_MCP_METHOD: &str = "Mcp-Method";
const HEADER_MCP_NAME: &str = "Mcp-Name";

// ---------------------------------------------------------------------------
// Value-level checkers shared by HTTP and stdio
// ---------------------------------------------------------------------------

fn check_discover_value(value: &Value) -> Result<String, String> {
    if let Some(error) = value.get("error") {
        return Err(format!(
            "JSON-RPC error instead of discover result: {error}"
        ));
    }
    let result = value.get("result").ok_or("response has no `result`")?;
    if result.get("resultType").and_then(Value::as_str) != Some("complete") {
        return Err(format!("result.resultType is not \"complete\": {result}"));
    }
    let supported = result
        .get("supportedVersions")
        .and_then(Value::as_array)
        .ok_or("result.supportedVersions missing")?;
    if !supported
        .iter()
        .any(|version| version.as_str() == Some(PROTOCOL_VERSION))
    {
        return Err(format!(
            "{PROTOCOL_VERSION} not advertised in supportedVersions: {supported:?}"
        ));
    }
    let supported_json = serde_json::to_string(supported).unwrap_or_default();
    if result
        .get("capabilities")
        .and_then(|capabilities| capabilities.get("tools"))
        .is_none()
    {
        return Err("result.capabilities.tools missing".to_string());
    }
    let server_name = result
        .get("_meta")
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .and_then(|server_info| server_info.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("<missing>");
    Ok(format!(
        "resultType=complete supportedVersions={supported_json} capabilities.tools present serverInfo.name={server_name}"
    ))
}

fn check_tools_list_value(value: &Value) -> Result<String, String> {
    if let Some(error) = value.get("error") {
        return Err(format!(
            "JSON-RPC error instead of tools/list result: {error}"
        ));
    }
    let result = value.get("result").ok_or("response has no `result`")?;
    if result.get("resultType").and_then(Value::as_str) != Some("complete") {
        return Err(format!("result.resultType is not \"complete\": {result}"));
    }
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or("result.tools missing")?;
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    for required in ["echo", "add"] {
        if !names.contains(&required) {
            return Err(format!(
                "tool `{required}` missing from tools/list: {names:?}"
            ));
        }
    }
    for tool in tools {
        if tool.get("inputSchema").and_then(Value::as_object).is_none() {
            return Err(format!(
                "tool `{}` has no object inputSchema",
                tool.get("name").and_then(Value::as_str).unwrap_or("?")
            ));
        }
    }
    // 2026-07-28 requires cache hints on cacheable results (SEP-2549).
    let ttl = result.get("ttlMs").cloned().unwrap_or(Value::Null);
    let scope = result.get("cacheScope").cloned().unwrap_or(Value::Null);
    if ttl.is_null() || scope.is_null() {
        return Err(format!(
            "2026-07-28 tools/list result is missing cache hints: ttlMs={ttl} cacheScope={scope}"
        ));
    }
    Ok(format!(
        "resultType=complete tools={names:?} ttlMs={ttl} cacheScope={scope}"
    ))
}

fn check_call_result_common(value: &Value, expected_text: &str) -> Result<Value, String> {
    if let Some(error) = value.get("error") {
        return Err(format!(
            "JSON-RPC error instead of tools/call result: {error}"
        ));
    }
    let result = value.get("result").ok_or("response has no `result`")?;
    if result.get("isError").and_then(Value::as_bool) != Some(false) {
        return Err(format!(
            "tools/call isError is not false: {}",
            result.get("isError").cloned().unwrap_or(Value::Null)
        ));
    }
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .ok_or("result.content missing")?;
    let text = content
        .first()
        .and_then(|block| block.get("text"))
        .and_then(Value::as_str)
        .ok_or("result.content[0].text missing")?;
    if text != expected_text {
        return Err(format!(
            "content[0].text mismatch: expected {expected_text:?}, got {text:?}"
        ));
    }
    let structured = result
        .get("structuredContent")
        .ok_or("result.structuredContent missing")?;
    Ok(structured.clone())
}

fn check_echo_value(value: &Value) -> Result<String, String> {
    let structured = check_call_result_common(value, "hello grain")?;
    if structured.get("echo").and_then(Value::as_str) != Some("hello grain") {
        return Err(format!("structuredContent.echo mismatch: {structured}"));
    }
    Ok(format!(
        "isError=false content[0].text=\"hello grain\" structuredContent={structured}"
    ))
}

fn check_add_value(value: &Value) -> Result<String, String> {
    let structured = check_call_result_common(value, "5")?;
    if structured.get("sum").and_then(Value::as_i64) != Some(5) {
        return Err(format!("structuredContent.sum mismatch: {structured}"));
    }
    Ok(format!(
        "isError=false content[0].text=\"5\" structuredContent={structured} (2+3)"
    ))
}

fn ensure_no_session_header(resp: &HttpResp) -> Result<(), String> {
    if resp.header("mcp-session-id").is_some() {
        return Err(
            "response carried Mcp-Session-Id; the 2026-07-28 lifecycle must be stateless"
                .to_string(),
        );
    }
    Ok(())
}

fn http_check_discover(resp: &HttpResp) -> Result<String, String> {
    ensure_no_session_header(resp)?;
    let value = resp.json.as_ref().ok_or("response body is not JSON")?;
    let notes = check_discover_value(value)?;
    Ok(format!("{notes}; no Mcp-Session-Id header"))
}

fn http_check_tools_list(resp: &HttpResp) -> Result<String, String> {
    ensure_no_session_header(resp)?;
    let notes = check_tools_list_value(resp.json.as_ref().ok_or("response body is not JSON")?)?;
    Ok(format!("{notes}; no Mcp-Session-Id header"))
}

fn http_check_echo(resp: &HttpResp) -> Result<String, String> {
    ensure_no_session_header(resp)?;
    let notes = check_echo_value(resp.json.as_ref().ok_or("response body is not JSON")?)?;
    Ok(format!("{notes}; no Mcp-Session-Id header"))
}

fn http_check_add(resp: &HttpResp) -> Result<String, String> {
    ensure_no_session_header(resp)?;
    let notes = check_add_value(resp.json.as_ref().ok_or("response body is not JSON")?)?;
    Ok(format!("{notes}; no Mcp-Session-Id header"))
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

async fn send_post(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> anyhow::Result<HttpResp> {
    let mut builder = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(body);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = builder.send().await.context("POST failed")?;
    let status = response.status().as_u16();
    let headers_map = response.headers().clone();
    let raw = response.text().await.context("reading response body")?;
    let json = serde_json::from_str(&raw).ok();
    Ok(HttpResp {
        status,
        json,
        raw,
        headers: headers_map,
    })
}

async fn send_method(
    client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
) -> anyhow::Result<HttpResp> {
    let response = client
        .request(method, url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await
        .context("request failed")?;
    let status = response.status().as_u16();
    let headers_map = response.headers().clone();
    let raw = response.text().await.unwrap_or_default();
    let json = serde_json::from_str(&raw).ok();
    Ok(HttpResp {
        status,
        json,
        raw,
        headers: headers_map,
    })
}

fn request_headers_debug(headers: &[(&str, &str)]) -> Value {
    json!(headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect::<Vec<_>>())
}

#[allow(clippy::too_many_arguments)]
async fn http_case(
    client: &reqwest::Client,
    url: &str,
    id: &str,
    group: &str,
    name: &str,
    headers: &[(&str, &str)],
    body: Value,
    expect: Expect,
) -> CaseResult {
    let response = match send_post(client, url, headers, &body).await {
        Ok(response) => response,
        Err(error) => {
            return CaseResult::fail(
                id,
                group,
                name,
                None,
                format!("{error:#}"),
                "no HTTP response",
                json!({ "requestHeaders": request_headers_debug(headers), "requestBody": body }),
            )
        }
    };
    let status = response.status;
    let evidence = |extra: Value| {
        let mut map = json!({
            "httpStatus": status,
            "requestHeaders": request_headers_debug(headers),
            "requestBody": body,
            "responseBody": response.body_snippet(),
        });
        if let Value::Object(extra) = extra {
            if let Value::Object(base) = &mut map {
                base.extend(extra);
            }
        }
        map
    };

    match expect {
        Expect::Ok(check) => {
            if status != 200 {
                return CaseResult::fail(
                    id,
                    group,
                    name,
                    Some(status),
                    format!(
                        "expected HTTP 200, got {status}: {}",
                        truncate(&response.raw, 500)
                    ),
                    "unexpected status",
                    evidence(json!({})),
                );
            }
            match check(&response) {
                Ok(notes) => {
                    CaseResult::pass(id, group, name, Some(status), notes, evidence(json!({})))
                }
                Err(error) => CaseResult::fail(
                    id,
                    group,
                    name,
                    Some(status),
                    error,
                    "HTTP 200 but protocol assertion failed",
                    evidence(json!({})),
                ),
            }
        }
        Expect::StatusCode(code, jsonrpc_code) => {
            if status != code {
                return CaseResult::fail(
                    id,
                    group,
                    name,
                    Some(status),
                    format!(
                        "expected HTTP {code}, got {status}: {}",
                        truncate(&response.raw, 500)
                    ),
                    "unexpected status",
                    evidence(
                        json!({ "expectedHttpStatus": code, "expectedJsonRpcCode": jsonrpc_code }),
                    ),
                );
            }
            let actual_code = response.jsonrpc_error_code();
            if actual_code != Some(jsonrpc_code) {
                return CaseResult::fail(
                    id,
                    group,
                    name,
                    Some(status),
                    format!(
                        "expected JSON-RPC error code {jsonrpc_code}, got {actual_code:?}: {}",
                        truncate(&response.raw, 500)
                    ),
                    "unexpected JSON-RPC error code",
                    evidence(
                        json!({ "expectedHttpStatus": code, "expectedJsonRpcCode": jsonrpc_code, "actualJsonRpcCode": actual_code }),
                    ),
                );
            }
            CaseResult::pass(
                id,
                group,
                name,
                Some(status),
                format!("HTTP {status} + JSON-RPC error code {jsonrpc_code}"),
                evidence(
                    json!({ "expectedHttpStatus": code, "expectedJsonRpcCode": jsonrpc_code }),
                ),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Raw TCP: Host header validation (clients may rewrite Host, raw bytes will not)
// ---------------------------------------------------------------------------

fn raw_http_blocking(
    address: &str,
    host_header: &str,
    body: &Value,
) -> anyhow::Result<(u16, String)> {
    use std::io::{Read, Write};
    let body = serde_json::to_string(body)?;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{HEADER_PROTOCOL_VERSION}: {PROTOCOL_VERSION}\r\n{HEADER_MCP_METHOD}: server/discover\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = std::net::TcpStream::connect(address)
        .with_context(|| format!("raw TCP connect to {address}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer)?;
    let text = String::from_utf8_lossy(&buffer).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, text))
}

async fn raw_http(
    address: String,
    host_header: String,
    body: Value,
) -> anyhow::Result<(u16, String)> {
    tokio::task::spawn_blocking(move || raw_http_blocking(&address, &host_header, &body))
        .await
        .context("raw TCP task panicked")?
}

fn url_to_address(url: &str) -> String {
    url.trim_start_matches("http://")
        .trim_end_matches("/mcp")
        .to_string()
}

// ---------------------------------------------------------------------------
// Child servers
// ---------------------------------------------------------------------------

struct HttpChild {
    child: Child,
    pid: Option<u32>,
    url: String,
}

async fn spawn_http_child(profile: Profile) -> anyhow::Result<HttpChild> {
    let exe = std::env::current_exe().context("current_exe()")?;
    let mut command = Command::new(&exe);
    command
        .arg("--serve-http")
        .arg(profile.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning {exe:?} --serve-http {}", profile.as_str()))?;
    let pid = child.id();
    let stdout = child.stdout.take().context("child stdout handle")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(60), reader.read_line(&mut line))
        .await
        .context("timed out waiting for the HTTP server startup line")?
        .context("reading HTTP server startup line")?;
    if read == 0 {
        return Err(anyhow!(
            "HTTP server stdout closed before the startup line (stderr should explain why)"
        ));
    }
    let line = line.trim_end().to_string();
    let url = line
        .strip_prefix("GRAIN_E2E_LISTEN ")
        .map(str::to_owned)
        .ok_or_else(|| {
            anyhow!("unexpected startup line from probe server (stdout must stay clean): {line:?}")
        })?;
    Ok(HttpChild { child, pid, url })
}

async fn shutdown_http(mut child: HttpChild) {
    let _ = child.child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(10), child.child.wait()).await;
}

// ---------------------------------------------------------------------------
// HTTP suites
// ---------------------------------------------------------------------------

const DEFAULT_HTTP_CASE_NAMES: &[(&str, &str)] = &[
    (
        "http.discover",
        "server/discover over Streamable HTTP (2026-07-28 stateless)",
    ),
    (
        "http.tools_list",
        "tools/list over Streamable HTTP returns echo/add",
    ),
    (
        "http.tools_call_echo",
        "tools/call echo returns content + structuredContent",
    ),
    (
        "http.tools_call_add",
        "tools/call add returns content + structuredContent",
    ),
    (
        "http.err.missing_protocol_version",
        "missing MCP-Protocol-Version header is rejected (400 -32020)",
    ),
    (
        "http.err.missing_meta",
        "missing per-request _meta is rejected (400 -32602)",
    ),
    (
        "http.err.discover_missing_meta",
        "server/discover without _meta is rejected (400 -32602)",
    ),
    (
        "http.err.old_version_in_meta",
        "declared old protocol version in _meta is rejected (400 -32022)",
    ),
    (
        "http.compat.old_version_header_only",
        "old MCP-Protocol-Version header without _meta (documented fallback)",
    ),
    (
        "http.err.missing_mcp_method",
        "missing Mcp-Method header is rejected (400 -32020)",
    ),
    (
        "http.err.missing_mcp_name",
        "tools/call missing Mcp-Name is rejected (400 -32020)",
    ),
    (
        "http.err.mcp_name_mismatch",
        "tools/call mismatched Mcp-Name is rejected (400 -32020)",
    ),
    (
        "http.get_405",
        "GET /mcp is 405 (stateless, no event store)",
    ),
    (
        "http.delete_405",
        "DELETE /mcp is 405 (stateless, no event store)",
    ),
    (
        "http.host_forbidden",
        "Host outside allowed_hosts is rejected (403, raw TCP)",
    ),
    (
        "http.raw_host_allowed",
        "raw HTTP with allowed Host succeeds (positive control)",
    ),
];

const METADATA_HTTP_CASE_NAMES: &[(&str, &str)] = &[
    (
        "http.meta.full_ok",
        "stateless_protocol_metadata_required: full metadata succeeds",
    ),
    (
        "http.meta.missing_header",
        "stateless_protocol_metadata_required: missing header rejected (400 -32020)",
    ),
    (
        "http.meta.missing_meta_version",
        "stateless_protocol_metadata_required: missing _meta protocolVersion rejected (400 -32602)",
    ),
];

const STDIO_CASE_NAMES: &[(&str, &str)] = &[
    (
        "env.stdio_server",
        "stdio MCP server subprocess really starts",
    ),
    (
        "stdio.missing_meta_rejected",
        "stdio: pre-init request without _meta is rejected (-32602)",
    ),
    (
        "stdio.discover",
        "stdio: server/discover without initialize (2026-07-28)",
    ),
    ("stdio.tools_list", "stdio: tools/list without initialize"),
    ("stdio.tools_call", "stdio: tools/call without initialize"),
    (
        "stdio.frames_clean",
        "stdio: stdout carries only JSON-RPC frames, no log pollution",
    ),
    (
        "stdio.eof_exit",
        "stdio: closing stdin terminates the server with exit code 0",
    ),
];

const SDK_HTTP_CASE_NAMES: &[(&str, &str)] = &[
    (
        "sdk.http.happy_path",
        "rmcp client (Discover lifecycle) over Streamable HTTP: tools/list + tools/call",
    ),
    (
        "sdk.http.legacy_client_rejected",
        "rmcp legacy Initialize client is rejected over Streamable HTTP",
    ),
];

const SDK_STDIO_CASE_NAMES: &[(&str, &str)] = &[
    (
        "sdk.stdio.happy_path",
        "rmcp client (Discover lifecycle) over stdio child process: tools/list + tools/call",
    ),
    (
        "sdk.stdio.legacy_client_rejected",
        "rmcp legacy Initialize client is rejected over stdio",
    ),
];

fn push_skips(report: &mut Report, group: &str, names: &[(&str, &str)], reason: &str) {
    for (id, name) in names {
        report.push(CaseResult::skip(
            *id,
            group,
            *name,
            format!("not executed: {reason}"),
        ));
    }
}

async fn run_default_http_suite(client: &reqwest::Client, url: &str, report: &mut Report) {
    let group = "http";

    report.push(
        http_case(
            client,
            url,
            "http.discover",
            group,
            "server/discover over Streamable HTTP (2026-07-28 stateless)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "server/discover"),
            ],
            discover_body(1, Some(meta_for(PROTOCOL_VERSION))),
            Expect::Ok(http_check_discover),
        )
        .await,
    );

    report.push(
        http_case(
            client,
            url,
            "http.tools_list",
            group,
            "tools/list over Streamable HTTP returns echo/add",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/list"),
            ],
            tools_list_body(2, Some(meta_for(PROTOCOL_VERSION))),
            Expect::Ok(http_check_tools_list),
        )
        .await,
    );

    report.push(
        http_case(
            client,
            url,
            "http.tools_call_echo",
            group,
            "tools/call echo returns content + structuredContent",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/call"),
                (HEADER_MCP_NAME, "echo"),
            ],
            tools_call_body(
                3,
                "echo",
                json!({ "text": "hello grain" }),
                Some(meta_for(PROTOCOL_VERSION)),
            ),
            Expect::Ok(http_check_echo),
        )
        .await,
    );

    report.push(
        http_case(
            client,
            url,
            "http.tools_call_add",
            group,
            "tools/call add returns content + structuredContent",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/call"),
                (HEADER_MCP_NAME, "add"),
            ],
            tools_call_body(
                4,
                "add",
                json!({ "a": 2, "b": 3 }),
                Some(meta_for(PROTOCOL_VERSION)),
            ),
            Expect::Ok(http_check_add),
        )
        .await,
    );

    // (c) Missing `MCP-Protocol-Version` header while the body does carry
    // per-request `_meta`: the header/meta pair is inconsistent -> 400 -32020.
    report.push(
        http_case(
            client,
            url,
            "http.err.missing_protocol_version",
            group,
            "missing MCP-Protocol-Version header is rejected (400 -32020)",
            &[(HEADER_MCP_METHOD, "tools/list")],
            tools_list_body(102, Some(meta_for(PROTOCOL_VERSION))),
            Expect::StatusCode(400, -32020),
        )
        .await,
    );

    // (c) Missing per-request `_meta` on a 2026-07-28 request: rmcp requires
    // self-contained metadata -> 400 -32602.
    report.push(
        http_case(
            client,
            url,
            "http.err.missing_meta",
            group,
            "missing per-request _meta is rejected (400 -32602)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/list"),
            ],
            tools_list_body(103, None),
            Expect::StatusCode(400, -32602),
        )
        .await,
    );

    // `server/discover` itself requires complete inline metadata.
    report.push(
        http_case(
            client,
            url,
            "http.err.discover_missing_meta",
            group,
            "server/discover without _meta is rejected (400 -32602)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "server/discover"),
            ],
            discover_body(104, None),
            Expect::StatusCode(400, -32602),
        )
        .await,
    );

    // (c) Old version declared per-request: rejected by the handler because the
    // server advertises only 2026-07-28 -> -32022 / HTTP 400.
    report.push(
        http_case(
            client,
            url,
            "http.err.old_version_in_meta",
            group,
            "declared old protocol version in _meta is rejected (400 -32022)",
            &[
                (HEADER_PROTOCOL_VERSION, "2025-11-25"),
                (HEADER_MCP_METHOD, "tools/list"),
            ],
            tools_list_body(105, Some(meta_for("2025-11-25"))),
            Expect::StatusCode(400, -32022),
        )
        .await,
    );

    // (c) Old version *header only*, no `_meta`: rmcp classifies this as a
    // legacy request and serves it statelessly with a legacy-shaped result.
    // Assert that it is NOT negotiated as 2026-07-28 (no resultType/cache
    // hints) instead of pretending it must be a 400.
    let old_header_headers = [
        (HEADER_PROTOCOL_VERSION, "2025-11-25"),
        (HEADER_MCP_METHOD, "tools/list"),
    ];
    let old_header_body = tools_list_body(106, None);
    match send_post(client, url, &old_header_headers, &old_header_body).await {
        Ok(response) => {
            let status = response.status;
            let jsonrpc_code = response.jsonrpc_error_code();
            let negotiated_as_new = response
                .json
                .as_ref()
                .and_then(|value| value.get("result"))
                .map(|result| result.get("resultType").is_some() || result.get("ttlMs").is_some())
                .unwrap_or(false);
            let legacy_shaped = response
                .json
                .as_ref()
                .and_then(|value| value.get("result"))
                .map(|result| {
                    result.get("tools").is_some()
                        && result.get("resultType").is_none()
                        && result.get("ttlMs").is_none()
                })
                .unwrap_or(false);
            let evidence = json!({
                "httpStatus": status,
                "requestHeaders": request_headers_debug(&old_header_headers),
                "requestBody": old_header_body,
                "responseBody": response.body_snippet(),
                "jsonrpcErrorCode": jsonrpc_code,
            });
            if status == 400 && jsonrpc_code == Some(-32022) {
                report.push(CaseResult::pass(
                    "http.compat.old_version_header_only",
                    group,
                    "old MCP-Protocol-Version header without _meta is rejected (400 -32022)",
                    Some(status),
                    format!("HTTP 400 + JSON-RPC error {jsonrpc_code:?}"),
                    evidence,
                ));
            } else if status == 200 && legacy_shaped && !negotiated_as_new {
                report.push(CaseResult::pass(
                    "http.compat.old_version_header_only",
                    group,
                    "old MCP-Protocol-Version header without _meta: not negotiated as 2026-07-28",
                    Some(status),
                    "observed rmcp behavior: no 400. Request without per-request _meta falls back to the legacy stateless path and is answered with a legacy-shaped 200 (tools list, no resultType/ttlMs). This is rmcp's documented compatibility fallback; a strict 2026-07-28-only surface needs an application-layer version gate. Recorded as a deviation from the strict \"old header -> 400\" expectation, not as a 2026-07-28 acceptance.",
                    evidence,
                ));
            } else {
                report.push(CaseResult::fail(
                    "http.compat.old_version_header_only",
                    group,
                    "old MCP-Protocol-Version header without _meta: not negotiated as 2026-07-28",
                    Some(status),
                    format!(
                        "unexpected response: HTTP {status}, jsonrpcError={jsonrpc_code:?}, negotiated_as_2026_07_28={negotiated_as_new}, legacy_shaped={legacy_shaped}, body={}",
                        truncate(&response.raw, 500)
                    ),
                    "could not classify old-header behavior",
                    evidence,
                ));
            }
        }
        Err(error) => report.push(CaseResult::fail(
            "http.compat.old_version_header_only",
            group,
            "old MCP-Protocol-Version header without _meta: not negotiated as 2026-07-28",
            None,
            format!("{error:#}"),
            "no HTTP response",
            json!({}),
        )),
    }

    // SEP-2243: Mcp-Method is required for every 2026-07-28 request.
    report.push(
        http_case(
            client,
            url,
            "http.err.missing_mcp_method",
            group,
            "missing Mcp-Method header is rejected (400 -32020)",
            &[(HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION)],
            tools_list_body(107, Some(meta_for(PROTOCOL_VERSION))),
            Expect::StatusCode(400, -32020),
        )
        .await,
    );

    // SEP-2243: tools/call additionally requires Mcp-Name matching params.name.
    report.push(
        http_case(
            client,
            url,
            "http.err.missing_mcp_name",
            group,
            "tools/call missing Mcp-Name is rejected (400 -32020)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/call"),
            ],
            tools_call_body(
                108,
                "echo",
                json!({ "text": "x" }),
                Some(meta_for(PROTOCOL_VERSION)),
            ),
            Expect::StatusCode(400, -32020),
        )
        .await,
    );

    report.push(
        http_case(
            client,
            url,
            "http.err.mcp_name_mismatch",
            group,
            "tools/call mismatched Mcp-Name is rejected (400 -32020)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/call"),
                (HEADER_MCP_NAME, "add"),
            ],
            tools_call_body(
                109,
                "echo",
                json!({ "text": "x" }),
                Some(meta_for(PROTOCOL_VERSION)),
            ),
            Expect::StatusCode(400, -32020),
        )
        .await,
    );

    // (d) Stateless server without an event store must not offer GET/DELETE.
    match send_method(client, url, reqwest::Method::GET).await {
        Ok(response) => {
            let allow = response.header("allow").unwrap_or_default();
            let evidence = json!({
                "httpStatus": response.status,
                "allow": allow,
                "responseBody": response.body_snippet(),
            });
            if response.status == 405 && allow.to_ascii_uppercase().contains("POST") {
                report.push(CaseResult::pass(
                    "http.get_405",
                    group,
                    "GET /mcp is 405 (stateless, no event store)",
                    Some(response.status),
                    format!("HTTP 405, Allow: {allow}"),
                    evidence,
                ));
            } else {
                report.push(CaseResult::fail(
                    "http.get_405",
                    group,
                    "GET /mcp is 405 (stateless, no event store)",
                    Some(response.status),
                    format!(
                        "expected HTTP 405 with Allow containing POST, got HTTP {} Allow: {allow:?} body={}",
                        response.status,
                        truncate(&response.raw, 300)
                    ),
                    "unexpected GET behavior",
                    evidence,
                ));
            }
        }
        Err(error) => report.push(CaseResult::fail(
            "http.get_405",
            group,
            "GET /mcp is 405 (stateless, no event store)",
            None,
            format!("{error:#}"),
            "GET request failed",
            json!({}),
        )),
    }

    match send_method(client, url, reqwest::Method::DELETE).await {
        Ok(response) => {
            let allow = response.header("allow").unwrap_or_default();
            let evidence = json!({
                "httpStatus": response.status,
                "allow": allow,
                "responseBody": response.body_snippet(),
            });
            if response.status == 405 && allow.to_ascii_uppercase().contains("POST") {
                report.push(CaseResult::pass(
                    "http.delete_405",
                    group,
                    "DELETE /mcp is 405 (stateless, no event store)",
                    Some(response.status),
                    format!("HTTP 405, Allow: {allow}"),
                    evidence,
                ));
            } else {
                report.push(CaseResult::fail(
                    "http.delete_405",
                    group,
                    "DELETE /mcp is 405 (stateless, no event store)",
                    Some(response.status),
                    format!(
                        "expected HTTP 405 with Allow containing POST, got HTTP {} Allow: {allow:?} body={}",
                        response.status,
                        truncate(&response.raw, 300)
                    ),
                    "unexpected DELETE behavior",
                    evidence,
                ));
            }
        }
        Err(error) => report.push(CaseResult::fail(
            "http.delete_405",
            group,
            "DELETE /mcp is 405 (stateless, no event store)",
            None,
            format!("{error:#}"),
            "DELETE request failed",
            json!({}),
        )),
    }

    // (e) Host validation: raw TCP so the Host header cannot be rewritten.
    let address = url_to_address(url);
    let body = discover_body(7, Some(meta_for(PROTOCOL_VERSION)));
    match raw_http(address.clone(), "evil.local".to_string(), body.clone()).await {
        Ok((status, raw)) => {
            let evidence = json!({
                "httpStatus": status,
                "hostHeader": "evil.local",
                "responseBody": truncate(&raw, 600),
            });
            if status == 403 {
                report.push(CaseResult::pass(
                    "http.host_forbidden",
                    group,
                    "Host outside allowed_hosts is rejected (403, raw TCP)",
                    Some(status),
                    "raw HTTP/1.1 with `Host: evil.local` -> HTTP 403".to_string(),
                    evidence,
                ));
            } else {
                report.push(CaseResult::fail(
                    "http.host_forbidden",
                    group,
                    "Host outside allowed_hosts is rejected (403, raw TCP)",
                    Some(status),
                    format!(
                        "expected HTTP 403 for Host: evil.local, got {status}: {}",
                        truncate(&raw, 400)
                    ),
                    "host allowlist not enforced",
                    evidence,
                ));
            }
        }
        Err(error) => report.push(CaseResult::fail(
            "http.host_forbidden",
            group,
            "Host outside allowed_hosts is rejected (403, raw TCP)",
            None,
            format!("{error:#}"),
            "raw TCP request failed",
            json!({}),
        )),
    }

    // Positive control for the raw TCP path: an allowed Host must reach the
    // handler and return a real discover result (proves the 403 above is host
    // validation, not a malformed raw request).
    match raw_http(address, format!("127.0.0.1:{}", port_of(url)), body).await {
        Ok((status, raw)) => {
            let evidence = json!({
                "httpStatus": status,
                "hostHeader": format!("127.0.0.1:{}", port_of(url)),
                "responseBody": truncate(&raw, 800),
            });
            if status == 200 && raw.contains("\"resultType\":\"complete\"") {
                report.push(CaseResult::pass(
                    "http.raw_host_allowed",
                    group,
                    "raw HTTP with allowed Host succeeds (positive control)",
                    Some(status),
                    "raw HTTP/1.1 with an allowed Host -> HTTP 200 discover result".to_string(),
                    evidence,
                ));
            } else {
                report.push(CaseResult::fail(
                    "http.raw_host_allowed",
                    group,
                    "raw HTTP with allowed Host succeeds (positive control)",
                    Some(status),
                    format!(
                        "expected HTTP 200 JSON discover result, got {status}: {}",
                        truncate(&raw, 400)
                    ),
                    "positive control failed (raw request path or discover)",
                    evidence,
                ));
            }
        }
        Err(error) => report.push(CaseResult::fail(
            "http.raw_host_allowed",
            group,
            "raw HTTP with allowed Host succeeds (positive control)",
            None,
            format!("{error:#}"),
            "raw TCP request failed",
            json!({}),
        )),
    }
}

async fn run_metadata_http_suite(client: &reqwest::Client, url: &str, report: &mut Report) {
    let group = "http-metadata-required";

    // Happy path under the opt-in strict metadata mode.
    report.push(
        http_case(
            client,
            url,
            "http.meta.full_ok",
            group,
            "stateless_protocol_metadata_required: full metadata succeeds",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/list"),
            ],
            tools_list_body(201, Some(meta_for(PROTOCOL_VERSION))),
            Expect::Ok(http_check_tools_list),
        )
        .await,
    );

    // Missing `MCP-Protocol-Version` is rejected before dispatch (-32020).
    report.push(
        http_case(
            client,
            url,
            "http.meta.missing_header",
            group,
            "stateless_protocol_metadata_required: missing header rejected (400 -32020)",
            &[(HEADER_MCP_METHOD, "tools/list")],
            tools_list_body(202, Some(meta_for(PROTOCOL_VERSION))),
            Expect::StatusCode(400, -32020),
        )
        .await,
    );

    // Header present but per-request `_meta` lacks protocolVersion (-32602).
    let incomplete_meta = json!({
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    report.push(
        http_case(
            client,
            url,
            "http.meta.missing_meta_version",
            group,
            "stateless_protocol_metadata_required: missing _meta protocolVersion rejected (400 -32602)",
            &[
                (HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION),
                (HEADER_MCP_METHOD, "tools/list"),
            ],
            tools_list_body(203, Some(incomplete_meta)),
            Expect::StatusCode(400, -32602),
        )
        .await,
    );
}

// ---------------------------------------------------------------------------
// stdio suite (single subprocess, real pipes)
// ---------------------------------------------------------------------------

async fn stdio_roundtrip(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    message: &Value,
    captured: &mut Vec<String>,
) -> anyhow::Result<Value> {
    let line = serde_json::to_string(message)?;
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await?;
    let mut buffer = String::new();
    let read = tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut buffer))
        .await
        .context("timed out waiting for a stdio response frame")??;
    if read == 0 {
        return Err(anyhow!(
            "stdio stdout reached EOF while waiting for a response to request {}",
            message.get("id").cloned().unwrap_or(Value::Null)
        ));
    }
    captured.push(buffer.clone());
    serde_json::from_str(buffer.trim_end())
        .with_context(|| format!("stdout frame is not valid JSON (log pollution?): {buffer:?}"))
}

async fn run_stdio_suite(report: &mut Report) {
    let group = "stdio";
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            report.push(CaseResult::fail(
                "env.stdio_server",
                group,
                "stdio MCP server subprocess really starts",
                None,
                format!("current_exe(): {error}"),
                "cannot launch stdio server",
                json!({}),
            ));
            push_skips(
                report,
                group,
                STDIO_CASE_NAMES,
                "stdio server could not be launched",
            );
            return;
        }
    };
    let mut command = Command::new(&exe);
    command
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            report.push(CaseResult::fail(
                "env.stdio_server",
                group,
                "stdio MCP server subprocess really starts",
                None,
                format!("spawn {exe:?} --stdio: {error}"),
                "stdio subprocess failed to start",
                json!({ "exe": exe.display().to_string() }),
            ));
            push_skips(
                report,
                group,
                STDIO_CASE_NAMES,
                "stdio subprocess failed to start",
            );
            return;
        }
    };
    let pid = child.id();
    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            report.push(CaseResult::fail(
                "env.stdio_server",
                group,
                "stdio MCP server subprocess really starts",
                None,
                "child stdin pipe unavailable".to_string(),
                "stdio wiring failed",
                json!({}),
            ));
            let _ = child.kill().await;
            push_skips(report, group, STDIO_CASE_NAMES, "stdio pipes unavailable");
            return;
        }
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            report.push(CaseResult::fail(
                "env.stdio_server",
                group,
                "stdio MCP server subprocess really starts",
                None,
                "child stdout pipe unavailable".to_string(),
                "stdio wiring failed",
                json!({}),
            ));
            let _ = child.kill().await;
            push_skips(report, group, STDIO_CASE_NAMES, "stdio pipes unavailable");
            return;
        }
    };
    let mut reader = BufReader::new(stdout);
    let mut captured: Vec<String> = Vec::new();

    report.push(CaseResult::pass(
        "env.stdio_server",
        group,
        "stdio MCP server subprocess really starts",
        None,
        format!(
            "spawned {:?} --stdio as pid {:?}; real stdin/stdout pipes",
            exe, pid
        ),
        json!({
            "pid": pid,
            "exe": exe.display().to_string(),
            "args": ["--stdio"],
            "transport": "stdio (newline-delimited JSON-RPC)",
        }),
    ));

    let mut transport_broken = false;

    // Before any committing request the server is still in its pre-init probe
    // loop; a request without complete inline `_meta` must be answered with
    // -32602 and must not kill the server.
    if !transport_broken {
        let message = tools_list_body(11, None);
        match stdio_roundtrip(&mut stdin, &mut reader, &message, &mut captured).await {
            Ok(response) => {
                let code = response.pointer("/error/code").and_then(Value::as_i64);
                if code == Some(-32602) {
                    report.push(CaseResult::pass(
                        "stdio.missing_meta_rejected",
                        group,
                        "stdio: pre-init request without _meta is rejected (-32602)",
                        None,
                        format!("error.code={code:?} invalid params"),
                        json!({ "request": message, "response": response }),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        "stdio.missing_meta_rejected",
                        group,
                        "stdio: pre-init request without _meta is rejected (-32602)",
                        None,
                        format!("expected JSON-RPC error -32602, got: {response}"),
                        "unexpected pre-init response",
                        json!({ "request": message, "response": response }),
                    ));
                }
            }
            Err(error) => {
                transport_broken = true;
                report.push(CaseResult::fail(
                    "stdio.missing_meta_rejected",
                    group,
                    "stdio: pre-init request without _meta is rejected (-32602)",
                    None,
                    format!("{error:#}"),
                    "stdio transport failure",
                    json!({}),
                ));
            }
        }
    }

    // (f) `server/discover` without any `initialize` handshake.
    if !transport_broken {
        let message = discover_body(12, Some(meta_for(PROTOCOL_VERSION)));
        match stdio_roundtrip(&mut stdin, &mut reader, &message, &mut captured).await {
            Ok(response) => match check_discover_value(&response) {
                Ok(notes) => report.push(CaseResult::pass(
                    "stdio.discover",
                    group,
                    "stdio: server/discover without initialize (2026-07-28)",
                    None,
                    notes,
                    json!({ "request": message, "response": response }),
                )),
                Err(error) => report.push(CaseResult::fail(
                    "stdio.discover",
                    group,
                    "stdio: server/discover without initialize (2026-07-28)",
                    None,
                    error,
                    "stdio discover assertion failed",
                    json!({ "request": message, "response": response }),
                )),
            },
            Err(error) => {
                transport_broken = true;
                report.push(CaseResult::fail(
                    "stdio.discover",
                    group,
                    "stdio: server/discover without initialize (2026-07-28)",
                    None,
                    format!("{error:#}"),
                    "stdio transport failure",
                    json!({}),
                ));
            }
        }
    }

    if !transport_broken {
        let message = tools_list_body(13, Some(meta_for(PROTOCOL_VERSION)));
        match stdio_roundtrip(&mut stdin, &mut reader, &message, &mut captured).await {
            Ok(response) => match check_tools_list_value(&response) {
                Ok(notes) => report.push(CaseResult::pass(
                    "stdio.tools_list",
                    group,
                    "stdio: tools/list without initialize",
                    None,
                    notes,
                    json!({ "request": message, "response": response }),
                )),
                Err(error) => report.push(CaseResult::fail(
                    "stdio.tools_list",
                    group,
                    "stdio: tools/list without initialize",
                    None,
                    error,
                    "stdio tools/list assertion failed",
                    json!({ "request": message, "response": response }),
                )),
            },
            Err(error) => {
                transport_broken = true;
                report.push(CaseResult::fail(
                    "stdio.tools_list",
                    group,
                    "stdio: tools/list without initialize",
                    None,
                    format!("{error:#}"),
                    "stdio transport failure",
                    json!({}),
                ));
            }
        }
    }

    if !transport_broken {
        let message = tools_call_body(
            14,
            "add",
            json!({ "a": 2, "b": 3 }),
            Some(meta_for(PROTOCOL_VERSION)),
        );
        match stdio_roundtrip(&mut stdin, &mut reader, &message, &mut captured).await {
            Ok(response) => match check_add_value(&response) {
                Ok(notes) => report.push(CaseResult::pass(
                    "stdio.tools_call",
                    group,
                    "stdio: tools/call without initialize",
                    None,
                    notes,
                    json!({ "request": message, "response": response }),
                )),
                Err(error) => report.push(CaseResult::fail(
                    "stdio.tools_call",
                    group,
                    "stdio: tools/call without initialize",
                    None,
                    error,
                    "stdio tools/call assertion failed",
                    json!({ "request": message, "response": response }),
                )),
            },
            Err(error) => {
                transport_broken = true;
                report.push(CaseResult::fail(
                    "stdio.tools_call",
                    group,
                    "stdio: tools/call without initialize",
                    None,
                    format!("{error:#}"),
                    "stdio transport failure",
                    json!({}),
                ));
            }
        }
    }

    // (f) EOF on stdin must terminate the process with exit code 0.
    drop(stdin);
    let wait = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
    let exit_ok = match wait {
        Ok(Ok(status)) => {
            if status.success() {
                report.push(CaseResult::pass(
                    "stdio.eof_exit",
                    group,
                    "stdio: closing stdin terminates the server with exit code 0",
                    None,
                    format!("exit={status}; process ended after stdin EOF"),
                    json!({ "exitCode": status.code() }),
                ));
                true
            } else {
                report.push(CaseResult::fail(
                    "stdio.eof_exit",
                    group,
                    "stdio: closing stdin terminates the server with exit code 0",
                    None,
                    format!("process exited with {status} after stdin EOF"),
                    "non-zero exit",
                    json!({ "exitCode": status.code() }),
                ));
                false
            }
        }
        Ok(Err(error)) => {
            report.push(CaseResult::fail(
                "stdio.eof_exit",
                group,
                "stdio: closing stdin terminates the server with exit code 0",
                None,
                format!("wait() failed: {error}"),
                "process wait failed",
                json!({}),
            ));
            false
        }
        Err(_) => {
            let _ = child.kill().await;
            report.push(CaseResult::fail(
                "stdio.eof_exit",
                group,
                "stdio: closing stdin terminates the server with exit code 0",
                None,
                "server did not exit within 15s after stdin EOF".to_string(),
                "stdio server did not terminate on EOF",
                json!({ "timeoutSeconds": 15 }),
            ));
            false
        }
    };

    // Read whatever is left on stdout and prove every frame was JSON.
    let mut remainder = String::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        reader.read_to_string(&mut remainder),
    )
    .await;
    let mut bad_lines: Vec<String> = Vec::new();
    for line in &captured {
        let trimmed = line.trim();
        if trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_err() {
            bad_lines.push(truncate(trimmed, 200));
        }
    }
    let remainder_trimmed = remainder.trim();
    let remainder_ok = remainder_trimmed.is_empty();
    if !remainder_ok {
        bad_lines.push(format!(
            "leftover-stdout: {}",
            truncate(remainder_trimmed, 400)
        ));
    }
    let frame_evidence = json!({
        "capturedFrameCount": captured.len(),
        "capturedFrames": captured
            .iter()
            .map(|line| truncate(line.trim(), 400))
            .collect::<Vec<_>>(),
        "leftoverStdout": truncate(remainder_trimmed, 400),
        "badLines": bad_lines,
        "exitOk": exit_ok,
    });
    if bad_lines.is_empty() && exit_ok {
        report.push(CaseResult::pass(
            "stdio.frames_clean",
            group,
            "stdio: stdout carries only JSON-RPC frames, no log pollution",
            None,
            format!(
                "{} stdout frame(s), every frame parsed as JSON; no leftover stdout",
                captured.len()
            ),
            frame_evidence,
        ));
    } else if transport_broken {
        report.push(CaseResult::skip(
            "stdio.frames_clean",
            group,
            "stdio: stdout carries only JSON-RPC frames, no log pollution",
            format!("transport broke before all frames were collected; bad lines: {bad_lines:?}"),
        ));
    } else {
        report.push(CaseResult::fail(
            "stdio.frames_clean",
            group,
            "stdio: stdout carries only JSON-RPC frames, no log pollution",
            None,
            format!("non-JSON stdout content detected: {bad_lines:?}"),
            "stdout log pollution",
            frame_evidence,
        ));
    }
}

// ---------------------------------------------------------------------------
// rmcp-client suites (the SDK's own client against the same probe servers)
// ---------------------------------------------------------------------------

fn sdk_client_require_tools(listing: &rmcp::model::ListToolsResult) -> Result<Vec<String>, String> {
    let names: Vec<String> = listing
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    for required in ["echo", "add"] {
        if !names.iter().any(|name| name == required) {
            return Err(format!(
                "tools/list through the rmcp client is missing `{required}`: {names:?}"
            ));
        }
    }
    Ok(names)
}

fn sdk_client_require_add(call: &CallToolResult) -> Result<i64, String> {
    if call.is_error == Some(true) {
        return Err(format!(
            "tools/call through the rmcp client returned isError=true: {call:?}"
        ));
    }
    match call
        .structured_content
        .as_ref()
        .and_then(|value| value.get("sum"))
        .and_then(Value::as_i64)
    {
        Some(5) => Ok(5),
        Some(other) => Err(format!(
            "structuredContent.sum expected 5, got {other}: {:?}",
            call.structured_content
        )),
        None => Err(format!(
            "structuredContent.sum missing: {:?}",
            call.structured_content
        )),
    }
}

fn protocol_version_error(what: &str, text: &str) -> Result<String, String> {
    let lower = text.to_lowercase();
    if lower.contains("protocol")
        || text.contains("-32022")
        || lower.contains("unsupported version")
    {
        Ok(format!("{what} rejected at handshake as expected: {text}"))
    } else {
        Err(format!(
            "{what} failed, but not with a protocol-version error: {text}"
        ))
    }
}

async fn sdk_http_client_cases(url: &str, report: &mut Report) {
    let group = "sdk-client";

    let outcome: Result<String, String> = async {
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url.to_string()),
        );
        let connected = tokio::time::timeout(
            Duration::from_secs(30),
            ().serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![RmcpProtocolVersion::V_2026_07_28],
                },
            ),
        )
        .await
        .map_err(|_| "rmcp HTTP client (Discover) connect timed out after 30s".to_string())?;
        let client = connected
            .map_err(|error| format!("rmcp HTTP client (Discover) connect failed: {error}"))?;

        let listing = tokio::time::timeout(Duration::from_secs(20), client.list_tools(None))
            .await
            .map_err(|_| "rmcp HTTP client list_tools timed out".to_string())?
            .map_err(|error| format!("rmcp HTTP client list_tools failed: {error}"))?;
        let names = sdk_client_require_tools(&listing)?;

        let params = CallToolRequestParams::new("add").with_arguments(
            json!({ "a": 2, "b": 3 })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        let call = tokio::time::timeout(Duration::from_secs(20), client.call_tool(params))
            .await
            .map_err(|_| "rmcp HTTP client call_tool timed out".to_string())?
            .map_err(|error| format!("rmcp HTTP client call_tool failed: {error}"))?;
        let sum = sdk_client_require_add(&call)?;
        let _ = client.cancel().await;
        Ok(format!(
            "rmcp client Discover lifecycle over Streamable HTTP: tools={names:?}; add(2,3) -> structuredContent.sum={sum} (matches raw HTTP results)"
        ))
    }
    .await;
    match outcome {
        Ok(notes) => report.push(CaseResult::pass(
            "sdk.http.happy_path",
            group,
            SDK_HTTP_CASE_NAMES[0].1,
            None,
            notes,
            json!({
                "client": "rmcp (SDK)",
                "lifecycle": "Discover",
                "preferredVersions": [PROTOCOL_VERSION],
                "transport": "streamable-http",
            }),
        )),
        Err(error) => report.push(CaseResult::fail(
            "sdk.http.happy_path",
            group,
            SDK_HTTP_CASE_NAMES[0].1,
            None,
            error,
            "rmcp client happy path failed",
            json!({
                "client": "rmcp (SDK)",
                "lifecycle": "Discover",
                "transport": "streamable-http",
            }),
        )),
    }

    // Old clients keep using the `initialize` handshake; the server advertises
    // only 2026-07-28, so the handshake must be refused (ADR-16 / FEASIBILITY §7 row 2).
    let legacy: Result<String, String> = async {
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url.to_string()),
        );
        match tokio::time::timeout(
            Duration::from_secs(30),
            ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
        )
        .await
        {
            Ok(Ok(client)) => {
                let _ = client.cancel().await;
                Err(
                    "legacy Initialize client unexpectedly connected to a 2026-07-28-only server"
                        .to_string(),
                )
            }
            Ok(Err(error)) => {
                protocol_version_error("legacy HTTP Initialize client", &error.to_string())
            }
            Err(_) => Err("legacy HTTP Initialize client connect timed out after 30s".to_string()),
        }
    }
    .await;
    match legacy {
        Ok(notes) => report.push(CaseResult::pass(
            "sdk.http.legacy_client_rejected",
            group,
            SDK_HTTP_CASE_NAMES[1].1,
            None,
            notes,
            json!({ "client": "rmcp (SDK)", "lifecycle": "Initialize", "transport": "streamable-http" }),
        )),
        Err(error) => report.push(CaseResult::fail(
            "sdk.http.legacy_client_rejected",
            group,
            SDK_HTTP_CASE_NAMES[1].1,
            None,
            error,
            "old client was not rejected as expected",
            json!({ "client": "rmcp (SDK)", "lifecycle": "Initialize", "transport": "streamable-http" }),
        )),
    }
}

async fn sdk_stdio_client_cases(report: &mut Report) {
    let group = "sdk-client";
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            for (id, name) in SDK_STDIO_CASE_NAMES {
                report.push(CaseResult::fail(
                    *id,
                    group,
                    *name,
                    None,
                    format!("current_exe(): {error}"),
                    "cannot launch stdio child for the rmcp client",
                    json!({}),
                ));
            }
            return;
        }
    };

    let outcome: Result<String, String> = async {
        let transport = TokioChildProcess::new(Command::new(&exe).configure(|command| {
            command.arg("--stdio");
        }))
        .map_err(|error| format!("spawning stdio child for the rmcp client: {error}"))?;
        let connected = tokio::time::timeout(
            Duration::from_secs(30),
            ().serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![RmcpProtocolVersion::V_2026_07_28],
                },
            ),
        )
        .await
        .map_err(|_| "rmcp stdio client (Discover) connect timed out after 30s".to_string())?;
        let client = connected
            .map_err(|error| format!("rmcp stdio client (Discover) connect failed: {error}"))?;

        let listing = tokio::time::timeout(Duration::from_secs(20), client.list_tools(None))
            .await
            .map_err(|_| "rmcp stdio client list_tools timed out".to_string())?
            .map_err(|error| format!("rmcp stdio client list_tools failed: {error}"))?;
        let names = sdk_client_require_tools(&listing)?;

        let params = CallToolRequestParams::new("add").with_arguments(
            json!({ "a": 2, "b": 3 })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        let call = tokio::time::timeout(Duration::from_secs(20), client.call_tool(params))
            .await
            .map_err(|_| "rmcp stdio client call_tool timed out".to_string())?
            .map_err(|error| format!("rmcp stdio client call_tool failed: {error}"))?;
        let sum = sdk_client_require_add(&call)?;
        let _ = client.cancel().await;
        Ok(format!(
            "rmcp client Discover lifecycle over stdio child process: tools={names:?}; add(2,3) -> structuredContent.sum={sum} (matches HTTP results)"
        ))
    }
    .await;
    match outcome {
        Ok(notes) => report.push(CaseResult::pass(
            "sdk.stdio.happy_path",
            group,
            SDK_STDIO_CASE_NAMES[0].1,
            None,
            notes,
            json!({
                "client": "rmcp (SDK)",
                "lifecycle": "Discover",
                "preferredVersions": [PROTOCOL_VERSION],
                "serverProcess": format!("{} --stdio", exe.display()),
            }),
        )),
        Err(error) => report.push(CaseResult::fail(
            "sdk.stdio.happy_path",
            group,
            SDK_STDIO_CASE_NAMES[0].1,
            None,
            error,
            "rmcp client stdio happy path failed",
            json!({ "client": "rmcp (SDK)", "lifecycle": "Discover", "transport": "stdio" }),
        )),
    }

    let legacy: Result<String, String> = async {
        let transport = TokioChildProcess::new(Command::new(&exe).configure(|command| {
            command.arg("--stdio");
        }))
        .map_err(|error| format!("spawning stdio child for the legacy client: {error}"))?;
        match tokio::time::timeout(
            Duration::from_secs(30),
            ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
        )
        .await
        {
            Ok(Ok(client)) => {
                let _ = client.cancel().await;
                Err(
                    "legacy Initialize client unexpectedly connected over stdio to a 2026-07-28-only server"
                        .to_string(),
                )
            }
            Ok(Err(error)) => protocol_version_error("legacy stdio Initialize client", &error.to_string()),
            Err(_) => Err("legacy stdio Initialize client connect timed out after 30s".to_string()),
        }
    }
    .await;
    match legacy {
        Ok(notes) => report.push(CaseResult::pass(
            "sdk.stdio.legacy_client_rejected",
            group,
            SDK_STDIO_CASE_NAMES[1].1,
            None,
            notes,
            json!({ "client": "rmcp (SDK)", "lifecycle": "Initialize", "transport": "stdio" }),
        )),
        Err(error) => report.push(CaseResult::fail(
            "sdk.stdio.legacy_client_rejected",
            group,
            SDK_STDIO_CASE_NAMES[1].1,
            None,
            error,
            "old client was not rejected over stdio as expected",
            json!({ "client": "rmcp (SDK)", "lifecycle": "Initialize", "transport": "stdio" }),
        )),
    }
}

// ---------------------------------------------------------------------------
// Host environment + top-level run
// ---------------------------------------------------------------------------

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn collect_host() -> Value {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "kernel": command_output("uname", &["-r"]),
        "rustc": command_output("rustc", &["--version"]),
        "cargo": command_output("cargo", &["--version"]),
        "cwd": std::env::current_dir().ok().map(|path| path.display().to_string()),
        "note": "launched under WSL2 Ubuntu-22.04 from the Windows host; CARGO_TARGET_DIR=/tmp/grain-mcp-target",
    })
}

fn output_dir() -> PathBuf {
    std::env::var("GRAIN_E2E_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/mnt/e/M/Rust/grain/preflight/results"))
}

fn port_of(url: &str) -> String {
    url_to_address(url)
        .rsplit_once(':')
        .map(|(_, port)| port.to_string())
        .unwrap_or_default()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Run every planned case, write `mcp-e2e.json` + `MCP_SUMMARY.md`, and return
/// the process exit code (0 only when no case failed).
pub async fn run_all() -> u8 {
    let unresolved_rmcp = env!("RMCP_RESOLVED_VERSION");
    let deps = json!({
        "rmcp": unresolved_rmcp,
        "resolvedGraph": env!("RMCP_RESOLVED_DEPS"),
        "crate": format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
    });
    let uncovered = vec![
        "SSE streaming mode (`json_response(false)`), SSE priming events and Last-Event-ID resumability".to_string(),
        "`initialize` handshake path (removed by 2026-07-28 / SEP-2567; only the stateless inline lifecycle is probed)".to_string(),
        "`legacy_session_mode(true)`, Mcp-Session-Id lifecycle and session termination semantics".to_string(),
        "event-store persistence / stateless replay (`GET` with Last-Event-ID) — deliberately absent by design here".to_string(),
        "`Origin` allowlist validation (`allowed_origins` left at its default, disabled)".to_string(),
        "request body cap enforcement (20 MiB) and the 413 path".to_string(),
        "tools/list pagination (`nextCursor`): the probe server serves one page; rmcp forwards \
         `Option<PaginatedRequestParams>` to the handler but multi-page cursor behavior is not exercised"
            .to_string(),
        "TLS / non-loopback / IPv6 deployments and concurrent multi-session load".to_string(),
        "notifications, cancellation, progress, sampling/elicitation, tasks/skills extensions".to_string(),
        "semantic values of `ttlMs`/`cacheScope` (only their presence per SEP-2549 is asserted)".to_string(),
    ];
    let mut report = Report::new(collect_host(), deps, uncovered);

    if unresolved_rmcp == "3.12.1" {
        report.push(CaseResult::pass(
            "env.rmcp_version",
            "env",
            "resolved rmcp crate version is exactly 3.12.1",
            None,
            format!(
                "Cargo resolved rmcp={unresolved_rmcp}; graph: {}",
                env!("RMCP_RESOLVED_DEPS")
            ),
            json!({
                "rmcp": unresolved_rmcp,
                "resolvedGraph": env!("RMCP_RESOLVED_DEPS"),
            }),
        ));
    } else {
        report.push(CaseResult::fail(
            "env.rmcp_version",
            "env",
            "resolved rmcp crate version is exactly 3.12.1",
            None,
            format!("resolved rmcp version is {unresolved_rmcp}, expected 3.12.1"),
            "wrong dependency version",
            json!({ "rmcp": unresolved_rmcp }),
        ));
    }

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            report.push(CaseResult::fail(
                "env.http_client",
                "env",
                "reqwest HTTP client builds",
                None,
                format!("{error:#}"),
                "client construction failed",
                json!({}),
            ));
            let _ = report.write_files(&output_dir());
            return 1;
        }
    };

    // ---- HTTP: default profile -------------------------------------------
    match spawn_http_child(Profile::Default).await {
        Ok(child) => {
            report.push(CaseResult::pass(
                "env.http_default_server",
                "env",
                "Streamable HTTP server (default profile) really starts in a subprocess",
                None,
                format!(
                    "pid={:?}; url={}; legacy_session_mode=false json_response=true allowed_hosts=[127.0.0.1,localhost] max_body=20MiB no-event-store",
                    child.pid, child.url
                ),
                json!({
                    "pid": child.pid,
                    "url": child.url,
                    "profile": Profile::Default.as_str(),
                    "transport": "streamable-http",
                    "config": {
                        "legacy_session_mode": false,
                        "json_response": true,
                        "allowed_hosts": ["127.0.0.1", "localhost"],
                        "max_request_body_bytes": 20 * 1024 * 1024,
                        "event_store": null,
                        "stateless_protocol_metadata_required": false
                    }
                }),
            ));
            run_default_http_suite(&client, &child.url, &mut report).await;
            sdk_http_client_cases(&child.url, &mut report).await;
            shutdown_http(child).await;
        }
        Err(error) => {
            report.push(CaseResult::fail(
                "env.http_default_server",
                "env",
                "Streamable HTTP server (default profile) really starts in a subprocess",
                None,
                format!("{error:#}"),
                "HTTP server failed to start",
                json!({}),
            ));
            push_skips(
                &mut report,
                "http",
                DEFAULT_HTTP_CASE_NAMES,
                "default-profile HTTP server failed to start",
            );
            push_skips(
                &mut report,
                "sdk-client",
                SDK_HTTP_CASE_NAMES,
                "default-profile HTTP server failed to start",
            );
        }
    }

    // ---- HTTP: stateless_protocol_metadata_required(true) -----------------
    match spawn_http_child(Profile::MetadataRequired).await {
        Ok(child) => {
            report.push(CaseResult::pass(
                "env.http_metadata_server",
                "env",
                "Streamable HTTP server (stateless_protocol_metadata_required) really starts",
                None,
                format!(
                    "pid={:?}; url={}; stateless_protocol_metadata_required=true",
                    child.pid, child.url
                ),
                json!({
                    "pid": child.pid,
                    "url": child.url,
                    "profile": Profile::MetadataRequired.as_str(),
                    "transport": "streamable-http",
                    "config": {
                        "legacy_session_mode": false,
                        "json_response": true,
                        "allowed_hosts": ["127.0.0.1", "localhost"],
                        "max_request_body_bytes": 20 * 1024 * 1024,
                        "event_store": null,
                        "stateless_protocol_metadata_required": true
                    }
                }),
            ));
            run_metadata_http_suite(&client, &child.url, &mut report).await;
            shutdown_http(child).await;
        }
        Err(error) => {
            report.push(CaseResult::fail(
                "env.http_metadata_server",
                "env",
                "Streamable HTTP server (stateless_protocol_metadata_required) really starts",
                None,
                format!("{error:#}"),
                "HTTP server failed to start",
                json!({}),
            ));
            push_skips(
                &mut report,
                "http-metadata-required",
                METADATA_HTTP_CASE_NAMES,
                "metadata-required HTTP server failed to start",
            );
        }
    }

    // ---- stdio ------------------------------------------------------------
    run_stdio_suite(&mut report).await;
    sdk_stdio_client_cases(&mut report).await;

    let summary = report.summary();
    if let Err(error) = report.write_files(&output_dir()) {
        eprintln!("failed to write preflight results: {error}");
        return 1;
    }
    eprintln!(
        "\nMCP e2e summary: total={} pass={} fail={} skip={} -> {}",
        summary.total,
        summary.passed,
        summary.failed,
        summary.skipped,
        if summary.pass { "PASS" } else { "FAIL" }
    );
    if summary.pass {
        0
    } else {
        1
    }
}
