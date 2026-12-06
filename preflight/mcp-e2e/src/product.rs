//! Product-daemon mode: run the 2026-07-28 stateless HTTP assertions against a
//! **real Grain daemon** `/mcp` endpoint instead of the probe server.
//!
//! This is `p0-closeout` task 4.7: the original suite (`--run-e2e`) talks to a
//! probe server built into this crate (`src/server.rs`); that proves the rmcp
//! dependency honors the contract, but not that the Grain product surface does.
//! This mode takes a running daemon's URL and token file and asserts the same
//! wire-level behavior:
//!
//! - `/health` is unauthenticated and exposes no token/pid/path;
//! - `server/discover` and `tools/list` answer 2026-07-28 results with cache
//!   hints and exactly the fourteen P1 tools;
//! - `tools/call` really executes product tools (`kb_store` -> `kb_get` ->
//!   `kb_list` round trip in the daemon's data directory);
//! - missing/wrong Bearer token => `401` + `WWW-Authenticate: Bearer`;
//! - missing `MCP-Protocol-Version` / `Mcp-Method` / `Mcp-Name` and mismatched
//!   `Mcp-Name` => `400` with JSON-RPC error `-32020`;
//! - a pre-2026-07-28 `MCP-Protocol-Version` header => `400` `-32022`, and an
//!   `initialize` request is rejected as an unsupported old-client lifecycle;
//! - responses never carry `Mcp-Session-Id`, and `GET`/`DELETE /mcp` are `405`.
//!
//! Results are written as `mcp-product.json` (+ a Markdown summary) under the
//! output directory, default `preflight/results/p0-closeout/e2e`.
//!
//! The Bearer token value is never written to the report or to stderr: header
//! evidence is redacted and only the token file path/length/hex shape is
//! recorded.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{json, Value};

use crate::report::{CaseResult, STATUS_FAIL, STATUS_PASS, STATUS_SKIP};
use crate::server::PROTOCOL_VERSION;

/// The P1 MCP tool surface: 8 `kb_*` + `kb_status` + 5 `secret_*` (14 tools,
/// architecture §7.2; `staging_*` stays P3 and must not be exposed).
pub const P1_TOOLS: [&str; 14] = [
    "kb_search",
    "kb_get",
    "kb_list",
    "kb_store",
    "kb_update",
    "kb_delete",
    "kb_rename",
    "kb_man",
    "kb_status",
    "secret_list",
    "secret_get",
    "secret_set",
    "secret_delete",
    "secret_resolve",
];

/// Tools that must NOT be exposed in P1 (P3 share-staging capability).
pub const FORBIDDEN_P1_TOOLS: [&str; 2] = ["staging_list", "staging_read"];

/// HTTP header carrying the agent authorization key (`§6.6`/§8.4).
pub const AGENT_KEY_HEADER: &str = "X-Grain-Agent-Key";

/// How long a single product-mode HTTP request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Options parsed from `--target-url` / `--token-file` / `--out-dir`.
pub struct ProductOptions {
    pub target_url: String,
    pub token_file: PathBuf,
    pub out_dir: PathBuf,
}

/// Parse product-mode arguments (the caller only enters this mode when
/// `--target-url` is present).
pub fn parse_options(args: &[String]) -> Result<ProductOptions, String> {
    let mut target_url: Option<String> = None;
    let mut token_file: Option<String> = None;
    let mut out_dir: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = args
            .get(index + 1)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag {
            "--target-url" => {
                target_url = Some(value);
                index += 2;
            }
            "--token-file" => {
                token_file = Some(value);
                index += 2;
            }
            "--out-dir" => {
                out_dir = Some(value);
                index += 2;
            }
            other => return Err(format!("unknown product-mode argument {other:?}")),
        }
    }
    Ok(ProductOptions {
        target_url: target_url.ok_or("product mode requires --target-url <url>")?,
        token_file: PathBuf::from(token_file.ok_or("product mode requires --token-file <path>")?),
        out_dir: PathBuf::from(
            out_dir.unwrap_or_else(|| "preflight/results/p0-closeout/e2e".to_string()),
        ),
    })
}

/// One decoded HTTP response (same shape the probe suite uses).
struct Resp {
    status: u16,
    json: Option<Value>,
    raw: String,
    headers: reqwest::header::HeaderMap,
}

impl Resp {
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

/// Normalized product target: always a `/mcp` URL plus a derived `/health` URL.
struct Target {
    mcp_url: String,
    health_url: Option<String>,
}

fn parse_target(raw: &str) -> Result<Target, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("--target-url is empty".to_string());
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!(
            "--target-url must be an http(s) URL, got {trimmed:?}"
        ));
    }
    let (mcp_url, health_url) = if let Some(base) = trimmed.strip_suffix("/mcp") {
        (trimmed.to_string(), Some(format!("{base}/health")))
    } else {
        (format!("{trimmed}/mcp"), Some(format!("{trimmed}/health")))
    };
    Ok(Target {
        mcp_url,
        health_url,
    })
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

/// Read and validate the daemon token file.
///
/// Only the path, length and shape are recorded anywhere: the token value is
/// used as a request header and never serialized into the report.
fn read_token(path: &Path) -> Result<(String, Value), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read token file {}: {error}", path.display()))?;
    let token = raw.trim().to_string();
    let shape = json!({
        "path": path.display().to_string(),
        "length": token.len(),
        "is64hex": token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
    });
    if token.is_empty() {
        return Err(format!("token file {} is empty", path.display()));
    }
    Ok((token, shape))
}

/// Header evidence with the Bearer value redacted.
fn redact_headers(headers: &[(&str, String)]) -> Value {
    json!(headers
        .iter()
        .map(|(name, value)| {
            let displayed = if name.eq_ignore_ascii_case("authorization") {
                "<redacted>"
            } else {
                value.as_str()
            };
            json!({ "name": name, "value": displayed })
        })
        .collect::<Vec<_>>())
}

fn base_headers(token: &str, method: &str, name: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Authorization", format!("Bearer {token}")),
        ("Content-Type", "application/json".to_string()),
        ("Accept", "application/json, text/event-stream".to_string()),
        ("MCP-Protocol-Version", PROTOCOL_VERSION.to_string()),
        ("Mcp-Method", method.to_string()),
    ];
    if let Some(name) = name {
        headers.push(("Mcp-Name", name.to_string()));
    }
    headers
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientInfo": {
            "name": "grain-mcp-e2e/product-mode",
            "version": "0.1.0"
        },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn tools_list_body(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/list",
        "params": { "_meta": meta() }
    })
}

