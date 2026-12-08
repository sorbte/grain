//! Product-level end-to-end tests for the daemon surfaces.
//!
//! Every test uses a temporary data directory and a real daemon process/thread:
//! - in-process tests start `daemon::run_foreground` on a thread (same binary);
//! - cross-process tests re-exec the test binary as a child daemon/stdio proxy,
//!   which is the only way to exercise the OS-level single-instance lock and
//!   stdin/stdout discipline.
//!
//! No user data is touched; ports are allocated from the ephemeral range.

#![cfg(test)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use grain_core::config::Settings;
use grain_core::constants::{MCP_BODY_MIN_BYTES, PROTOCOL_VERSION};
use grain_core::ipc_client::{self, IpcClient};
use grain_core::layout::DataDir;
use serde_json::{json, Value};
use tempfile::TempDir;

const CHILD_ENV_DIR: &str = "GRAIN_TEST_TARGET_DIR";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn prepare_data_dir(root: &Path, port: u16, mutate: impl FnOnce(&mut Settings)) -> DataDir {
    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("ensure runtime dirs");
    let mut settings = Settings::new();
    settings
        .set("daemon.port", json!(port))
        .expect("valid port");
    settings
        .set("daemon.startTimeoutSeconds", json!(30))
        .expect("valid timeout");
    // Force the loopback TCP IPC fallback on both platforms so the test does
    // not depend on AF_UNIX availability.
    settings
        .set("ipc.mode", json!("http"))
        .expect("valid ipc mode");
    mutate(&mut settings);
    settings
        .save(&data.settings_path())
        .expect("write settings");
    data
}

struct Daemon {
    dir: TempDir,
    data: DataDir,
    port: u16,
    join: Option<JoinHandle<i32>>,
}

impl Daemon {
    fn start() -> Self {
        Self::start_with(|_| {})
    }