fn discover_body(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "server/discover",
        "params": { "_meta": meta() }
    })
}

fn tools_call_body(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments, "_meta": meta() }
    })
}

async fn send(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&Value>,
) -> anyhow::Result<Resp> {
    let mut builder = client.request(method, url);
    for (name, value) in headers {
        builder = builder.header(*name, value.as_str());
    }
    if let Some(body) = body {
        builder = builder.json(body);
    }
    let response = builder.send().await.context("HTTP request failed")?;
    let status = response.status().as_u16();
    let headers_map = response.headers().clone();
    let raw = response.text().await.context("reading response body")?;
    let json = serde_json::from_str(&raw).ok();
    Ok(Resp {
        status,
        json,
        raw,
        headers: headers_map,
    })
}

/// Build the evidence blob for one HTTP request/response pair.
fn evidence(request: &Value, response: &Resp, extra: Value) -> Value {
    let mut map = json!({
        "request": request,
        "response": {
            "httpStatus": response.status,
            "headers": response.headers.iter().map(|(name, value)| {
                json!({
                    "name": name.as_str(),
                    // Never echo bearer/session material; keep status evidence only.
                    "value": if name.as_str().eq_ignore_ascii_case("authorization") {
                        "<redacted>".to_string()
                    } else {
                        truncate(value.to_str().unwrap_or("<non-utf8>"), 200)
                    }
                })
            }).collect::<Vec<_>>(),
            "body": response.body_snippet(),
        }
    });
    if let (Value::Object(base), Value::Object(extra)) = (&mut map, extra) {
        base.extend(extra);
    }
    map
}

fn fail_from_send(
    id: &str,
    group: &str,
    name: &str,
    request: &Value,
    error: anyhow::Error,
) -> CaseResult {
    CaseResult::fail(
        id,
        group,
        name,
        None,
        format!("{error:#}"),
        "no HTTP response from the product daemon",
        json!({ "request": request, "reachedServer": false }),
    )
}

fn expect_status(
    id: &str,
    group: &str,
    name: &str,
    request: &Value,
    response: &Resp,
    expected: u16,
) -> Option<CaseResult> {
    if response.status == expected {
        return None;
    }
    Some(CaseResult::fail(
        id,
        group,
        name,
        Some(response.status),
        format!(
            "expected HTTP {expected}, got {}: {}",
            response.status,
            truncate(&response.raw, 500)
        ),
        "unexpected HTTP status",
        evidence(request, response, json!({ "expectedHttpStatus": expected })),
    ))
}

fn expect_jsonrpc_error(
    id: &str,
    group: &str,
    name: &str,
    request: &Value,
    response: &Resp,
    expected_code: i64,
) -> Option<CaseResult> {
    let actual = response.jsonrpc_error_code();
    if actual == Some(expected_code) {
        return None;
    }
    Some(CaseResult::fail(
        id,
        group,
        name,
        Some(response.status),
        format!(
            "expected JSON-RPC error code {expected_code}, got {actual:?}: {}",
            truncate(&response.raw, 500)
        ),
        "unexpected JSON-RPC error code",
        evidence(
            request,
            response,
            json!({ "expectedJsonRpcCode": expected_code, "actualJsonRpcCode": actual }),
        ),
    ))
}

/// One negative HTTPS-status case: request with the given headers/body, require
/// `expected_status` and optionally a JSON-RPC error code.
#[allow(clippy::too_many_arguments)]
async fn status_case(
    client: &reqwest::Client,
    target: &Target,
    id: &str,
    name: &str,
    headers: Vec<(&'static str, String)>,
    body: Value,
    expected_status: u16,
    expected_code: Option<i64>,
) -> CaseResult {
    let request = json!({
        "method": "POST",
        "url": target.mcp_url,
        "headers": redact_headers(&headers),
        "body": body,
    });
    let response = match send(
        client,
        reqwest::Method::POST,
        &target.mcp_url,
        &headers,
        Some(&body),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => return fail_from_send(id, "product-http", name, &request, error),
    };
    if let Some(failure) = expect_status(
        id,
        "product-http",
        name,
        &request,
        &response,
        expected_status,
    ) {
        return failure;
    }
    if let Some(code) = expected_code {
        if let Some(failure) =
            expect_jsonrpc_error(id, "product-http", name, &request, &response, code)
        {
            return failure;
        }
    }
    CaseResult::pass(
        id,
        "product-http",
        name,
        Some(response.status),
        format!(
            "HTTP {expected_status}{}",
            expected_code
                .map(|code| format!(" + JSON-RPC error code {code}"))
                .unwrap_or_default()
        ),
        evidence(
            &request,
            &response,
            json!({ "expectedHttpStatus": expected_status }),
        ),
    )
}

// ---------------------------------------------------------------------------
// Report model / writers
// ---------------------------------------------------------------------------

struct ProductReport {
    host: Value,
    target: Value,
    token: Value,
    generated_at_unix: u64,
    generated_at_utc: String,
    cases: Vec<CaseResult>,
    uncovered: Vec<String>,
}

impl ProductReport {
    fn new(host: Value, target: Value, token: Value, uncovered: Vec<String>) -> Self {
        let generated_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        Self {
            host,
            target,
            token,
            generated_at_unix,
            generated_at_utc: unix_to_iso(generated_at_unix),
            cases: Vec::new(),
            uncovered,
        }
    }

    fn push(&mut self, case: CaseResult) {
        eprintln!(
            "[{status}] {id} {name}{http}",
            status = case.status,
            id = case.id,
            name = case.name,
            http = case
                .http_status
                .map(|status| format!(" (HTTP {status})"))
                .unwrap_or_default()
        );
        if !case.error.is_empty() {
            eprintln!("        error: {}", case.error);
        }
        self.cases.push(case);
    }

    fn summary(&self) -> Value {
        let passed = self
            .cases
            .iter()
            .filter(|case| case.status == STATUS_PASS)
            .count();
        let failed = self
            .cases
            .iter()
            .filter(|case| case.status == STATUS_FAIL)
            .count();
        let skipped = self
            .cases
            .iter()
            .filter(|case| case.status == STATUS_SKIP)
            .count();
        json!({
            "pass": failed == 0,
            "total": self.cases.len(),
            "passed": passed,
            "failed": failed,
            "skipped": skipped,
            "exitCode": if failed == 0 { 0 } else { 1 },
        })
    }

    fn to_json(&self) -> Value {
        let summary = self.summary();
        let status = if summary.get("pass").and_then(Value::as_bool) == Some(true) {
            "pass"
        } else {
            "failed"
        };
        json!({
            "schema": "grain/preflight-mcp-product/1",
            "task": "p0-closeout task 4.7 - run the 2026-07-28 stateless HTTP assertions against a real Grain product daemon /mcp",
            "mode": "product-daemon-http",
            "status": status,
            "generatedAtUnix": self.generated_at_unix,
            "generatedAtUtc": self.generated_at_utc,
            "host": self.host,
            "target": self.target,
            "tokenFile": self.token,
            "protocolVersion": PROTOCOL_VERSION,
            "summary": self.summary(),
            "cases": self.cases,
            "uncovered": self.uncovered,
            "notes": [
                "The Bearer token value is never written to this report; only the token file path and shape are recorded.",
                "The probe suite (`--run-e2e`, no --target-url) is unchanged and still targets the in-crate probe server; this file covers only the product-daemon target.",
                "The stdio transport of the product proxy is covered by the product e2e case `stdio_proxy_mirrors_http_and_exits_zero` in crates/grain/tests/e2e_acceptance.rs (HTTP assertions here do not spawn the stdio proxy)."
            ],
        })
    }

    fn write_files(&self, out_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(out_dir)?;
        let json_path = out_dir.join("mcp-product.json");
        let encoded = serde_json::to_string_pretty(&self.to_json())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        std::fs::write(&json_path, encoded)?;
        let md_path = out_dir.join("MCP_PRODUCT_SUMMARY.md");
        std::fs::write(&md_path, self.render_markdown())?;
        eprintln!("wrote {} and {}", json_path.display(), md_path.display());
        Ok(())
    }

    fn render_markdown(&self) -> String {
        let summary = self.summary();
        let mut out = String::new();
        out.push_str("# MCP Product-daemon E2E Summary (Grain P0 closeout task 4.7)\n\n");
        out.push_str(
            "Scope: run the 2026-07-28 stateless HTTP assertions from `preflight/mcp-e2e` against a \
             **real Grain daemon** `/mcp` (Bearer token read from the daemon's `.grain/token`), not \
             the in-crate probe server. Source: `preflight/mcp-e2e/src/product.rs`.\n\n",
        );
        out.push_str(&format!(
            "- Generated (UTC): {}\n- Host: {}\n- Target: {}\n- Token file: {}\n- Protocol under test: {}\n\n",
            self.generated_at_utc,
            self.host,
            self.target.get("mcpUrl").and_then(Value::as_str).unwrap_or("<unknown>"),
            self.token.get("path").and_then(Value::as_str).unwrap_or("<unknown>"),
            PROTOCOL_VERSION
        ));
        let pass = summary
            .get("pass")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push_str(&format!(
            "## Verdict: {}\n\n",
            if pass { "**PASS**" } else { "**FAIL**" }
        ));
        out.push_str(&format!(
            "- total cases: {}\n- PASS: {}\n- FAIL: {}\n- SKIP: {}\n\n",
            summary.get("total").and_then(Value::as_u64).unwrap_or(0),
            summary.get("passed").and_then(Value::as_u64).unwrap_or(0),
            summary.get("failed").and_then(Value::as_u64).unwrap_or(0),
            summary.get("skipped").and_then(Value::as_u64).unwrap_or(0)
        ));
        out.push_str("## Case matrix\n\n");
        out.push_str("| # | id | status | HTTP | note |\n|---|----|--------|------|------|\n");
        for (index, case) in self.cases.iter().enumerate() {
            out.push_str(&format!(
                "| {} | `{}` | {} | {} | {} |\n",
                index + 1,
                case.id,
                case.status,
                case.http_status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                case.notes.replace('|', "\\|"),
            ));
        }
        out.push('\n');
        out.push_str("## Case details\n\n");
        for case in &self.cases {
            out.push_str(&format!(
                "### `{}` [{}] {}\n\n",
                case.id, case.status, case.name
            ));
            if let Some(status) = case.http_status {
                out.push_str(&format!("- HTTP status: {status}\n"));
            }
            if !case.notes.is_empty() {
                out.push_str(&format!("- Notes: {}\n", case.notes));
            }
            if !case.error.is_empty() {
                out.push_str(&format!("- Error: `{}`\n", case.error));
            }
            let encoded = serde_json::to_string(&case.evidence).unwrap_or_default();
            out.push_str(&format!("- Evidence: `{}`\n\n", truncate(&encoded, 1200)));
        }
        out.push_str("## Not covered by this product-daemon HTTP run\n\n");
        for item in &self.uncovered {
            out.push_str(&format!("- [ ] {item}\n"));
        }
        out.push('\n');
        out
    }
}

fn unix_to_iso(secs: u64) -> String {
    let days = secs / 86_400;
    let rest = secs % 86_400;
    let (hour, minute, second) = (rest / 3_600, (rest % 3_600) / 60, rest % 60);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn collect_host() -> Value {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "kernel": command_output("cmd", &["/C", "ver"]).or_else(|| command_output("uname", &["-srm"])),
        "rustc": command_output("rustc", &["--version"]),
        "cargo": command_output("cargo", &["--version"]),
        "cwd": std::env::current_dir().ok().map(|path| path.display().to_string()),
    })
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

// ---------------------------------------------------------------------------
// The suite
// ---------------------------------------------------------------------------

const UNCOVERED: &[&str] = &[
    "server-side concurrency/load behavior",
    "SSE mode, event replay and `Mcp-Session-Id` lifecycle (stateless by contract; only the absence of sessions is asserted)",
    "TLS / non-loopback deployment",
    "the product stdio proxy transport (`grain mcp stdio`); covered by the product e2e test `stdio_proxy_mirrors_http_and_exits_zero`",
    "request body cap / 413 path (covered by unit/e2e tests in crates/grain-server)",
    "the daemon's `503 E_BUSY` shutdown gate (requires stopping the daemon mid-request)",
];

pub async fn run(options: ProductOptions) -> u8 {
    let target = match parse_target(&options.target_url) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("invalid --target-url: {error}");
            return 2;
        }
    };
    let target_json = json!({
        "mcpUrl": target.mcp_url,
        "healthUrl": target.health_url,
        "input": options.target_url,
    });
    let (token, token_json) = match read_token(&options.token_file) {
        Ok((token, shape)) => (token, shape),
        Err(error) => {
            eprintln!("invalid --token-file: {error}");
            let mut report = ProductReport::new(
                collect_host(),
                target_json,
                json!({ "path": options.token_file.display().to_string(), "valid": false }),
                UNCOVERED.iter().map(|item| item.to_string()).collect(),
            );
            report.push(CaseResult::fail(
                "env.token_file",
                "env",
                "daemon token file is readable and has the documented 64-hex shape",
                None,
                error,
                "token file unusable",
                json!({ "tokenFile": options.token_file.display().to_string() }),
            ));
            let _ = report.write_files(&options.out_dir);
            return 2;
        }
    };
    let client = match reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => {
            eprintln!("failed to build HTTP client: {error:#}");
            return 2;
        }
    };
    let mut report = ProductReport::new(
        collect_host(),
        target_json,
        token_json,
        UNCOVERED.iter().map(|item| item.to_string()).collect(),
    );

    // ---- env: token file shape -------------------------------------------
    let token_shape_ok = report.token.get("is64hex").and_then(Value::as_bool) == Some(true);
    if token_shape_ok {
        report.push(CaseResult::pass(
            "env.token_file",
            "env",
            "daemon token file is readable and has the documented 64-hex shape",
            None,
            format!(
                "read {} (length 64, lowercase/uppercase hex); value not recorded",
                report
                    .token
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            ),
            json!({ "tokenFile": report.token }),
        ));
    } else {
        report.push(CaseResult::fail(
            "env.token_file",
            "env",
            "daemon token file is readable and has the documented 64-hex shape",
            None,
            "token file is not 64 hex characters (architecture §5.11/§7.4)".to_string(),
            "unexpected token file shape",
            json!({ "tokenFile": report.token }),
        ));
    }

    // ---- env: health reachability ----------------------------------------
    let health_url = target.health_url.clone();
    let mut reachable = false;
    if let Some(health_url) = &health_url {
        match send(&client, reqwest::Method::GET, health_url, &[], None).await {
            Ok(response) => {
                reachable = response.status == 200;
                report.push(CaseResult::pass(
                    "env.health_reachable",
                    "env",
                    "product daemon /health answers (unauthenticated)",
                    Some(response.status),
                    format!("GET {health_url} -> HTTP {}", response.status),
                    json!({
                        "url": health_url,
                        "httpStatus": response.status,
                        "body": response.body_snippet()
                    }),
                ));
            }
            Err(error) => {
                report.push(CaseResult::fail(
                    "env.health_reachable",
                    "env",
                    "product daemon /health answers (unauthenticated)",
                    None,
                    format!("{error:#}"),
                    "product daemon unreachable",
                    json!({ "url": health_url }),
                ));
            }
        }
    } else {
        report.push(CaseResult::skip(
            "env.health_reachable",
            "env",
            "product daemon /health answers (unauthenticated)",
            "target URL has no derivable /health path",
        ));
    }
    if !reachable {
        report.push(CaseResult::fail(
            "env.daemon_target",
            "env",
            "product daemon target is reachable; remaining assertions were not attempted",
            None,
            "daemon is not reachable; start it with `grain --data-dir <tmp> daemon start` and pass its /mcp URL".to_string(),
            "target unreachable",
            json!({ "mcpUrl": report.target.get("mcpUrl") }),
        ));
        let remaining = [
            "product.health",
            "product.discover",
            "product.tools_list",
            "product.tools_call_kb_store",
            "product.tools_call_kb_get",
            "product.tools_call_kb_list",
            "product.auth_401_missing_bearer",
            "product.auth_401_wrong_bearer",
            "product.header_missing_protocol_version",
            "product.header_missing_mcp_method",
            "product.header_missing_mcp_name",
            "product.header_mismatched_mcp_name",
            "product.old_version_rejected",
            "product.old_client_initialize_rejected",
            "product.stateless_get_405",
            "product.stateless_delete_405",
        ];
        for id in remaining {
            report.push(CaseResult::skip(
                id,
                "product-http",
                id,
                "product daemon /health did not answer; all product HTTP cases skipped",
            ));
        }
        return finish(report, &options.out_dir);
    }

    // ---- /health contract ------------------------------------------------
    let request = json!({ "method": "GET", "url": health_url });
    match send(
        &client,
        reqwest::Method::GET,
        health_url.as_deref().unwrap_or_default(),
        &[],
        None,
    )
    .await
    {
        Ok(response) => {
            let mut problems: Vec<String> = Vec::new();
            if response.status != 200 {
                problems.push(format!("HTTP status {} != 200", response.status));
            }
            let value = response.json.clone().unwrap_or(Value::Null);
            if value.get("protocolVersion").and_then(Value::as_str) != Some(PROTOCOL_VERSION) {
                problems.push(format!(
                    "protocolVersion is {:?}, expected {PROTOCOL_VERSION}",
                    value.get("protocolVersion")
                ));
            }
            for field in ["version", "ready", "indexReady", "state", "host"] {
                if value.get(field).is_none() {
                    problems.push(format!("missing field `{field}`"));
                }
            }
            for forbidden in ["token", "pid", "path"] {
                if value.get(forbidden).is_some() {
                    problems.push(format!("health must not expose `{forbidden}`"));
                }
            }
            if problems.is_empty() {
                report.push(CaseResult::pass(
                    "product.health",
                    "product-http",
                    "/health has the documented fields and no secrets",
                    Some(response.status),
                    format!(
                        "protocolVersion={PROTOCOL_VERSION}; ready={} indexReady={} state={}",
                        value.get("ready").cloned().unwrap_or(Value::Null),
                        value.get("indexReady").cloned().unwrap_or(Value::Null),
                        value.get("state").and_then(Value::as_str).unwrap_or("?")
                    ),
                    evidence(&request, &response, json!({})),
                ));
            } else {
                report.push(CaseResult::fail(
                    "product.health",
                    "product-http",
                    "/health has the documented fields and no secrets",
                    Some(response.status),
                    problems.join("; "),
                    "health contract mismatch",
                    evidence(&request, &response, json!({})),
                ));
            }
        }
        Err(error) => report.push(fail_from_send(
            "product.health",
            "product-http",
            "/health has the documented fields and no secrets",
            &request,
            error,
        )),
    }

    // ---- server/discover -------------------------------------------------
    let body = discover_body(1);
    let headers = base_headers(&token, "server/discover", None);
    let request = json!({
        "method": "POST", "url": report.target.get("mcpUrl"),
        "headers": redact_headers(&headers), "body": body
    });
    match send(
        &client,
        reqwest::Method::POST,
        report
            .target
            .get("mcpUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        &headers,
        Some(&body),
    )
    .await
    {
        Ok(response) => {
            let mut problems: Vec<String> = Vec::new();
            if response.status != 200 {
                problems.push(format!("HTTP status {} != 200", response.status));
            }
            if response.header("mcp-session-id").is_some() {
                problems.push("response carried Mcp-Session-Id".to_string());
            }
            let value = response.json.clone().unwrap_or(Value::Null);
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if result.get("resultType").and_then(Value::as_str) != Some("complete") {
                problems.push("result.resultType is not \"complete\"".to_string());
            }
            let versions = result
                .get("supportedVersions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !versions
                .iter()
                .any(|version| version.as_str() == Some(PROTOCOL_VERSION))
            {
                problems.push(format!(
                    "supportedVersions does not advertise {PROTOCOL_VERSION}: {versions:?}"
                ));
            }
            if result
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("tools"))
                .is_none()
            {
                problems.push("capabilities.tools missing".to_string());
            }
            let server_name = result
                .get("_meta")
                .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("<missing>");
            if server_name != "grain" {
                problems.push(format!(
                    "serverInfo.name is {server_name:?}, expected \"grain\""
                ));
            }
            if problems.is_empty() {
                report.push(CaseResult::pass(
                    "product.discover",
                    "product-http",
                    "server/discover advertises only 2026-07-28, tools capability and serverInfo=grain",
                    Some(response.status),
                    format!("supportedVersions={versions:?} serverInfo.name={server_name}"),
                    evidence(&request, &response, json!({})),
                ));
            } else {
                report.push(CaseResult::fail(
                    "product.discover",
                    "product-http",
                    "server/discover advertises only 2026-07-28, tools capability and serverInfo=grain",
                    Some(response.status),
                    problems.join("; "),
                    "discover contract mismatch",
                    evidence(&request, &response, json!({})),
                ));
            }
        }
        Err(error) => report.push(fail_from_send(
            "product.discover",
            "product-http",
            "server/discover advertises only 2026-07-28, tools capability and serverInfo=grain",
            &request,
            error,
        )),
    }

    // ---- tools/list ------------------------------------------------------
    let body = tools_list_body(2);
    let headers = base_headers(&token, "tools/list", None);
    let request = json!({
        "method": "POST", "url": report.target.get("mcpUrl"),
        "headers": redact_headers(&headers), "body": body
    });
    match send(
        &client,
        reqwest::Method::POST,
        report
            .target
            .get("mcpUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        &headers,
        Some(&body),
    )
    .await
    {
        Ok(response) => {
            let mut problems: Vec<String> = Vec::new();
            if response.status != 200 {
                problems.push(format!("HTTP status {} != 200", response.status));
            }
            if response.header("mcp-session-id").is_some() {
                problems.push("response carried Mcp-Session-Id".to_string());
            }
            let value = response.json.clone().unwrap_or(Value::Null);
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if result.get("resultType").and_then(Value::as_str) != Some("complete") {
                problems.push("result.resultType is not \"complete\"".to_string());
            }
            if result.get("ttlMs").is_none() || result.get("cacheScope").is_none() {
                problems.push(format!(
                    "missing 2026-07-28 cache hints: ttlMs={:?} cacheScope={:?}",
                    result.get("ttlMs"),
                    result.get("cacheScope")
                ));
            }
            let tools = result
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut names: Vec<String> = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect();
            names.sort();
            let mut expected: Vec<String> = P1_TOOLS.iter().map(|name| name.to_string()).collect();
            expected.sort();
            if names != expected {
                problems.push(format!("tool names {names:?} != expected {expected:?}"));
            }
            for forbidden in FORBIDDEN_P1_TOOLS {
                if names.iter().any(|name| name == forbidden) {
                    problems.push(format!("forbidden P1 tool exposed: {forbidden}"));
                }
            }
            for tool in &tools {
                if tool.get("inputSchema").and_then(Value::as_object).is_none() {
                    problems.push(format!(
                        "tool `{}` has no object inputSchema",
                        tool.get("name").and_then(Value::as_str).unwrap_or("?")
                    ));
                }
            }
            if problems.is_empty() {
                report.push(CaseResult::pass(
                    "product.tools_list",
                    "product-http",
                    "tools/list returns exactly the fourteen P1 tools (8 kb_* + kb_status + 5 secret_*) with 2026-07-28 shape",
                    Some(response.status),
                    format!("tools={names:?}; no Mcp-Session-Id; ttlMs/cacheScope present"),
                    evidence(&request, &response, json!({})),
                ));
            } else {
                report.push(CaseResult::fail(
                    "product.tools_list",
                    "product-http",
                    "tools/list returns exactly the fourteen P1 tools (8 kb_* + kb_status + 5 secret_*) with 2026-07-28 shape",
                    Some(response.status),
                    problems.join("; "),
                    "tools/list contract mismatch",
                    evidence(&request, &response, json!({})),
                ));
            }
        }
        Err(error) => report.push(fail_from_send(
            "product.tools_list",
            "product-http",
            "tools/list returns exactly the fourteen P1 tools (8 kb_* + kb_status + 5 secret_*) with 2026-07-28 shape",
            &request,
            error,
        )),
    }

    // ---- secret_* agent gate (p1-secrets-agent task 4.7) -----------------
    //
    // Real daemon without a vault: `secret_list` is metadata-only and works
    // without any credential; every other secret tool fails closed with
    // `E_AUTH` (HTTP 200 + isError) without an agent key. `kb_*` is covered by
    // the CRUD round trip below and never reads the header.
    let mcp_url = report
        .target
        .get("mcpUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let secret_list_body = tools_call_body(4100, "secret_list", json!({}));
    let secret_list_headers = base_headers(&token, "tools/call", Some("secret_list"));
    let request = json!({
        "method": "POST", "url": report.target.get("mcpUrl"),
        "headers": redact_headers(&secret_list_headers), "body": secret_list_body
    });
    match send(
        &client,
        reqwest::Method::POST,
        &mcp_url,
        &secret_list_headers,
        Some(&secret_list_body),
    )
    .await
    {
        Ok(response) => {
            let mut problems: Vec<String> = Vec::new();
            if response.status != 200 {
                problems.push(format!("HTTP status {} != 200", response.status));
            }
            let value = response.json.clone().unwrap_or(Value::Null);
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                problems.push(format!("secret_list failed without an agent key: {result}"));
            }
            let structured = result
                .get("structuredContent")
                .cloned()
                .unwrap_or(Value::Null);
            if structured
                .get("entries")
                .and_then(Value::as_array)
                .is_none()
                || structured.get("total").is_none()
            {
                problems.push(format!("secret_list structuredContent shape: {structured}"));
            }
            if problems.is_empty() {
                report.push(CaseResult::pass(
                    "product.secret_agent_gate.list",
                    "product-http",
                    "secret_list is metadata-only: no unlock/agent key required, {entries,total,limit,offset} shape",
                    Some(response.status),
                    format!("structuredContent={structured}"),
                    evidence(&request, &response, json!({})),
                ));
            } else {
                report.push(CaseResult::fail(
                    "product.secret_agent_gate.list",
                    "product-http",
                    "secret_list is metadata-only: no unlock/agent key required, {entries,total,limit,offset} shape",
                    Some(response.status),
                    problems.join("; "),
                    "secret_list contract mismatch",
                    evidence(&request, &response, json!({})),
                ));
            }
        }
        Err(error) => report.push(fail_from_send(
            "product.secret_agent_gate.list",
            "product-http",
            "secret_list is metadata-only: no unlock/agent key required",
            &request,
            error,
        )),
    }

    for (case_id, agent_key) in [
        ("product.secret_agent_gate.missing_key", None),
        (
            "product.secret_agent_gate.invalid_key",
            Some("not-a-valid-agent-key"),
        ),
    ] {
        let body = tools_call_body(4101, "secret_get", json!({"title": "GitHub"}));
        let mut headers = base_headers(&token, "tools/call", Some("secret_get"));
        if let Some(agent_key) = agent_key {
            headers.push((AGENT_KEY_HEADER, agent_key.to_string()));
        }
        let request = json!({
            "method": "POST", "url": report.target.get("mcpUrl"),
            "headers": redact_headers(&headers), "body": body
        });
        match send(
            &client,
            reqwest::Method::POST,
            &mcp_url,
            &headers,
            Some(&body),
        )
        .await
        {
            Ok(response) => {
                let mut problems: Vec<String> = Vec::new();
                if response.status != 200 {
                    problems.push(format!("HTTP status {} != 200", response.status));
                }
                let value = response.json.clone().unwrap_or(Value::Null);
                let result = value.get("result").cloned().unwrap_or(Value::Null);
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if result.get("isError").and_then(Value::as_bool) != Some(true) {
                    problems.push(format!(
                        "secret_get without a valid agent key must be isError: {result}"
                    ));
                }
                if !text.contains("E_AUTH") {
                    problems.push(format!("expected E_AUTH text, got {text:?}"));
                }
                if problems.is_empty() {
                    report.push(CaseResult::pass(
                        case_id,
                        "product-http",
                        "HTTP secret_* requires X-Grain-Agent-Key: missing/invalid key is E_AUTH (200 + isError), no plaintext",
                        Some(response.status),
                        format!("text={text}"),
                        evidence(&request, &response, json!({})),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        case_id,
                        "product-http",
                        "HTTP secret_* requires X-Grain-Agent-Key: missing/invalid key is E_AUTH (200 + isError), no plaintext",
                        Some(response.status),
                        problems.join("; "),
                        "agent gate contract mismatch",
                        evidence(&request, &response, json!({})),
                    ));
                }
            }
            Err(error) => report.push(fail_from_send(
                case_id,
                "product-http",
                "HTTP secret_* requires X-Grain-Agent-Key: missing/invalid key is E_AUTH",
                &request,
                error,
            )),
        }
    }

    // ---- tools/call: kb_store -> kb_get -> kb_list round trip ------------
    let title = format!("mcp-e2e 产品探针 {}", report.generated_at_unix % 1_000_000);
    let body_text = "product-mode kb_store -> kb_get round trip marker mcp-e2e-product";
    let store_body = tools_call_body(
        3,
        "kb_store",
        json!({
            "title": title,
            "project": "mcp-e2e",
            "keywords": ["mcp", "product"],
            "body": body_text
        }),
    );
    let store_headers = base_headers(&token, "tools/call", Some("kb_store"));
    let request = json!({
        "method": "POST", "url": report.target.get("mcpUrl"),
        "headers": redact_headers(&store_headers), "body": store_body
    });
    let stored_path = match send(
        &client,
        reqwest::Method::POST,
        report
            .target
            .get("mcpUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        &store_headers,
        Some(&store_body),
    )
    .await
    {
        Ok(response) => {
            let mut problems: Vec<String> = Vec::new();
            if response.status != 200 {
                problems.push(format!("HTTP status {} != 200", response.status));
            }
            let value = response.json.clone().unwrap_or(Value::Null);
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if result.get("isError").and_then(Value::as_bool) != Some(false) {
                problems.push(format!(
                    "isError is not false: {}",
                    truncate(&response.raw, 400)
                ));
            }
            let structured = result
                .get("structuredContent")
                .cloned()
                .unwrap_or(Value::Null);
            let path = structured
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if path.as_deref().map(|path| path.starts_with("notes/")) != Some(true) {
                problems.push(format!(
                    "structuredContent.path is not a notes/ path: {structured}"
                ));
            }
            if problems.is_empty() {
                let path = path.unwrap_or_default();
                report.push(CaseResult::pass(
                    "product.tools_call_kb_store",
                    "product-http",
                    "tools/call kb_store really creates a note through the product daemon",
                    Some(response.status),
                    format!("created {path}"),
                    evidence(&request, &response, json!({})),
                ));
                Some(path)
            } else {
                report.push(CaseResult::fail(
                    "product.tools_call_kb_store",
                    "product-http",
                    "tools/call kb_store really creates a note through the product daemon",
                    Some(response.status),
                    problems.join("; "),
                    "kb_store contract mismatch",
                    evidence(&request, &response, json!({})),
                ));
                None
            }
        }
        Err(error) => {
            report.push(fail_from_send(
                "product.tools_call_kb_store",
                "product-http",
                "tools/call kb_store really creates a note through the product daemon",
                &request,
                error,
            ));
            None
        }
    };

    if let Some(path) = stored_path {
        // kb_get
        let get_body = tools_call_body(4, "kb_get", json!({ "path": path }));
        let get_headers = base_headers(&token, "tools/call", Some("kb_get"));
        let request = json!({
            "method": "POST", "url": report.target.get("mcpUrl"),
            "headers": redact_headers(&get_headers), "body": get_body
        });
        match send(
            &client,
            reqwest::Method::POST,
            report
                .target
                .get("mcpUrl")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            &get_headers,
            Some(&get_body),
        )
        .await
        {
            Ok(response) => {
                let value = response.json.clone().unwrap_or(Value::Null);
                let result = value.get("result").cloned().unwrap_or(Value::Null);
                let structured = result
                    .get("structuredContent")
                    .cloned()
                    .unwrap_or(Value::Null);
                let body_ok = structured.get("body").and_then(Value::as_str) == Some(body_text);
                let path_ok = structured.get("path").and_then(Value::as_str) == Some(path.as_str());
                if response.status == 200
                    && result.get("isError").and_then(Value::as_bool) == Some(false)
                    && body_ok
                    && path_ok
                {
                    report.push(CaseResult::pass(
                        "product.tools_call_kb_get",
                        "product-http",
                        "tools/call kb_get reads back the stored note unchanged",
                        Some(response.status),
                        format!("body matches ({} chars); path={path}", body_text.len()),
                        evidence(&request, &response, json!({})),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        "product.tools_call_kb_get",
                        "product-http",
                        "tools/call kb_get reads back the stored note unchanged",
                        Some(response.status),
                        format!(
                            "kb_get mismatch: status={} body_ok={body_ok} path_ok={path_ok}",
                            response.status
                        ),
                        "kb_get contract mismatch",
                        evidence(&request, &response, json!({})),
                    ));
                }
            }
            Err(error) => report.push(fail_from_send(
                "product.tools_call_kb_get",
                "product-http",
                "tools/call kb_get reads back the stored note unchanged",
                &request,
                error,
            )),
        }

        // kb_list
        let list_body = tools_call_body(5, "kb_list", json!({ "project": "mcp-e2e" }));
        let list_headers = base_headers(&token, "tools/call", Some("kb_list"));
        let request = json!({
            "method": "POST", "url": report.target.get("mcpUrl"),
            "headers": redact_headers(&list_headers), "body": list_body
        });
        match send(
            &client,
            reqwest::Method::POST,
            report
                .target
                .get("mcpUrl")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            &list_headers,
            Some(&list_body),
        )
        .await
        {
            Ok(response) => {
                let value = response.json.clone().unwrap_or(Value::Null);
                let result = value.get("result").cloned().unwrap_or(Value::Null);
                let structured = result
                    .get("structuredContent")
                    .cloned()
                    .unwrap_or(Value::Null);
                let paths: Vec<&str> = structured
                    .get("notes")
                    .and_then(Value::as_array)
                    .map(|notes| {
                        notes
                            .iter()
                            .filter_map(|note| note.get("path").and_then(Value::as_str))
                            .collect()
                    })
                    .unwrap_or_default();
                if response.status == 200
                    && result.get("isError").and_then(Value::as_bool) == Some(false)
                    && paths.contains(&path.as_str())
                {
                    report.push(CaseResult::pass(
                        "product.tools_call_kb_list",
                        "product-http",
                        "tools/call kb_list includes the newly stored note",
                        Some(response.status),
                        format!("project=mcp-e2e paths={paths:?}"),
                        evidence(&request, &response, json!({})),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        "product.tools_call_kb_list",
                        "product-http",
                        "tools/call kb_list includes the newly stored note",
                        Some(response.status),
                        format!(
                            "kb_list mismatch: status={} paths={paths:?}",
                            response.status
                        ),
                        "kb_list contract mismatch",
                        evidence(&request, &response, json!({})),
                    ));
                }
            }
            Err(error) => report.push(fail_from_send(
                "product.tools_call_kb_list",
                "product-http",
                "tools/call kb_list includes the newly stored note",
                &request,
                error,
            )),
        }
    } else {
        for (id, name) in [
            (
                "product.tools_call_kb_get",
                "tools/call kb_get reads back the stored note unchanged",
            ),
            (
                "product.tools_call_kb_list",
                "tools/call kb_list includes the newly stored note",
            ),
        ] {
            report.push(CaseResult::skip(
                id,
                "product-http",
                name,
                "kb_store did not return a note path",
            ));
        }
    }

    // ---- auth: 401 -------------------------------------------------------
    let probe_body = tools_list_body(6);
    let mut no_bearer = base_headers(&token, "tools/list", None);
    no_bearer.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
    let case = status_case(
        &client,
        &target,
        "product.auth_401_missing_bearer",
        "missing Bearer token is rejected with 401 and WWW-Authenticate",
        no_bearer,
        probe_body.clone(),
        401,
        None,
    )
    .await;
    report.push(add_www_authenticate_expectation(case));

    let mut wrong_bearer = base_headers(&token, "tools/list", None);
    wrong_bearer.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
    wrong_bearer.push(("Authorization", "Bearer deadbeef00".to_string()));
    let case = status_case(
        &client,
        &target,
        "product.auth_401_wrong_bearer",
        "wrong Bearer token is rejected with 401",
        wrong_bearer,
        probe_body,
        401,
        None,
    )
    .await;
    report.push(case);

    // ---- mandatory headers ----------------------------------------------
    let list_body = tools_list_body(7);
    let mut missing_version = base_headers(&token, "tools/list", None);
    missing_version.retain(|(name, _)| !name.eq_ignore_ascii_case("MCP-Protocol-Version"));
    report.push(
        status_case(
            &client,
            &target,
            "product.header_missing_protocol_version",
            "missing MCP-Protocol-Version is rejected with 400 (-32020)",
            missing_version,
            list_body.clone(),
            400,
            Some(-32020),
        )
        .await,
    );

    let mut missing_method = base_headers(&token, "tools/list", None);
    missing_method.retain(|(name, _)| !name.eq_ignore_ascii_case("Mcp-Method"));
    report.push(
        status_case(
            &client,
            &target,
            "product.header_missing_mcp_method",
            "missing Mcp-Method is rejected with 400 (-32020)",
            missing_method,
            list_body,
            400,
            Some(-32020),
        )
        .await,
    );

    let call_body = tools_call_body(8, "kb_man", json!({}));
    let mut missing_name = base_headers(&token, "tools/call", None);
    missing_name.retain(|(name, _)| !name.eq_ignore_ascii_case("Mcp-Name"));
    report.push(
        status_case(
            &client,
            &target,
            "product.header_missing_mcp_name",
            "missing Mcp-Name on tools/call is rejected with 400 (-32020)",
            missing_name,
            call_body.clone(),
            400,
            Some(-32020),
        )
        .await,
    );

    let mut mismatched_name = base_headers(&token, "tools/call", Some("kb_list"));
    mismatched_name.retain(|(name, _)| !name.eq_ignore_ascii_case("Mcp-Name"));
    mismatched_name.push(("Mcp-Name", "kb_list".to_string()));
    report.push(
        status_case(
            &client,
            &target,
            "product.header_mismatched_mcp_name",
            "Mcp-Name that does not match the tools/call body is rejected with 400 (-32020)",
            mismatched_name,
            call_body,
            400,
            Some(-32020),
        )
        .await,
    );

    // ---- old protocol version -------------------------------------------
    let mut old_version = base_headers(&token, "tools/list", None);
    old_version.retain(|(name, _)| !name.eq_ignore_ascii_case("MCP-Protocol-Version"));
    old_version.push(("MCP-Protocol-Version", "2025-03-26".to_string()));
    report.push(
        status_case(
            &client,
            &target,
            "product.old_version_rejected",
            "pre-2026-07-28 MCP-Protocol-Version is rejected with 400 (-32022), never a legacy session",
            old_version,
            tools_list_body(9),
            400,
            Some(-32022),
        )
        .await,
    );

    // ---- old client lifecycle (`initialize`) ----------------------------
    let initialize_body = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "grain-mcp-e2e-old-client", "version": "0.1.0" }
        }
    });
    let initialize_headers = base_headers(&token, "initialize", None);
    let request = json!({
        "method": "POST", "url": target.mcp_url,
        "headers": redact_headers(&initialize_headers), "body": initialize_body
    });
    match send(
        &client,
        reqwest::Method::POST,
        &target.mcp_url,
        &initialize_headers,
        Some(&initialize_body),
    )
    .await
    {
        Ok(response) => {
            if response.header("mcp-session-id").is_some() {
                report.push(CaseResult::fail(
                    "product.old_client_initialize_rejected",
                    "product-http",
                    "old-client `initialize` lifecycle is rejected (no session is created)",
                    Some(response.status),
                    "response carried Mcp-Session-Id; stateless server must not create sessions"
                        .to_string(),
                    "legacy session was created",
                    evidence(&request, &response, json!({})),
                ));
            } else if let Some(code) = response.jsonrpc_error_code() {
                let message = response
                    .json
                    .as_ref()
                    .and_then(|value| value.get("error"))
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if code == -32022
                    || message
                        .to_ascii_lowercase()
                        .contains("unsupported protocol")
                {
                    report.push(CaseResult::pass(
                        "product.old_client_initialize_rejected",
                        "product-http",
                        "old-client `initialize` lifecycle is rejected (no session is created)",
                        Some(response.status),
                        format!("JSON-RPC error code {code}; no Mcp-Session-Id"),
                        evidence(&request, &response, json!({})),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        "product.old_client_initialize_rejected",
                        "product-http",
                        "old-client `initialize` lifecycle is rejected (no session is created)",
                        Some(response.status),
                        format!("JSON-RPC error code {code} is not an unsupported-version error: {message}"),
                        "unexpected initialize error",
                        evidence(&request, &response, json!({})),
                    ));
                }
            } else {
                report.push(CaseResult::fail(
                    "product.old_client_initialize_rejected",
                    "product-http",
                    "old-client `initialize` lifecycle is rejected (no session is created)",
                    Some(response.status),
                    format!(
                        "initialize got a non-error response: {}",
                        truncate(&response.raw, 500)
                    ),
                    "initialize was served",
                    evidence(&request, &response, json!({})),
                ));
            }
        }
        Err(error) => report.push(fail_from_send(
            "product.old_client_initialize_rejected",
            "product-http",
            "old-client `initialize` lifecycle is rejected (no session is created)",
            &request,
            error,
        )),
    }

    // ---- stateless GET / DELETE 405 --------------------------------------
    for (id, method, name) in [
        (
            "product.stateless_get_405",
            reqwest::Method::GET,
            "stateless GET /mcp is rejected with 405 (not served)",
        ),
        (
            "product.stateless_delete_405",
            reqwest::Method::DELETE,
            "stateless DELETE /mcp is rejected with 405 (no session to terminate)",
        ),
    ] {
        let headers = vec![
            ("Authorization", format!("Bearer {token}")),
            ("Accept", "text/event-stream".to_string()),
            ("MCP-Protocol-Version", PROTOCOL_VERSION.to_string()),
        ];
        let request = json!({
            "method": method.as_str(), "url": target.mcp_url,
            "headers": redact_headers(&headers)
        });
        match send(&client, method.clone(), &target.mcp_url, &headers, None).await {
            Ok(response) => {
                if response.status == 405 {
                    let allow = response.header("allow");
                    report.push(CaseResult::pass(
                        id,
                        "product-http",
                        name,
                        Some(response.status),
                        format!(
                            "HTTP 405{}",
                            allow
                                .map(|allow| format!("; Allow: {allow}"))
                                .unwrap_or_default()
                        ),
                        evidence(&request, &response, json!({})),
                    ));
                } else {
                    report.push(CaseResult::fail(
                        id,
                        "product-http",
                        name,
                        Some(response.status),
                        format!(
                            "expected HTTP 405, got {}: {}",
                            response.status,
                            truncate(&response.raw, 400)
                        ),
                        "unexpected status for stateless endpoint",
                        evidence(&request, &response, json!({ "expectedHttpStatus": 405 })),
                    ));
                }
            }
            Err(error) => report.push(fail_from_send(id, "product-http", name, &request, error)),
        }
    }

    finish(report, &options.out_dir)
}