    fn start_with(mutate: impl FnOnce(&mut Settings)) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let port = free_port();
        let data = prepare_data_dir(dir.path(), port, mutate);
        let path = dir.path().to_path_buf();
        let join = std::thread::Builder::new()
            .name("grain-daemon-test".to_string())
            .spawn(move || crate::daemon::run_foreground(Some(path)))
            .expect("spawn daemon thread");
        let mut daemon = Self {
            dir,
            data,
            port,
            join: Some(join),
        };
        daemon.wait_ready();
        daemon
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last = String::new();
        loop {
            if let Ok(Some(record)) = ipc_client::read_daemon_record(&self.data) {
                if record.port != 0 {
                    self.port = record.port;
                    match ipc_client::http_health(&self.data) {
                        Ok(Some(health)) if health.ready => return,
                        Ok(Some(health)) => {
                            last = format!("state={}", health.state.as_str());
                        }
                        Ok(None) => last = "health 未响应".to_string(),
                        Err(error) => last = error.to_string(),
                    }
                }
            }
            if let Some(join) = &self.join {
                if join.is_finished() {
                    panic!("daemon 线程提前退出（{last}）；见 stderr 中的启动错误");
                }
            }
            if Instant::now() >= deadline {
                panic!("daemon 未在 30 秒内就绪（{last}）");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn token(&self) -> String {
        ipc_client::read_token(&self.data).expect("token")
    }

    fn ipc(&self) -> IpcClient {
        IpcClient::connect(&self.data).expect("connect IPC")
    }

    fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.join.is_none() {
            return;
        }
        let _ = ipc_client::stop_daemon(&self.data);
        if let Some(join) = self.join.take() {
            let code = join_with_timeout(join, Duration::from_secs(15));
            assert_eq!(code, Some(0), "daemon 应正常退出");
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn join_with_timeout(join: JoinHandle<i32>, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    while !join.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    join.join().ok()
}

// ---------------------------------------------------------------------------
// Raw HTTP helper
// ---------------------------------------------------------------------------

struct HttpReply {
    status: u16,
    body: String,
}

fn http_call(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpReply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    match body {
        Some(body) => {
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
            request.push_str("Connection: close\r\n\r\n");
            request.push_str(body);
        }
        None => request.push_str("Connection: close\r\n\r\n"),
    }
    stream.write_all(request.as_bytes()).expect("write request");
    stream.flush().ok();
    read_http_reply(&mut stream)
}

fn read_http_reply(stream: &mut TcpStream) -> HttpReply {
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = String::from_utf8_lossy(&raw[(split + 4).min(raw.len())..]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    HttpReply { status, body }
}

fn mcp_headers(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Authorization", format!("Bearer {token}")),
        ("Content-Type", "application/json".to_string()),
        ("Accept", "application/json, text/event-stream".to_string()),
    ]
}

fn header_pairs<'a>(headers: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}

fn mcp_body(id: u64, method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    })
    .to_string()
}

fn meta_for(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": { "name": "grain-server-tests", "version": "0.1.0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn discover_body(id: u64) -> String {
    mcp_body(
        id,
        "server/discover",
        json!({ "_meta": meta_for(PROTOCOL_VERSION) }),
    )
}

fn tools_list_body(id: u64) -> String {
    mcp_body(
        id,
        "tools/list",
        json!({ "_meta": meta_for(PROTOCOL_VERSION) }),
    )
}

fn tools_call_body(id: u64, name: &str, arguments: Value) -> String {
    mcp_body(
        id,
        "tools/call",
        json!({ "name": name, "arguments": arguments, "_meta": meta_for(PROTOCOL_VERSION) }),
    )
}

fn valid_mcp_post(
    port: u16,
    token: &str,
    body: &str,
    extra: &[(&'static str, String)],
) -> HttpReply {
    let mut headers = mcp_headers(token);
    headers.push(("MCP-Protocol-Version", PROTOCOL_VERSION.to_string()));
    headers.extend(extra.iter().cloned());
    http_call(port, "POST", "/mcp", &header_pairs(&headers), Some(body))
}

fn jsonrpc_error_code(body: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(body).ok()?;
    value.get("error")?.get("code")?.as_i64()
}

// ---------------------------------------------------------------------------
// Child helpers (re-exec this test binary)
// ---------------------------------------------------------------------------

fn child_command(test_name: &str, dir: &Path) -> Command {
    let exe = std::env::current_exe().expect("current test binary");
    let filter = format!("e2e_tests::{test_name}");
    let mut command = Command::new(exe);
    command
        .args([
            "--ignored".to_string(),
            "--exact".to_string(),
            "--nocapture".to_string(),
            filter,
        ])
        .env(CHILD_ENV_DIR, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_child_stderr(child: &mut Child) -> String {
    match child.stderr.take() {
        Some(stderr) => {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
            text
        }
        None => String::new(),
    }
}

/// Child daemon entry point; only runs when spawned by a parent test.
#[test]
#[ignore = "spawned by the parent e2e test as a separate process"]
fn daemon_child() {
    let Ok(dir) = std::env::var(CHILD_ENV_DIR) else {
        return;
    };
    let code = crate::daemon::run_foreground(Some(PathBuf::from(dir)));
    std::process::exit(code);
}

/// Child stdio-proxy entry point; only runs when spawned by a parent test.
#[test]
#[ignore = "spawned by the parent e2e test as a separate process"]
fn stdio_child() {
    let Ok(dir) = std::env::var(CHILD_ENV_DIR) else {
        return;
    };
    let code = crate::stdio_proxy::run(Some(PathBuf::from(dir)));
    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn daemon_lifecycle_health_ipc_and_clean_exit() {
    let daemon = Daemon::start();
    let pid = std::process::id();

    // /health is unauthenticated and reports ready/indexReady without secrets.
    let health = ipc_client::http_health(&daemon.data)
        .expect("health")
        .expect("daemon running");
    assert!(health.ready, "ready=true");
    assert!(
        health.index_ready,
        "indexReady=true after startup reconciliation"
    );
    assert_eq!(health.protocol_version, PROTOCOL_VERSION);
    let health_body = http_call(daemon.port, "GET", "/health", &[], None);
    assert_eq!(health_body.status, 200);
    assert!(!health_body.body.contains("token"));
    assert!(!health_body.body.contains("pid"));
    let raw_health: Value = serde_json::from_str(&health_body.body).expect("health json");
    assert_eq!(raw_health["ready"], true);
    assert_eq!(raw_health["protocolVersion"], PROTOCOL_VERSION);

    // daemon.json + token + IPC endpoint record.
    let record = ipc_client::read_daemon_record(&daemon.data)
        .expect("daemon.json")
        .expect("record present");
    // The in-process daemon records the test process pid.
    assert_eq!(record.pid, Some(pid));
    assert_eq!(record.port, daemon.port);
    assert_eq!(record.protocol_version, PROTOCOL_VERSION);
    assert_eq!(record.state, grain_core::types::HealthState::Ready);
    let token = daemon.token();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(grain_core::ipc_client::read_ipc_record(&daemon.data)
        .expect("ipc record")
        .is_some());

    // IPC reads and mcp.info expose no token value.
    let mut ipc = daemon.ipc();
    let runtime_info: grain_core::types::RuntimeInfo =
        ipc.call("runtime.info", None).expect("runtime.info");
    assert_eq!(runtime_info.protocol_version, PROTOCOL_VERSION);
    let info: grain_core::types::McpInfo = ipc.call("mcp.info", None).expect("mcp.info");
    // P1 exposes exactly the fourteen tools (eight kb_* + kb_status + five
    // secret_*); staging_* stays out.
    assert_eq!(info.tools.len(), grain_core::constants::P1_TOOLS.len());
    for tool in &info.tools {
        assert!(
            tool.starts_with("kb_") || tool.starts_with("secret_"),
            "{tool}"
        );
    }
    for forbidden in grain_core::constants::STAGING_TOOLS {
        assert!(!info.tools.iter().any(|tool| tool == forbidden));
    }
    assert!(!serde_json::to_string(&info).unwrap().contains(&token));
    let port_value: Value = ipc
        .call("settings.get", Some(json!({ "key": "daemon.port" })))
        .expect("settings.get");
    assert_eq!(port_value.as_u64(), Some(daemon.port as u64));

    // Writer path through a real daemon: settings.set persists via the single
    // writer thread and is visible to the next read.
    let set: Value = ipc
        .call_raw(
            "settings.set",
            Some(json!({ "key": "trash.keepDays", "value": 7 })),
        )
        .expect("settings.set");
    assert!(set.is_object(), "{set}");
    let keep: Value = ipc
        .call("settings.get", Some(json!({ "key": "trash.keepDays" })))
        .expect("settings.get after set");
    assert_eq!(keep.as_u64(), Some(7));

    // Read dispatch paths used by CLI status/doctor/disk commands.
    let status: Value = ipc.call("index.status", None).expect("index.status");
    assert!(status.get("indexReady").is_some(), "{status}");
    let usage: Value = ipc.call("disk.usage", None).expect("disk.usage");
    assert!(usage["dataDir"].is_string(), "{usage}");
    // `p2-disk-quota`: the additive `quota` object is part of the same IPC
    // result the CLI serializes (12 existing fields stay unchanged).
    for field in [
        "dataDir",
        "notes",
        "secrets",
        "authority",
        "objects",
        "index",
        "audit",
        "drift",
        "trash",
        "shares",
        "backup",
        "freeBytes",
        "quota",
    ] {
        assert!(usage.get(field).is_some(), "disk.usage 缺少 {field}");
    }
    let quota = &usage["quota"];
    for field in ["trash", "drift", "storage", "backup"] {
        assert!(quota.get(field).is_some(), "disk.usage quota 缺少 {field}");
    }
    for field in ["usedBytes", "maxBytes", "keepDays", "over"] {
        assert!(
            quota["trash"].get(field).is_some(),
            "quota.trash 缺少 {field}"
        );
        assert!(
            quota["drift"].get(field).is_some(),
            "quota.drift 缺少 {field}"
        );
    }
    for field in ["freeBytes", "minFreeBytes", "below", "objectGcDays"] {
        assert!(
            quota["storage"].get(field).is_some(),
            "quota.storage 缺少 {field}"
        );
    }
    for field in ["maxBytes", "partMaxBytes", "maxParts"] {
        assert!(
            quota["backup"].get(field).is_some(),
            "quota.backup 缺少 {field}"
        );
    }
    assert!(quota["backup"].get("over").is_none());
    // Default effective settings from appendix A.
    assert_eq!(quota["trash"]["maxBytes"], json!(1024u64 * 1024 * 1024));
    assert_eq!(quota["drift"]["maxBytes"], json!(512u64 * 1024 * 1024));
    assert_eq!(
        quota["storage"]["minFreeBytes"],
        json!(256u64 * 1024 * 1024)
    );
    assert_eq!(
        quota["backup"]["maxBytes"],
        json!(128u64 * 1024 * 1024 * 1024)
    );
    assert_eq!(
        quota["backup"]["partMaxBytes"],
        json!(2u64 * 1024 * 1024 * 1024)
    );
    assert_eq!(quota["backup"]["maxParts"], json!(64));
    // Zero/positive limits: over/below are derived from the measured values.
    let free = usage["freeBytes"].as_u64().expect("freeBytes");
    let min_free = quota["storage"]["minFreeBytes"]
        .as_u64()
        .expect("minFreeBytes");
    assert_eq!(quota["storage"]["freeBytes"], json!(free));
    assert_eq!(
        quota["storage"]["below"],
        json!(min_free > 0 && free < min_free)
    );
    let doctor: Value = ipc
        .call(
            "doctor.check",
            Some(json!({ "deep": false, "perf": false, "fixAcl": false })),
        )
        .expect("doctor.check");
    assert!(doctor.get("ok").is_some(), "{doctor}");

    // Maintenance write path: rebuild on an empty data directory.
    let rebuild: Value = ipc
        .call_raw("index.rebuild", Some(json!({ "acceptExternal": false })))
        .expect("index.rebuild");
    assert_eq!(rebuild["rows"], 0, "{rebuild}");

    // daemon.log exists, records lifecycle events, and never contains the token.
    let log = std::fs::read_to_string(daemon.data.daemon_log_path()).expect("daemon.log");
    assert!(log.contains("daemon 启动中"), "{log}");
    assert!(!log.contains(&token), "daemon.log 不得包含 token");

    daemon.stop();
}

#[test]
fn second_instance_is_locked_with_pid() {
    let dir = TempDir::new().expect("temp dir");
    let port = free_port();
    let data = prepare_data_dir(dir.path(), port, |_| {});
    let mut first = child_command("daemon_child", dir.path())
        .spawn()
        .expect("spawn first daemon");
    wait_ready_in(&data, Duration::from_secs(30));
    let holder = ipc_client::read_daemon_record(&data)
        .expect("daemon.json")
        .expect("record")
        .pid
        .expect("holder pid");

    // Cross-process exclusive lock: the parent process must not acquire it.
    match grain_core::platform::acquire_lock(&data.daemon_lock_path()) {
        Ok(_lock) => panic!(
            "单实例锁未阻止第二个进程：{}（综合验证失败）",
            data.daemon_lock_path().display()
        ),
        Err(error) => assert_eq!(
            error.code,
            grain_core::ErrorCode::Locked,
            "跨进程锁应以 E_LOCKED 失败，实际：{error}"
        ),
    }

    let mut second = child_command("daemon_child", dir.path())
        .spawn()
        .expect("spawn second daemon");
    let code = wait_child_exit(&mut second, Duration::from_secs(20));
    let stderr = read_child_stderr(&mut second);
    assert_eq!(code, Some(3), "第二个实例应以退出码 3 失败：{stderr}");
    assert!(
        stderr.contains("E_LOCKED"),
        "第二个实例应返回 E_LOCKED：{stderr}"
    );
    assert!(
        stderr.contains(&holder.to_string()),
        "E_LOCKED 应带持有者 pid {holder}：{stderr}"
    );

    // The first daemon is still healthy and can be stopped idempotently.
    assert!(ipc_client::http_health(&data).unwrap().is_some());
    ipc_client::stop_daemon(&data).expect("stop first daemon");
    let code = wait_child_exit(&mut first, Duration::from_secs(20));
    assert_eq!(code, Some(0), "第一个 daemon 应优雅退出 0");
}

#[test]
fn crashed_daemon_lock_is_released_for_next_start() {
    let dir = TempDir::new().expect("temp dir");
    let port = free_port();
    let data = prepare_data_dir(dir.path(), port, |_| {});
    let mut child = child_command("daemon_child", dir.path())
        .spawn()
        .expect("spawn daemon");
    wait_ready_in(&data, Duration::from_secs(30));
    // Simulate a crash: the OS releases the exclusive lock on process death.
    child.kill().expect("kill daemon");
    let _ = wait_child_exit(&mut child, Duration::from_secs(10));
    // Residue (daemon.lock contents, ipc.json) must not block the next start.
    let daemon = Daemon::start_in(dir, port);
    assert!(ipc_client::http_health(&daemon.data).unwrap().is_some());
    daemon.stop();
}

fn wait_ready_in(data: &DataDir, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match ipc_client::http_health(data) {
            Ok(Some(health)) if health.ready => return,
            Ok(Some(health)) => {
                if Instant::now() >= deadline {
                    panic!("daemon 未就绪：state={}", health.state.as_str());
                }
            }
            other => {
                if Instant::now() >= deadline {
                    panic!("daemon 未就绪：{other:?}");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl Daemon {
    fn start_in(dir: TempDir, port: u16) -> Self {
        let data = prepare_data_dir(dir.path(), port, |_| {});
        let path = dir.path().to_path_buf();
        let join = std::thread::Builder::new()
            .name("grain-daemon-test".to_string())
            .spawn(move || crate::daemon::run_foreground(Some(path)))
            .expect("spawn daemon thread");
        let mut daemon = Self {
            dir,
            data,
            port,
            join: Some(join),
        };
        daemon.wait_ready();
        daemon
    }
}

#[test]
fn ipc_rejects_unknown_methods_and_malformed_lines_without_crashing() {
    let daemon = Daemon::start();
    let token = daemon.token();

    // Unknown method -> E_UNSUPPORTED, connection stays usable afterwards.
    let mut ipc = daemon.ipc();
    let error = ipc
        .call_raw("no.such.method", None)
        .expect_err("unknown method");
    assert_eq!(error.code, grain_core::ErrorCode::Unsupported);

    // A P1 method that is implemented by the vault change: `vault.status` now
    // succeeds with the documented nested shape instead of `E_UNSUPPORTED`.
    let status = ipc
        .call_raw("vault.status", None)
        .expect("vault.status implemented");
    assert_eq!(status["vault"]["exists"], false);
    assert_eq!(status["vault"]["locked"], true);
    assert!(status["vault"]["vaultId"].is_null());
    assert!(status["vault"]["session"].is_null());

    // `vault.get` is implemented by `p1-secrets-agent`; without a vault it fails
    // closed with `E_AUTH` (credential before data access, never `E_UNSUPPORTED`).
    let error = ipc
        .call_raw("vault.get", Some(json!({ "title": "Missing" })))
        .expect_err("vault.get requires a vault");
    assert_eq!(error.code, grain_core::ErrorCode::Auth);

    // Raw malformed line: authentication handshake, then invalid JSON.
    let record = ipc_client::read_ipc_record(&daemon.data)
        .unwrap()
        .expect("ipc record");
    let mut stream = TcpStream::connect(("127.0.0.1", record.port)).expect("connect IPC tcp");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let auth = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ipc.authenticate",
        "params": { "token": token }
    });
    writeln!(stream, "{auth}").expect("write auth");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("auth response");
    assert!(line.contains("\"ok\":true"), "{line}");

    writeln!(stream, "this is not json").expect("write malformed");
    line.clear();
    reader.read_line(&mut line).expect("malformed response");
    let response: Value = serde_json::from_str(line.trim()).expect("response json");
    assert!(response.get("error").is_some(), "{response}");
    assert!(line.contains("E_INVALID"), "{line}");

    // The daemon is still alive and serving.
    assert!(ipc_client::http_health(&daemon.data).unwrap().is_some());
    let mut ipc = daemon.ipc();
    let runtime_info: grain_core::types::RuntimeInfo =
        ipc.call("runtime.info", None).expect("runtime.info");
    assert_eq!(runtime_info.protocol_version, PROTOCOL_VERSION);
    daemon.stop();
}

#[test]
fn http_mcp_auth_version_gate_and_tool_errors() {
    let daemon = Daemon::start();
    let token = daemon.token();
    let port = daemon.port;

    // No bearer / wrong bearer: 401 and no tool executes.
    let unauth = http_call(
        port,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        Some(&discover_body(1)),
    );
    assert_eq!(unauth.status, 401);
    let wrong = http_call(
        port,
        "POST",
        "/mcp",
        &[
            ("Authorization", "Bearer deadbeef"),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION),
        ],
        Some(&discover_body(2)),
    );
    assert_eq!(wrong.status, 401);

    // Old protocol version header is rejected with -32022 and no legacy session.
    let mut old_headers = mcp_headers(&token);
    old_headers.push(("MCP-Protocol-Version", "2025-11-25".to_string()));
    old_headers.push(("Mcp-Method", "tools/list".to_string()));
    let old = http_call(
        port,
        "POST",
        "/mcp",
        &header_pairs(&old_headers),
        Some(&tools_list_body(4)),
    );
    assert_eq!(old.status, 400, "old version must be 400: {}", old.body);
    assert_eq!(jsonrpc_error_code(&old.body), Some(-32022));

    // Missing MCP-Protocol-Version -> 400 before dispatch.
    let mut no_version = mcp_headers(&token);
    no_version.push(("Mcp-Method", "tools/list".to_string()));
    let reply = http_call(
        port,
        "POST",
        "/mcp",
        &header_pairs(&no_version),
        Some(&tools_list_body(5)),
    );
    assert_eq!(reply.status, 400, "{}", reply.body);

    // Missing Mcp-Method -> 400.
    let reply = valid_mcp_post(port, &token, &tools_list_body(6), &[]);
    assert_eq!(reply.status, 400, "{}", reply.body);
    // Missing Mcp-Name on tools/call -> 400.
    let reply = valid_mcp_post(
        port,
        &token,
        &tools_call_body(7, "kb_get", json!({ "path": "notes/x.md" })),
        &[("Mcp-Method", "tools/call".to_string())],
    );
    assert_eq!(reply.status, 400, "{}", reply.body);

    // GET/DELETE are 405 for the stateless transport (after auth).
    let get = http_call(
        port,
        "GET",
        "/mcp",
        &header_pairs(&mcp_headers(&token)),
        None,
    );
    assert_eq!(get.status, 405, "{}", get.body);
    let delete = http_call(
        port,
        "DELETE",
        "/mcp",
        &header_pairs(&mcp_headers(&token)),
        None,
    );
    assert_eq!(delete.status, 405, "{}", delete.body);

    // Valid tools/list returns exactly the eight P0 tools.
    let reply = valid_mcp_post(
        port,
        &token,
        &tools_list_body(8),
        &[("Mcp-Method", "tools/list".to_string())],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let value: Value = serde_json::from_str(&reply.body).expect("mcp json");
    let tools = value["result"]["tools"].as_array().expect("tools array");
    let names: Vec<String> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(names.len(), 14, "{names:?}");
    for forbidden in ["staging_list", "staging_read"] {
        assert!(!names.iter().any(|name| name == forbidden));
    }

    // kb_man returns the manual text only (no structuredContent).
    let reply = valid_mcp_post(
        port,
        &token,
        &tools_call_body(9, "kb_man", json!({})),
        &[
            ("Mcp-Method", "tools/call".to_string()),
            ("Mcp-Name", "kb_man".to_string()),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let value: Value = serde_json::from_str(&reply.body).expect("mcp json");
    let result = &value["result"];
    assert_ne!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"].as_str().expect("man text");
    assert_eq!(text, grain_core::manual::SKILL_TEXT);
    assert!(result.get("structuredContent").is_none());

    // Invalid arguments are tool-level errors (HTTP 200 + isError + E_INVALID).
    let reply = valid_mcp_post(
        port,
        &token,
        &tools_call_body(10, "kb_get", json!({})),
        &[
            ("Mcp-Method", "tools/call".to_string()),
            ("Mcp-Name", "kb_get".to_string()),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let value: Value = serde_json::from_str(&reply.body).expect("mcp json");
    assert_eq!(value["result"]["isError"], true);
    let text = value["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("错误 [E_INVALID]"), "{text}");

    // Zero-hit search keeps the honest structured contract.
    let reply = valid_mcp_post(
        port,
        &token,
        &tools_call_body(11, "kb_search", json!({ "query": "不存在的查询词xyz" })),
        &[
            ("Mcp-Method", "tools/call".to_string()),
            ("Mcp-Name", "kb_search".to_string()),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let value: Value = serde_json::from_str(&reply.body).expect("mcp json");
    assert_eq!(value["result"]["isError"], true);
    let structured = &value["result"]["structuredContent"];
    assert_eq!(structured["hits"], json!([]));
    assert_eq!(structured["totalHits"], 0);
    assert!(structured["substringScan"].is_string());

    daemon.stop();
}

#[test]
fn mcp_body_limit_is_enforced_before_data_access() {
    let daemon = Daemon::start_with(|settings| {
        settings
            .set("mcp.bodyMaxBytes", json!(MCP_BODY_MIN_BYTES))
            .expect("min body limit");
    });
    let token = daemon.token();
    let oversized = MCP_BODY_MIN_BYTES + 4096;
    let mut stream = TcpStream::connect(("127.0.0.1", daemon.port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    let header = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: {}\r\nMcp-Method: tools/list\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        daemon.port, token, PROTOCOL_VERSION, oversized
    );
    stream.write_all(header.as_bytes()).expect("write header");
    let mut writer = stream.try_clone().expect("clone");
    let payload = vec![b' '; 64 * 1024];
    let writer_thread = std::thread::spawn(move || {
        let mut remaining = oversized;
        while remaining > 0 {
            let chunk = &payload[..remaining.min(payload.len())];
            if writer.write_all(chunk).is_err() {
                break;
            }
            remaining -= chunk.len();
        }
        let _ = writer.flush();
    });
    let reply = read_http_reply(&mut stream);
    let _ = writer_thread.join();
    assert_eq!(reply.status, 413, "{}", reply.body);
    daemon.stop();
}

#[test]
fn token_rotation_immediately_invalidates_old_token() {
    let daemon = Daemon::start();
    let old_token = daemon.token();
    let reply = valid_mcp_post(
        daemon.port,
        &old_token,
        &tools_list_body(20),
        &[("Mcp-Method", "tools/list".to_string())],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);

    let mut ipc = daemon.ipc();
    let rotated: Value = ipc
        .call_raw("mcp.rotateToken", None)
        .expect("mcp.rotateToken");
    assert_eq!(rotated["ok"], true);
    assert!(rotated["rotatedAt"].is_string());
    let new_token = daemon.token();
    assert_ne!(old_token, new_token);

    let old_reply = valid_mcp_post(
        daemon.port,
        &old_token,
        &tools_list_body(21),
        &[("Mcp-Method", "tools/list".to_string())],
    );
    assert_eq!(old_reply.status, 401, "轮换后旧 token 必须立即失效");
    let new_reply = valid_mcp_post(
        daemon.port,
        &new_token,
        &tools_list_body(22),
        &[("Mcp-Method", "tools/list".to_string())],
    );
    assert_eq!(new_reply.status, 200, "{}", new_reply.body);
    daemon.stop();
}

#[test]
fn startup_fails_actionably_when_port_is_occupied() {
    let dir = TempDir::new().expect("temp dir");
    let port = free_port();
    let _data = prepare_data_dir(dir.path(), port, |_| {});
    // Occupy the configured HTTP port with an unrelated listener.
    let blocker = TcpListener::bind(("127.0.0.1", port)).expect("occupy port");
    let code = crate::daemon::run_foreground(Some(dir.path().to_path_buf()));
    assert_eq!(code, 3, "端口占用应返回可操作失败（退出码 3）");
    drop(blocker);
    // No ready daemon.json is left behind, and no token was exposed.
    let record = ipc_client::read_daemon_record(&_data).ok().flatten();
    assert!(
        record
            .as_ref()
            .map(|record| record.pid.is_none())
            .unwrap_or(true),
        "启动失败不应留下 pid 记录：{record:?}"
    );
    assert!(!ipc_client::is_running(&_data));
}

#[test]
fn stdio_proxy_round_trips_ndjson_and_exits_zero_on_eof() {
    let daemon = Daemon::start();
    let mut child = child_command("stdio_child", daemon.dir.path())
        .spawn()
        .expect("spawn stdio proxy");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel::<String>();
    let reader_thread = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    // The child is a libtest process, so its harness may print a short preamble
    // ("running 1 test") on stdout before the proxy starts. Everything after the
    // first JSON-RPC frame must be a protocol frame.
    let mut protocol_started = false;
    let mut next_frame = |rx: &mpsc::Receiver<String>| -> Value {
        loop {
            let line = rx
                .recv_timeout(Duration::from_secs(30))
                .expect("stdio proxy frame");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !trimmed.starts_with('{') {
                assert!(
                    !protocol_started,
                    "stdio stdout carried non-protocol output: {trimmed:?}"
                );
                continue;
            }
            protocol_started = true;
            return serde_json::from_str(trimmed).unwrap_or_else(|error| {
                panic!("stdout must be a JSON-RPC frame: {error}: {trimmed}")
            });
        }
    };
    let stdin = child.stdin.as_mut().expect("child stdin");
    let request = mcp_body(
        1,
        "server/discover",
        json!({ "_meta": meta_for(PROTOCOL_VERSION) }),
    );
    writeln!(stdin, "{request}").expect("write discover");
    stdin.flush().ok();
    let value = next_frame(&rx);
    assert!(value.get("error").is_none(), "stdio discover 失败：{value}");
    let versions = value["result"]["supportedVersions"]
        .as_array()
        .expect("supportedVersions");
    assert!(
        versions
            .iter()
            .any(|version| version.as_str() == Some(PROTOCOL_VERSION)),
        "{versions:?}"
    );

    let request = mcp_body(
        2,
        "tools/list",
        json!({ "_meta": meta_for(PROTOCOL_VERSION) }),
    );
    writeln!(stdin, "{request}").expect("write tools/list");
    stdin.flush().ok();
    let value = next_frame(&rx);
    let tools = value["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 14, "stdio 代理应镜像 14 个 P1 工具");

    // tools/call is forwarded with content/structuredContent/isError intact.
    let request = mcp_body(
        3,
        "tools/call",
        json!({ "name": "kb_man", "arguments": {}, "_meta": meta_for(PROTOCOL_VERSION) }),
    );
    writeln!(stdin, "{request}").expect("write tools/call");
    stdin.flush().ok();
    let value = next_frame(&rx);
    assert!(
        value.get("error").is_none(),
        "stdio tools/call 失败：{value}"
    );
    let text = value["result"]["content"][0]["text"]
        .as_str()
        .expect("kb_man text");
    assert_eq!(text, grain_core::manual::SKILL_TEXT);
    assert_ne!(value["result"]["isError"], true);

    // A legacy `initialize` client is rejected over stdio too (§8.4).
    let legacy = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "legacy-client", "version": "0.0.1" }
        }
    });
    writeln!(stdin, "{legacy}").expect("write legacy initialize");
    stdin.flush().ok();
    let value = next_frame(&rx);
    assert!(
        value.get("error").is_some(),
        "stdio 应拒绝旧 initialize：{value}"
    );
    let message = value["error"]["message"].as_str().unwrap_or_default();
    let code = value["error"]["code"].as_i64().unwrap_or_default();
    assert!(
        message.contains("protocol")
            || message.contains("版本")
            || message.contains("version")
            || matches!(code, -32022 | -32020 | -32602),
        "旧客户端应以协议版本错误被拒：{value}"
    );

    // EOF on stdin is the graceful shutdown signal; exit 0 with no stray output.
    drop(child.stdin.take());
    let code = wait_child_exit(&mut child, Duration::from_secs(20));
    reader_thread.join().ok();
    for line in rx.try_iter() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let _: Value = serde_json::from_str(trimmed).expect("stdout 只允许协议帧");
    }
    assert_eq!(code, Some(0), "stdin EOF 应退出 0");
    let stderr = read_child_stderr(&mut child);
    assert!(
        stderr.is_empty() || !stderr.contains("panicked"),
        "{stderr}"
    );
    daemon.stop();
}

/// `local-daemon` spec: "Long export does not block writes" (task W2).
///
/// Deterministic seam: `grain-core`'s debug-only
/// `GRAIN_TEST_BACKUP_STREAM_HOLD=<prefix>` hook pauses the export **inside the
/// streaming phase after the first archive entry was written**. While paused, a
/// real MCP `kb_store` (which goes through the single writer thread) must succeed;
/// only then the export is released and must complete normally. This proves the
/// write lock is not held for the whole export.
#[test]
fn backup_export_streaming_does_not_block_business_writes() {
    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("GRAIN_TEST_BACKUP_STREAM_HOLD");
        }
    }

    let hold_dir = TempDir::new().expect("hold dir");
    let prefix = hold_dir.path().join("stream-hold");
    std::env::set_var("GRAIN_TEST_BACKUP_STREAM_HOLD", &prefix);
    let _env_guard = EnvGuard;

    let daemon = Daemon::start();
    let token = daemon.token();
    let port = daemon.port;
    let export_out = hold_dir
        .path()
        .join("stream-export.zip")
        .to_string_lossy()
        .into_owned();
    let data = daemon.data.clone();
    let export = std::thread::spawn(move || {
        let mut client = IpcClient::connect(&data).expect("connect IPC");
        client.call_raw("backup.export", Some(json!({ "out": export_out })))
    });

    // Wait until the export has entered the streaming phase.
    let started = hold_dir.path().join("stream-hold.started");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(
            Instant::now() < deadline,
            "export did not reach the streaming phase within 60s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !export.is_finished(),
        "export must still be streaming while the hold is active"
    );

    // Business write through the real MCP surface: must succeed while the export
    // is paused inside the streaming phase.
    let stored = {
        let body = tools_call_body(
            7,
            "kb_store",
            json!({
                "title": "并发写",
                "project": "w2-stream",
                "keywords": ["并发"],
                "body": "并发业务写在导出流式期间必须成功"
            }),
        );
        let reply = valid_mcp_post(
            port,
            &token,
            &body,
            &[
                ("Mcp-Method", "tools/call".to_string()),
                ("Mcp-Name", "kb_store".to_string()),
            ],
        );
        assert_eq!(reply.status, 200, "kb_store HTTP 状态：{}", reply.body);
        let value: Value = serde_json::from_str(&reply.body).expect("kb_store JSON");
        assert!(
            value.get("error").is_none(),
            "流式导出期间 kb_store 必须成功：{value}"
        );
        let result = value["result"].clone();
        assert_ne!(
            result["isError"],
            json!(true),
            "kb_store 返回错误：{result}"
        );
        result
    };
    assert!(
        !export.is_finished(),
        "business write must complete before the export finishes"
    );

    // Release the streaming phase and let the export finish.
    std::fs::write(hold_dir.path().join("stream-hold.release"), b"1").expect("release hold");
    let result = export
        .join()
        .expect("export thread joins")
        .expect("export succeeds after the paused streaming phase");
    for key in ["createdAt", "counts", "bytes", "skipped"] {
        assert!(
            result.get(key).is_some(),
            "backup.export 结果缺少 {key}: {result}"
        );
    }
    assert!(
        hold_dir.path().join("stream-export.zip").is_file(),
        "export package must be created after the release"
    );
    assert_eq!(
        stored["structuredContent"]["path"],
        json!("notes/w2-stream/并发写.md")
    );
    daemon.stop();
}