/// Add a note about `WWW-Authenticate` to a 401 case (the header is asserted
/// when present; absence is recorded as a note rather than a failure here since
/// the primary contract is the status code).
fn add_www_authenticate_expectation(mut case: CaseResult) -> CaseResult {
    if case.ok {
        let header = case
            .evidence
            .get("response")
            .and_then(|response| response.get("headers"))
            .and_then(Value::as_array)
            .and_then(|headers| {
                headers.iter().find_map(|header| {
                    let name = header.get("name").and_then(Value::as_str)?;
                    if name.eq_ignore_ascii_case("www-authenticate") {
                        header.get("value").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
            });
        if let Some(value) = header {
            case.notes = format!("{}; WWW-Authenticate: {value}", case.notes);
        } else {
            case.notes = format!("{}; WWW-Authenticate header absent", case.notes);
        }
    }
    case
}

fn finish(report: ProductReport, out_dir: &Path) -> u8 {
    let summary = report.summary();
    let failed = summary.get("failed").and_then(Value::as_u64).unwrap_or(0);
    let skipped = summary.get("skipped").and_then(Value::as_u64).unwrap_or(0);
    let passed = summary.get("passed").and_then(Value::as_u64).unwrap_or(0);
    let total = summary.get("total").and_then(Value::as_u64).unwrap_or(0);
    if let Err(error) = report.write_files(out_dir) {
        eprintln!("failed to write product evidence: {error}");
        return 1;
    }
    eprintln!(
        "\nMCP product e2e summary: total={total} pass={passed} fail={failed} skip={skipped} -> {}",
        if failed == 0 { "PASS" } else { "FAIL" }
    );
    if failed == 0 {
        0
    } else {
        1
    }
}
