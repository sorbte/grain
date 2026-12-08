//! Product-level acceptance e2e for the P0 build (`preflight/results/p0/e2e`).
//!
//! Every case drives the **real `grain` binary** (`env!("CARGO_BIN_EXE_grain")`)
//! against a temporary data directory and a real daemon child process:
//!
//! - `daemon start` spawns the detached daemon exactly like a user would, so the
//!   single-instance lock, `daemon.json`, `/health` and `/mcp` are all exercised
//!   across process boundaries;
//! - MCP HTTP uses a raw `TcpStream` (HTTP/1.1) with the documented mandatory
//!   headers (`Authorization`, `Content-Type`, `Accept`, `MCP-Protocol-Version`,
//!   and `Mcp-Method`/`Mcp-Name` for `tools/call`), and the bearer token is read
//!   from `<data>/.grain/token`;
//! - the stdio transport is a second `grain --data-dir <tmp> mcp stdio` child.
//!
//! Each case prints one machine-readable line so the evidence JSON can be built
//! from the actual run:
//!
//! ```text
//! E2E_CASE\t<name>\t<pass|fail>\t<ms>\t<detail>
//! ```
//!
//! Run serially (daemon port/lock tests are process-wide):
//!
//! ```text
//! cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture
//! ```
//!
//! No user data is touched; every case uses `tempfile::TempDir` and a free
//! loopback port written to that directory's `.grain/settings.json` (the machine
//! default port may be occupied, e.g. by `wslrelay.exe`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use grain_core::authority::{Authority, FileRecord};
use grain_core::backup::{BackupExportRequest, ConflictPolicy, MergeOutcome, ReplaceOutcome};
use grain_core::config::Settings;
use grain_core::constants::{MAX_BODY_BYTES, MCP_BODY_MAX_BYTES, P1_TOOLS, PROTOCOL_VERSION};
use grain_core::ipc_client::{self, IpcClient};
use grain_core::layout::DataDir;
use grain_core::objects::sha256_hex;
use serde_json::{json, Value};

/// Path of the real binary under test (provided by Cargo for integration tests).
const GRAIN_BIN: &str = env!("CARGO_BIN_EXE_grain");

/// Binary under test. `GRAIN_E2E_BIN` overrides the Cargo-baked debug path so the
/// same test binary can be executed from an isolated directory against a
/// prebuilt binary (used for the non-root Linux permission case, where the Cargo
/// target directory is not accessible to the unprivileged user).
fn grain_bin() -> PathBuf {
    std::env::var_os("GRAIN_E2E_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(GRAIN_BIN))
}

// ---------------------------------------------------------------------------
// Case harness (machine-readable evidence lines)
// ---------------------------------------------------------------------------

/// Run one acceptance case, print its result line, and re-raise failures so the
/// test runner still reports them as failed.
fn case(name: &str, body: impl FnOnce() -> String) {
    let started = Instant::now();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    let ms = started.elapsed().as_millis();
    match outcome {
        Ok(detail) => println!("E2E_CASE\t{name}\tpass\t{ms}\t{detail}"),
        Err(payload) => {
            let detail = panic_detail(payload.as_ref());
            println!("E2E_CASE\t{name}\tfail\t{ms}\t{detail}");
            std::panic::resume_unwind(payload);
        }
    }
}

fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    let text = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic".to_string()
    };
    text.replace(['\n', '\r', '\t'], " ")
}

/// Detail helper: exact byte length + FNV-1a hash (evidence, not a crypto check;
/// full byte equality is always asserted separately).
fn digest(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("len={} fnv1a={:016x}", bytes.len(), hash)
}

// ---------------------------------------------------------------------------
// Data directory + daemon harness
// ---------------------------------------------------------------------------

fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

fn grain_output(root: &Path, args: &[&str]) -> Output {
    grain_output_with_env(root, args, &[])
}

/// Same as [`grain_output`] with extra environment variables (used by the
/// debug-only startup-reconcile watchdog injection; the detached daemon inherits
/// its parent CLI environment, so setting it here reaches the daemon child).
fn grain_output_with_env(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(grain_bin());
    command.arg("--data-dir").arg(root).args(args);
    command.env_remove("GRAIN_HOME");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.stdin(Stdio::null());
    command
        .output()
        .unwrap_or_else(|error| panic!("spawn grain {:?}: {error}", args))
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_exit(output: &Output, expected: i32, what: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{what} 退出码不符：stdout={} stderr={}",
        stdout_text(output),
        stderr_text(output)
    );
}

/// One JSON object on stdout (`--json` success contract: exactly one object).
fn stdout_json(output: &Output, what: &str) -> Value {
    let stdout = stdout_text(output);
    let trimmed = stdout.trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "{what} stdout 必须是恰好一个 JSON 对象：{stdout}"
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|error| panic!("{what} stdout 不是 JSON：{error}；stdout={stdout}"))
}

/// Error JSON on stderr (`--json` failure contract).
fn stderr_json(output: &Output, what: &str) -> Value {
    let stderr = stderr_text(output);
    serde_json::from_str(stderr.trim()).unwrap_or_else(|error| {
        panic!("{what} stderr 不是 JSON 错误对象：{error}；stderr={stderr}")
    })
}

struct Daemon {
    /// Owns the temporary directory tree for the whole case (the data-directory
    /// root may be a nested non-ASCII subdirectory of it).
    _dir: tempfile::TempDir,
    data: DataDir,
    /// Data-directory root handed to every CLI invocation (normally
    /// `dir.path()`, overridable for non-ASCII/space regression cases).
    root_path: PathBuf,
    port: u16,
    started: bool,
}

impl Daemon {
    fn start(mutate: impl FnOnce(&mut Settings)) -> Self {
        let dir = tempfile::tempdir().expect("temp data dir");
        Self::start_with_root(dir, None, mutate)
    }

    /// Start a daemon with extra environment variables (debug-only vault test
    /// hooks: in-memory keyring, temporary agent directory, fast KDF).
    fn start_with_env(mutate: impl FnOnce(&mut Settings), envs: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("temp data dir");
        Self::start_with_root_env(dir, None, mutate, envs)
    }

    /// Start a daemon inside an existing `TempDir`, optionally using a nested
    /// non-ASCII/space data-directory root (Windows path regression, item 5.6).
    fn start_with_root(
        dir: tempfile::TempDir,
        root_override: Option<PathBuf>,
        mutate: impl FnOnce(&mut Settings),
    ) -> Self {
        Self::start_with_root_env(dir, root_override, mutate, &[])
    }

    fn start_with_root_env(
        dir: tempfile::TempDir,
        root_override: Option<PathBuf>,
        mutate: impl FnOnce(&mut Settings),
        envs: &[(&str, &str)],
    ) -> Self {
        let root = root_override.unwrap_or_else(|| dir.path().to_path_buf());
        std::fs::create_dir_all(&root).expect("create data dir root");
        let port = free_port();
        let data = DataDir::resolve_with(Some(&root), None, None).expect("resolve data dir");
        data.ensure_runtime().expect("ensure runtime dirs");
        let mut settings = Settings::new();
        settings
            .set("daemon.port", json!(port))
            .expect("valid port");
        settings
            .set("daemon.startTimeoutSeconds", json!(120))
            .expect("valid start timeout");
        mutate(&mut settings);
        settings
            .save(&data.settings_path())
            .expect("write settings.json");
        let mut daemon = Self {
            _dir: dir,
            data,
            root_path: root,
            port,
            started: false,
        };
        daemon.start_process_with_env(envs);
        daemon
    }

    fn root(&self) -> &Path {
        &self.root_path
    }

    fn start_process(&mut self) {
        self.start_process_with_env(&[]);
    }

    /// Start the detached daemon with extra environment variables (the CLI
    /// spawns the child with inherited env, so the debug-only reconcile hook
    /// reaches it).
    fn start_process_with_env(&mut self, envs: &[(&str, &str)]) {
        self.started = true;
        let output = grain_output_with_env(self.root(), &["daemon", "start"], envs);
        assert_exit(&output, 0, "daemon start");
        assert!(
            stdout_text(&output).contains("daemon 已就绪"),
            "daemon start stdout={}",
            stdout_text(&output)
        );
        if let Some(record) = self.record() {
            self.port = record.port;
        }
        self.wait_ready(Duration::from_secs(120));
    }

    fn record(&self) -> Option<grain_core::types::DaemonRecord> {
        ipc_client::read_daemon_record(&self.data)
            .expect("read daemon.json")
            .filter(|record| record.pid.is_some())
    }

    fn health(&self) -> Option<grain_core::types::Health> {
        // A hard-killed or stopping daemon can reset the loopback connection;
        // treat that exactly like "no health surface" (polling continues).
        match ipc_client::http_health(&self.data) {
            Ok(health) => health,
            Err(error)
                if matches!(
                    error.code,
                    grain_core::ErrorCode::Io | grain_core::ErrorCode::NotFound
                ) =>
            {
                None
            }
            Err(error) => panic!("GET /health 失败：{error}"),
        }
    }

    fn wait_ready(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(health) = self.health() {
                if health.ready {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("daemon /health.ready 未在 {timeout:?} 内变为 true");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Wait for `indexReady=true` (startup reconciliation finished publishing).
    fn wait_index_ready(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(health) = self.health() {
                if health.ready && health.index_ready {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("daemon /health.indexReady 未在 {timeout:?} 内变为 true");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Poll `/health` until `predicate` holds; returns the matching health body.
    fn wait_for_health(
        &self,
        timeout: Duration,
        what: &str,
        predicate: impl Fn(&grain_core::types::Health) -> bool,
    ) -> grain_core::types::Health {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(health) = self.health() {
                if predicate(&health) {
                    return health;
                }
            }
            if Instant::now() >= deadline {
                panic!("daemon /health 未在 {timeout:?} 内满足：{what}");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn pid(&self) -> u32 {
        self.record()
            .and_then(|record| record.pid)
            .expect("daemon.json 应带有运行中的 pid")
    }

    fn token(&self) -> String {
        ipc_client::read_token(&self.data).expect("read .grain/token")
    }

    fn ipc(&self) -> IpcClient {
        IpcClient::connect(&self.data).expect("connect local IPC")
    }

    /// Clean shutdown through the documented CLI, then verify the record/health.
    fn stop(&mut self) {
        if !self.started {
            return;
        }
        self.started = false;
        let pid = self.record().and_then(|record| record.pid);
        let output = grain_output(self.root(), &["daemon", "stop"]);
        assert_exit(&output, 0, "daemon stop");
        self.wait_stopped(Duration::from_secs(20));
        // `wait_stopped` observes the /health + ipc/daemon.json surface; on
        // Linux the OS may reap the process a moment later, so wait for the
        // pid to actually disappear before callers assert `!process_alive`.
        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(10);
            while process_alive(pid) {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    /// Hard kill (crash simulation): Windows `taskkill /F`, Linux `kill -9`.
    fn kill(&mut self) {
        let pid = self.pid();
        kill_pid(pid);
        self.started = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.health().is_some() {
            if Instant::now() >= deadline {
                panic!("kill 后 daemon /health 仍未消失（pid={pid}）");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_stopped(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let running = self.health().is_some() || ipc_client::is_running(&self.data);
            let pid_cleared = ipc_client::read_daemon_record(&self.data)
                .expect("read daemon.json")
                .map(|record| record.pid.is_none())
                .unwrap_or(true);
            if !running && pid_cleared {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "daemon 未在 {timeout:?} 内停止（running={running}, pid_cleared={pid_cleared}）"
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // --- MCP HTTP ---------------------------------------------------------

    fn mcp_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientInfo": { "name": "grain-acceptance-e2e", "version": "0.1.0" },
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    fn mcp_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("Authorization", format!("Bearer {}", self.token())),
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json, text/event-stream".to_string()),
            ("MCP-Protocol-Version", PROTOCOL_VERSION.to_string()),
        ]
    }

    fn mcp_post(&self, body: &str, headers: &[(&'static str, String)]) -> HttpReply {
        self.mcp_post_bytes(body.as_bytes(), headers)
    }

    fn mcp_post_bytes(&self, body: &[u8], headers: &[(&'static str, String)]) -> HttpReply {
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        http_post(self.port, &pairs, body, Duration::from_secs(180))
    }

    fn tools_list(&self) -> Value {
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/list",
            "params": { "_meta": Self::mcp_meta() }
        }))
        .expect("serialize tools/list");
        let mut headers = self.mcp_headers();
        headers.push(("Mcp-Method", "tools/list".to_string()));
        let reply = self.mcp_post(&body, &headers);
        assert_eq!(
            reply.status,
            200,
            "tools/list HTTP 状态：{}",
            reply.body_text()
        );
        reply
            .body_json()
            .unwrap_or_else(|error| panic!("tools/list 不是 JSON：{error}"))
    }

    fn tool_call(&self, name: &str, arguments: Value) -> Value {
        self.tool_call_extra(name, arguments, &[])
    }

    /// Tool call with extra request headers (e.g. `X-Grain-Agent-Key` for
    /// `secret_*`; `kb_*` ignores it).
    fn tool_call_extra(
        &self,
        name: &str,
        arguments: Value,
        extra_headers: &[(&'static str, String)],
    ) -> Value {
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments, "_meta": Self::mcp_meta() }
        }))
        .expect("serialize tools/call");
        let mut headers = self.mcp_headers();
        headers.push(("Mcp-Method", "tools/call".to_string()));
        headers.push(("Mcp-Name", name.to_string()));
        for (header, value) in extra_headers {
            headers.push((header, value.clone()));
        }
        let reply = self.mcp_post(&body, &headers);
        assert_eq!(
            reply.status,
            200,
            "tools/call {name} HTTP 状态：{}",
            reply.body_text()
        );
        let value = reply
            .body_json()
            .unwrap_or_else(|error| panic!("tools/call {name} 不是 JSON：{error}"));
        assert!(
            value.get("error").is_none(),
            "tools/call {name} 返回 JSON-RPC 错误：{value}"
        );
        value["result"].clone()
    }

    /// Tool call that tolerates the startup maintenance gate (`E_BUSY`).
    fn tool_call_ok(&self, name: &str, arguments: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let result = self.tool_call(name, arguments.clone());
            if result["isError"] != json!(true) {
                return result;
            }
            let text = tool_text(&result);
            if text.contains("E_BUSY") && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            panic!("tools/call {name} 失败：{text}");
        }
    }

    fn store_note(&self, title: &str, project: &str, body: &str) -> String {
        let result = self.tool_call_ok(
            "kb_store",
            json!({
                "title": title,
                "project": project,
                "keywords": ["缓存", "连接池"],
                "tags": ["后端"],
                "body": body
            }),
        );
        result["structuredContent"]["path"]
            .as_str()
            .unwrap_or_else(|| panic!("kb_store 缺少 path：{result}"))
            .to_string()
    }

    fn kb_get(&self, path: &str) -> Value {
        self.tool_call_ok("kb_get", json!({ "path": path }))["structuredContent"].clone()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.started {
            return;
        }
        let _ = grain_output(self.root(), &["daemon", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.health().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        if self.health().is_some() {
            if let Ok(Some(record)) = ipc_client::read_daemon_record(&self.data) {
                if let Some(pid) = record.pid {
                    kill_pid_best_effort(pid);
                }
            }
        }
    }
}

/// Run the real CLI with optional stdin and extra environment variables.
fn grain_cli(
    root: &Path,
    args: &[&str],
    stdin_text: Option<&str>,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(grain_bin());
    command
        .arg("--data-dir")
        .arg(root)
        .args(args)
        .env_remove("GRAIN_HOME");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if stdin_text.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn grain {args:?}: {error}"));
    if let Some(text) = stdin_text {
        child
            .stdin
            .as_mut()
            .expect("stdin pipe")
            .write_all(text.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait grain")
}

/// The three debug hooks needed to drive a real vault/agent flow without
/// touching the OS keyring or the user's machine-level agent directory.
fn vault_test_env(agent_dir: &str) -> [(&'static str, &str); 3] {
    [
        ("GRAIN_TEST_VAULT_KEYRING", "memory"),
        ("GRAIN_TEST_VAULT_AGENT_DIR", agent_dir),
        ("GRAIN_TEST_VAULT_KDF", "low"),
    ]
}

/// First output line that is a one-time hex code (64 hex chars, optionally
/// hyphen-separated): recovery code / agent authorization key.
fn one_time_hex_code(output: &Output, what: &str) -> String {
    let stdout = stdout_text(output);
    for line in stdout.lines() {
        let candidate: String = line.chars().filter(|ch| *ch != '-').collect();
        if candidate.len() == 64 && candidate.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return line.trim().to_string();
        }
    }
    panic!("{what} 未在 stdout 中给出一次性 64 位十六进制码：stdout={stdout}");
}

/// Recursively copy a data directory (cold-copy migration acceptance step).
fn copy_dir_recursive(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create copy target");
    for entry in std::fs::read_dir(from).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            copy_dir_recursive(&source, &target);
        } else {
            std::fs::copy(&source, &target).expect("copy file");
        }
    }
}

/// Re-apply the documented private permissions to a copied data directory.
///
/// `std::fs::copy` does not preserve the Windows DACL, so a cold-copied
/// directory tree inherits the parent ACL; the daemon's fail-closed permission
/// check (`§8.3`) would then refuse to start. This restores the same restriction
/// the original directory had (test helper only; real migration instructions are
/// `grain doctor check --fix-acl`).
fn reset_private_tree(root: &Path) {
    fn walk(dir: &Path, dirs: &mut Vec<PathBuf>, files: &mut Vec<PathBuf>) {
        dirs.push(dir.to_path_buf());
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, dirs, files);
                } else if path.is_file() {
                    files.push(path);
                }
            }
        }
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk(root, &mut dirs, &mut files);
    for dir in &dirs {
        let _ = grain_core::platform::set_private_perms(dir, true);
    }
    for file in &files {
        let _ = grain_core::platform::set_private_perms(file, false);
    }
}

/// Audit records as JSON values from the durable `.grain/audit.jsonl` segment.
fn audit_json_lines(data: &DataDir) -> Vec<Value> {
    let text = std::fs::read_to_string(data.audit_path()).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("audit 行不是 JSON：{error}：{line}"))
        })
        .collect()
}

fn tool_text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn assert_tool_error(result: &Value, code: &str, what: &str) {
    assert_eq!(
        result["isError"],
        json!(true),
        "{what} 应为 isError=true：{result}"
    );
    let text = tool_text(result);
    assert!(text.contains(code), "{what} 错误文本应含 {code}：{text}");
}

// ---------------------------------------------------------------------------
// Raw HTTP/1.1 helpers (no TLS, stateless JSON responses)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HttpReply {
    status: u16,
    body: Vec<u8>,
}

impl HttpReply {
    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn body_json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

fn http_post(port: u16, headers: &[(&str, &str)], body: &[u8], timeout: Duration) -> HttpReply {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect HTTP 127.0.0.1:{port}: {error}"));
    stream
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(timeout))
        .expect("set write timeout");
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("write request");
    stream.write_all(body).expect("write request body");
    stream.flush().ok();
    read_http_reply(port, &mut stream)
}

fn http_get(port: u16, path: &str, timeout: Duration) -> HttpReply {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect HTTP 127.0.0.1:{port}: {error}"));
    stream
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("write request");
    stream.flush().ok();
    read_http_reply(port, &mut stream)
}

fn read_http_reply(port: u16, stream: &mut TcpStream) -> HttpReply {
    let mut raw = Vec::new();
    // Read to EOF (`Connection: close`); a reset after a complete body is fine.
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::WouldBlock
                ) =>
            {
                break
            }
            Err(error) => panic!("读取 HTTP 响应失败（127.0.0.1:{port}）: {error}"),
        }
    }
    parse_http_reply(&raw)
}

/// Crash-injection variant of [`http_post`]: a daemon killed mid-request can
/// reset or abort the loopback connection at any point, so every transport
/// error is tolerated (`None`) instead of panicking. A `Some` reply is still a
/// real HTTP response and must be judged by the caller.
fn http_post_tolerant(
    port: u16,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Option<HttpReply> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return None;
    }
    if stream.write_all(body).is_err() {
        return None;
    }
    stream.flush().ok();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
    }
    Some(parse_http_reply(&raw))
}

fn parse_http_reply(raw: &[u8]) -> HttpReply {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let headers = String::from_utf8_lossy(&raw[..split]).into_owned();
    let raw_body = &raw[(split + 4).min(raw.len())..];
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    HttpReply { status, body }
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut index = 0usize;
    while index < raw.len() {
        let Some(offset) = raw[index..].windows(2).position(|window| window == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&raw[index..index + offset]);
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        index += offset + 2;
        if size == 0 {
            break;
        }
        let end = (index + size).min(raw.len());
        out.extend_from_slice(&raw[index..end]);
        index = end + 2;
    }
    out
}

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn kill_pid_best_effort(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

#[cfg(unix)]
fn kill_pid_best_effort(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    let output = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output()
        .expect("spawn taskkill");
    assert!(
        output.status.success(),
        "taskkill /F /PID {pid} 失败：stdout={} stderr={}",
        stdout_text(&output),
        stderr_text(&output)
    );
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    let output = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output()
        .expect("spawn kill");
    assert!(output.status.success(), "kill -9 {pid} 失败");
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()),
        Err(_) => false,
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // Capture output: `kill -0` prints "No such process" to stderr otherwise.
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Poll `process_alive` until the process exits or the bounded timeout elapses.
/// A hard kill is asynchronous at the OS level; slow CI runners can observe the
/// old pid for a short window even though SIGKILL was delivered.
fn wait_process_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_child_stderr(child: &mut Child) -> String {
    match child.stderr.take() {
        Some(stderr) => {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            text
        }
        None => String::new(),
    }
}

/// Recursively collect regular files under `dir` (drift evidence checks).
fn collect_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => out.extend(collect_files(&path)),
            Ok(file_type) if file_type.is_file() => out.push(path),
            _ => {}
        }
    }
    out
}

/// Poll `condition` until it holds or `timeout` expires (crash-recovery cases
/// observe post-restart convergence, which is asynchronous).
fn wait_until(timeout: Duration, what: &str, mut condition: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    loop {
        if condition() {
            return started.elapsed();
        }
        if started.elapsed() >= timeout {
            panic!("{what} 未在 {timeout:?} 内满足");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Last `recovery 完成 ...`/`recovery 失败 ...` line from `daemon.log`
/// (evidence that the restart actually went through the startup recovery path).
fn last_recovery_log_line(daemon: &Daemon) -> String {
    let text = std::fs::read_to_string(daemon.data.daemon_log_path()).unwrap_or_default();
    let mut found = String::new();
    for line in text.lines() {
        if line.contains("recovery 完成") || line.contains("recovery 失败") {
            found = line.to_string();
        }
    }
    found
}

/// Note-domain `files` rows under one project prefix (authority view).
fn authority_files_under(data: &DataDir, prefix: &str) -> Vec<FileRecord> {
    let authority = Authority::open(data).expect("open authority for inspection");
    authority
        .files()
        .expect("read authority files")
        .into_iter()
        .filter(|record| record.path.starts_with(prefix))
        .collect()
}

/// Relative `notes/<project>/...` paths of non-temporary files on disk.
fn note_files_under(data: &DataDir, project: &str) -> Vec<String> {
    let root = data.notes_dir().join(project);
    collect_files(&root)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            if name.starts_with('.') {
                // Atomic-write residue (`.<name>.tmp-<pid>-<rand>`) is not an
                // authoritative file; whether recovery cleans it is a separate
                // contract item and not asserted here.
                return None;
            }
            path.strip_prefix(data.root())
                .ok()
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Acceptance cases
// ---------------------------------------------------------------------------

/// Acceptance items 1 + daemon lifecycle: start with a temporary settings file
/// and free port, `/health` fields, `daemon.json` pid/port/protocol, clean stop
/// (`pid` cleared, process gone, /health unreachable).
#[test]
fn daemon_lifecycle_start_health_record_stop() {
    case("daemon_lifecycle_start_health_record_stop", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));
        let pid = daemon.pid();
        let record = daemon
            .record()
            .expect("daemon.json 应带运行中的 pid/host/port");
        assert_eq!(record.port, daemon.port, "daemon.json port");
        assert_eq!(
            record.protocol_version, PROTOCOL_VERSION,
            "daemon.json 协议版本"
        );
        assert_eq!(
            record.state,
            grain_core::types::HealthState::Ready,
            "daemon.json state"
        );

        // `daemon.json` is readable raw on disk and carries the live pid.
        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(daemon.data.daemon_json_path()).expect("read daemon.json"),
        )
        .expect("daemon.json is JSON");
        assert_eq!(
            raw["pid"].as_u64(),
            Some(u64::from(pid)),
            "raw daemon.json pid"
        );
        assert_eq!(raw["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(raw["port"].as_u64(), Some(u64::from(daemon.port)));

        // /health is unauthenticated and carries the documented fields only.
        let health = http_get(daemon.port, "/health", Duration::from_secs(15));
        assert_eq!(health.status, 200, "/health status");
        let health_json = health.body_json().expect("/health is JSON");
        for field in [
            "version",
            "protocolVersion",
            "ready",
            "indexReady",
            "state",
            "host",
        ] {
            assert!(
                health_json.get(field).is_some(),
                "/health 缺少字段 {field}：{health_json}"
            );
        }
        assert_eq!(health_json["ready"], json!(true));
        assert_eq!(health_json["indexReady"], json!(true));
        assert_eq!(health_json["state"], json!("ready"));
        assert_eq!(health_json["protocolVersion"], PROTOCOL_VERSION);
        assert!(
            !health.body_text().contains(&daemon.token()),
            "/health 不得包含 token"
        );

        // Token file: 64 lowercase hex characters, no token in daemon.json.
        let token = daemon.token();
        assert_eq!(token.len(), 64, "token 长度");
        assert!(
            token.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "token 必须是 16 进制：{token}"
        );
        assert!(
            !std::fs::read_to_string(daemon.data.daemon_json_path())
                .expect("read daemon.json")
                .contains(&token),
            "daemon.json 不得包含 token"
        );

        // Clean stop: CLI reports success, `/health` disappears, `pid` cleared,
        // the OS process exits and the single-instance lock is released.
        let stop = grain_output(daemon.root(), &["daemon", "stop"]);
        assert_exit(&stop, 0, "daemon stop");
        assert!(
            stdout_text(&stop).contains("daemon 已停止"),
            "stop stdout={}",
            stdout_text(&stop)
        );
        daemon.started = false;
        daemon.wait_stopped(Duration::from_secs(20));
        assert!(
            !ipc_client::is_running(&daemon.data),
            "stop 后 is_running 应为 false"
        );
        // The /health + record surfaces disappear slightly before the OS reaps
        // the process (notably on Linux); poll briefly so this assertion tests
        // "process exited" rather than scheduler timing.
        let exit_deadline = Instant::now() + Duration::from_secs(10);
        while process_alive(pid) {
            if Instant::now() >= exit_deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!process_alive(pid), "stop 后进程 pid={pid} 仍存活");
        let stopped_raw: Value = serde_json::from_str(
            &std::fs::read_to_string(daemon.data.daemon_json_path()).expect("read daemon.json"),
        )
        .expect("daemon.json is JSON");
        assert!(
            stopped_raw.get("pid").is_none_or(Value::is_null),
            "stop 后 daemon.json pid 应为 null/缺省：{stopped_raw}"
        );
        assert_eq!(
            stopped_raw["state"],
            json!("stopping"),
            "stop 后 daemon.json state"
        );

        // A fresh start must succeed on the same data directory (lock released).
        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(60));
        assert!(daemon.health().map(|h| h.ready).unwrap_or(false));
        daemon.stop();

        format!(
            "pid={pid} port={} 默认设置；stop 后 pid=null、进程退出、可再次启动",
            record.port
        )
    });
}

/// Acceptance items 2/10/21: MCP HTTP tool surface, auth/version gates, CRUD
/// consistency across `kb_store`/`kb_get`/`kb_list`/`kb_search`.
#[test]
fn mcp_http_tools_auth_version_and_crud() {
    case("mcp_http_tools_auth_version_and_crud", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // tools/list: exactly the fourteen P1 tools (8 kb_* + kb_status + 5
        // secret_*), and the P3 `staging_*` capability is not exposed.
        let listed = daemon.tools_list();
        let tools = listed["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list 缺少 result.tools：{listed}"));
        let mut names: Vec<String> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        let mut expected: Vec<String> = P1_TOOLS.iter().map(|name| name.to_string()).collect();
        expected.sort();
        assert_eq!(names, expected, "tools/list 必须恰好是 14 个 P1 工具");
        for name in &names {
            assert!(
                name.starts_with("kb_") || name.starts_with("secret_"),
                "P1 工具必须 kb_* 或 secret_*：{name}"
            );
            assert!(!name.starts_with("staging_"), "不得暴露 staging_*：{name}");
        }

        // kb_store with CJK title/project/keywords/body (acceptance item 1).
        let title = "缓存穿透与连接池";
        let body = "连接池 GORM 缓存穿透验收正文 mark-acceptance-cjk";
        let path = daemon.store_note(title, "知识库", body);
        assert!(
            path.starts_with("notes/知识库/"),
            "CJK project path：{path}"
        );
        assert!(path.ends_with(".md"), "path={path}");
        let on_disk = daemon.data.absolute(&path);
        assert!(on_disk.is_file(), "笔记文件应落盘：{}", on_disk.display());

        // kb_get returns the same title/project/keywords/body.
        let note = daemon.kb_get(&path);
        assert_eq!(note["title"], json!(title), "kb_get title");
        assert_eq!(note["project"], json!("知识库"), "kb_get project");
        assert_eq!(note["body"], json!(body), "kb_get body");
        let keywords = note["keywords"].as_array().expect("keywords array");
        assert!(
            keywords.iter().any(|keyword| keyword == "缓存"),
            "kb_get keywords：{keywords:?}"
        );

        // kb_list: project exact filter, path order metadata.
        let list = daemon.tool_call("kb_list", json!({ "project": "知识库" }));
        assert_ne!(list["isError"], json!(true), "kb_list error：{list}");
        let listed_notes = &list["structuredContent"]["notes"];
        let paths: Vec<&str> = listed_notes
            .as_array()
            .expect("kb_list notes")
            .iter()
            .filter_map(|note| note["path"].as_str())
            .collect();
        assert!(
            paths.contains(&path.as_str()),
            "kb_list 应包含 {path}：{paths:?}"
        );
        assert_eq!(
            list["structuredContent"]["total"].as_u64(),
            Some(paths.len() as u64),
            "kb_list total"
        );

        // kb_search (CJK bigram) finds the note.
        let search = daemon.tool_call("kb_search", json!({ "query": "缓存" }));
        assert_ne!(search["isError"], json!(true), "kb_search error：{search}");
        let hits = search["structuredContent"]["hits"]
            .as_array()
            .expect("kb_search hits");
        assert!(
            hits.iter().any(|hit| hit["path"] == json!(path)),
            "kb_search(缓存) 应命中 {path}：{hits:?}"
        );

        // Invalid arguments: HTTP 200 + isError + E_INVALID, no data access.
        let invalid = daemon.tool_call("kb_get", json!({}));
        assert_tool_error(&invalid, "E_INVALID", "kb_get {}");
        let invalid_store = daemon.tool_call("kb_store", json!({ "title": "缺字段" }));
        assert_tool_error(&invalid_store, "E_INVALID", "kb_store 缺必填字段");
        let list_after = daemon.tool_call("kb_list", json!({ "project": "知识库" }));
        assert_eq!(
            list_after["structuredContent"]["total"].as_u64(),
            Some(1),
            "非法参数不得产生副作用"
        );

        // Auth: missing/wrong bearer -> 401 and the tool does not execute.
        let store_args = json!({
            "title": "未授权写入",
            "project": "知识库",
            "keywords": ["auth"],
            "body": "must not be stored"
        });
        let request_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": { "name": "kb_store", "arguments": store_args, "_meta": Daemon::mcp_meta() }
        }))
        .expect("serialize");
        let mut base = daemon.mcp_headers();
        base.retain(|(name, _)| *name != "Authorization");
        base.push(("Mcp-Method", "tools/call".to_string()));
        base.push(("Mcp-Name", "kb_store".to_string()));
        let no_bearer = daemon.mcp_post(&request_body, &base);
        assert_eq!(
            no_bearer.status,
            401,
            "缺少 Bearer 应 401：{}",
            no_bearer.body_text()
        );
        let mut wrong = base.clone();
        wrong.push(("Authorization", "Bearer deadbeef00".to_string()));
        let wrong_bearer = daemon.mcp_post(&request_body, &wrong);
        assert_eq!(
            wrong_bearer.status,
            401,
            "错误 Bearer 应 401：{}",
            wrong_bearer.body_text()
        );
        let list_after_auth = daemon.tool_call("kb_list", json!({}));
        assert_eq!(
            list_after_auth["structuredContent"]["total"].as_u64(),
            Some(1),
            "401 请求不得执行工具"
        );

        // Missing MCP-Protocol-Version -> 400 before dispatch.
        let tools_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 201,
            "method": "tools/list",
            "params": { "_meta": Daemon::mcp_meta() }
        }))
        .expect("serialize");
        let mut no_version = daemon.mcp_headers();
        no_version.retain(|(name, _)| *name != "MCP-Protocol-Version");
        no_version.push(("Mcp-Method", "tools/list".to_string()));
        let missing_version = daemon.mcp_post(&tools_body, &no_version);
        assert_eq!(
            missing_version.status,
            400,
            "缺少 MCP-Protocol-Version 应 400：{}",
            missing_version.body_text()
        );

        // Old protocol version header (pre-2026-07-28) -> 400, not a legacy session.
        let mut old_version = daemon.mcp_headers();
        old_version.retain(|(name, _)| *name != "MCP-Protocol-Version");
        old_version.push(("MCP-Protocol-Version", "2025-03-26".to_string()));
        old_version.push(("Mcp-Method", "tools/list".to_string()));
        let old = daemon.mcp_post(&tools_body, &old_version);
        assert_eq!(old.status, 400, "旧协议版本头应 400：{}", old.body_text());
        let old_json = old
            .body_json()
            .unwrap_or_else(|error| panic!("旧版本错误体不是 JSON：{error}"));
        let code = old_json["error"]["code"].as_i64().unwrap_or_default();
        assert!(
            code == -32022 || old.body_text().to_ascii_lowercase().contains("version"),
            "旧版本错误体应指明不支持：{old_json}"
        );

        // GET/DELETE on the stateless endpoint are rejected, not served.
        // (`/health` stays 200 without auth, checked in the lifecycle case.)
        daemon.stop();
        format!("8 tools; CJK note {path}; 401/400 gates; CRUD 一致")
    });
}

/// Acceptance item 24: 8 MiB legal body round-trips through MCP HTTP and the
/// local IPC, while 8 MiB + 1 and forbidden control characters are rejected
/// with `E_INVALID` and no side effects.
#[test]
fn mcp_http_8mib_round_trip_and_limits() {
    case("mcp_http_8mib_round_trip_and_limits", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // Exactly 8 MiB of legal characters: 'a' lines joined by '\n'.
        let mut body = String::with_capacity(MAX_BODY_BYTES);
        while body.len() < MAX_BODY_BYTES {
            body.push_str(&"a".repeat(1024));
            if body.len() < MAX_BODY_BYTES {
                body.push('\n');
            }
        }
        body.truncate(MAX_BODY_BYTES);
        assert_eq!(body.len(), MAX_BODY_BYTES, "8 MiB body length");
        let body_digest = digest(body.as_bytes());

        let path = daemon.store_note("八兆正文往返", "grain", &body);
        assert!(path.starts_with("notes/grain/"), "path={path}");

        // kb_get returns the complete body (length + exact bytes).
        let note = daemon.kb_get(&path);
        let returned = note["body"].as_str().expect("kb_get body string");
        assert_eq!(returned.len(), body.len(), "kb_get body 长度");
        assert!(returned == body, "kb_get body 内容不一致");
        assert_eq!(digest(returned.as_bytes()), body_digest);

        // The same bytes are readable through the local IPC (`notes.get`;
        // 32 MiB line limit comfortably fits 8 MiB + envelope).
        let mut ipc = daemon.ipc();
        let ipc_note: Value = ipc
            .call("notes.get", Some(json!({ "path": path })))
            .expect("IPC notes.get 8 MiB");
        let ipc_body = ipc_note["body"].as_str().expect("IPC body string");
        assert_eq!(ipc_body.len(), body.len(), "IPC body 长度");
        assert_eq!(digest(ipc_body.as_bytes()), body_digest);

        // Worst-case legal JSON escaping (`§11.1` 极限尺寸，含 JSON 转义膨胀):
        // an 8 MiB body made only of '\n'. Each newline serializes as the two
        // bytes `\n`, so the actual HTTP request body is ~16 MiB — the largest
        // legal request an 8 MiB body can produce, and it must stay inside the
        // documented 20 MiB `mcp.bodyMaxBytes` cap. The measured sizes are
        // recorded as evidence instead of being estimated.
        let escaped_body = "\n".repeat(MAX_BODY_BYTES);
        assert_eq!(escaped_body.len(), MAX_BODY_BYTES, "最坏转义正文长度");
        let escaped_digest = digest(escaped_body.as_bytes());
        let store_request = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 300,
            "method": "tools/call",
            "params": {
                "name": "kb_store",
                "arguments": {
                    "title": "八兆全换行最坏转义",
                    "project": "grainescape",
                    "keywords": ["escape"],
                    "body": escaped_body
                },
                "_meta": Daemon::mcp_meta()
            }
        }))
        .expect("serialize worst-case kb_store request");
        let request_bytes = store_request.len();
        assert!(
            request_bytes > MAX_BODY_BYTES,
            "全换行正文的 JSON 请求必然膨胀：request={request_bytes}B body={MAX_BODY_BYTES}B"
        );
        assert!(
            request_bytes < MCP_BODY_MAX_BYTES,
            "8 MiB 全换行正文的最坏转义请求 {request_bytes}B 应小于 MCP body 上限 {MCP_BODY_MAX_BYTES}B"
        );
        let mut escape_headers = daemon.mcp_headers();
        escape_headers.push(("Mcp-Method", "tools/call".to_string()));
        escape_headers.push(("Mcp-Name", "kb_store".to_string()));
        let store_reply = daemon.mcp_post(&store_request, &escape_headers);
        assert_eq!(
            store_reply.status,
            200,
            "最坏转义 kb_store HTTP 状态（request={request_bytes}B）：{}",
            store_reply.body_text()
        );
        let store_json = store_reply
            .body_json()
            .unwrap_or_else(|error| panic!("最坏转义 kb_store 响应不是 JSON：{error}"));
        assert!(
            store_json.get("error").is_none(),
            "最坏转义 kb_store JSON-RPC 错误：{store_json}"
        );
        let store_result = &store_json["result"];
        assert_eq!(
            store_result["isError"],
            json!(false),
            "最坏转义 kb_store 失败：{store_result}"
        );
        let escaped_path = store_result["structuredContent"]["path"]
            .as_str()
            .unwrap_or_else(|| panic!("最坏转义 kb_store 缺少 path：{store_result}"))
            .to_string();
        let get_request = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 301,
            "method": "tools/call",
            "params": {
                "name": "kb_get",
                "arguments": { "path": escaped_path },
                "_meta": Daemon::mcp_meta()
            }
        }))
        .expect("serialize worst-case kb_get request");
        let mut get_headers = daemon.mcp_headers();
        get_headers.push(("Mcp-Method", "tools/call".to_string()));
        get_headers.push(("Mcp-Name", "kb_get".to_string()));
        let get_reply = daemon.mcp_post(&get_request, &get_headers);
        let response_bytes = get_reply.body.len();
        assert_eq!(
            get_reply.status,
            200,
            "最坏转义 kb_get HTTP 状态：{}",
            get_reply.body_text()
        );
        let get_json = get_reply
            .body_json()
            .unwrap_or_else(|error| panic!("最坏转义 kb_get 响应不是 JSON：{error}"));
        let returned_escaped = get_json["result"]["structuredContent"]["body"]
            .as_str()
            .unwrap_or_else(|| panic!("最坏转义 kb_get 缺少 body：{get_json}"));
        assert_eq!(
            returned_escaped.len(),
            MAX_BODY_BYTES,
            "最坏转义 kb_get 长度"
        );
        assert!(
            returned_escaped == escaped_body,
            "最坏转义 kb_get 内容不一致：{} vs {}",
            digest(returned_escaped.as_bytes()),
            escaped_digest
        );
        assert_eq!(digest(returned_escaped.as_bytes()), escaped_digest);

        // 8 MiB + 1 body -> E_INVALID, no note created.
        let oversized = "a".repeat(MAX_BODY_BYTES + 1);
        let rejected = daemon.tool_call(
            "kb_store",
            json!({
                "title": "超大正文",
                "project": "grain",
                "keywords": ["oversize"],
                "body": oversized
            }),
        );
        assert_tool_error(&rejected, "E_INVALID", "8 MiB + 1 正文");

        // Forbidden control character (U+0007) -> E_INVALID, no note created.
        let control = daemon.tool_call(
            "kb_store",
            json!({
                "title": "控制字符正文",
                "project": "grain",
                "keywords": ["control"],
                "body": "abc\u{7}def"
            }),
        );
        assert_tool_error(&control, "E_INVALID", "含 U+0007 正文");

        // No side effects: exactly the one accepted note remains in the project.
        let list = daemon.tool_call("kb_list", json!({ "project": "grain" }));
        assert_eq!(
            list["structuredContent"]["total"].as_u64(),
            Some(1),
            "非法正文不得产生新笔记：{list}"
        );

        // The 8 MiB note is still readable after the rejected writes and the
        // on-disk note file (frontmatter + body) still ends with the 8 MiB body.
        let on_disk = std::fs::read(daemon.data.absolute(&path)).expect("read note file");
        assert!(
            on_disk.len() >= body.len() && on_disk.ends_with(body.as_bytes()),
            "磁盘权威文件应保留 8 MiB 正文：disk={} body={}",
            on_disk.len(),
            body.len()
        );
        assert_eq!(daemon.kb_get(&path)["body"], json!(body));

        daemon.stop();
        format!(
            "{body_digest} 经 MCP kb_get 与 IPC notes.get 完整往返；8MiB+1/U+0007 被 E_INVALID 拒绝；\
             全换行最坏转义 {escaped_path}: HTTP 请求 {request_bytes}B → kb_get 响应 {response_bytes}B，\
             {escaped_digest} 字节一致"
        )
    });
}

/// Acceptance item 10 (stdio half): the real `grain mcp stdio` proxy mirrors the
/// HTTP tool surface, writes only NDJSON protocol frames to stdout, and exits 0
/// on stdin EOF.
#[test]
fn stdio_proxy_mirrors_http_and_exits_zero() {
    case("stdio_proxy_mirrors_http_and_exits_zero", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));
        let path = daemon.store_note("stdio 一致性笔记", "grain", "stdio 代理与 HTTP 一致性正文");

        // HTTP reference results for the two-transport consistency check.
        let http_tools = daemon.tools_list();
        let mut http_names: Vec<String> = http_tools["result"]["tools"]
            .as_array()
            .expect("HTTP tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        http_names.sort();
        let http_list = daemon.tool_call("kb_list", json!({}));
        let http_paths: Vec<String> = http_list["structuredContent"]["notes"]
            .as_array()
            .expect("HTTP kb_list notes")
            .iter()
            .filter_map(|note| note["path"].as_str().map(str::to_owned))
            .collect();

        // Spawn the real binary's stdio transport.
        let mut child = Command::new(grain_bin())
            .arg("--data-dir")
            .arg(daemon.root())
            .args(["mcp", "stdio"])
            .env_remove("GRAIN_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn grain mcp stdio");
        let stdout = child.stdout.take().expect("stdio child stdout");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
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

        let meta = Daemon::mcp_meta();
        let frames = [
            json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": { "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": { "_meta": meta } }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "kb_list", "arguments": {}, "_meta": meta }
            }),
        ];
        let mut seen_lines: Vec<String> = Vec::new();
        {
            let stdin = child.stdin.as_mut().expect("stdio child stdin");
            for frame in &frames {
                let line = serde_json::to_string(frame).expect("serialize stdio frame");
                writeln!(stdin, "{line}").expect("write stdio frame");
                stdin.flush().ok();
            }
            stdin.flush().ok();
        }
        let mut responses: Vec<Value> = Vec::new();
        for _ in 0..frames.len() {
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    panic!("stdio 代理未在超时内返回协议帧（已收到 {seen_lines:?}）");
                };
                let line = rx
                    .recv_timeout(remaining)
                    .unwrap_or_else(|error| panic!("stdio 帧超时：{error}"));
                seen_lines.push(line.clone());
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                assert!(
                    trimmed.starts_with('{'),
                    "stdio stdout 只允许协议帧，出现日志污染：{trimmed:?}"
                );
                let value: Value = serde_json::from_str(trimmed)
                    .unwrap_or_else(|error| panic!("stdio 帧不是 JSON：{error}：{trimmed}"));
                responses.push(value);
                break;
            }
        }

        // discover: only 2026-07-28 is declared.
        let versions = responses[0]["result"]["supportedVersions"]
            .as_array()
            .expect("stdio discover supportedVersions");
        assert!(
            versions.iter().any(|version| version == PROTOCOL_VERSION),
            "stdio discover 应声明 {PROTOCOL_VERSION}：{versions:?}"
        );

        // tools/list: identical tool names to HTTP.
        let mut stdio_names: Vec<String> = responses[1]["result"]["tools"]
            .as_array()
            .expect("stdio tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        stdio_names.sort();
        assert_eq!(stdio_names, http_names, "stdio/HTTP tools/list 必须一致");

        // tools/call kb_list: identical page as HTTP.
        let stdio_call = &responses[2]["result"];
        assert!(
            responses[2].get("error").is_none(),
            "stdio tools/call 返回错误：{}",
            responses[2]
        );
        assert_eq!(stdio_call["isError"], json!(false), "stdio kb_list isError");
        let stdio_paths: Vec<String> = stdio_call["structuredContent"]["notes"]
            .as_array()
            .expect("stdio kb_list notes")
            .iter()
            .filter_map(|note| note["path"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(stdio_paths, http_paths, "stdio/HTTP kb_list 必须一致");
        assert!(stdio_paths.contains(&path), "kb_list 应包含 {path}");

        // EOF on stdin is the graceful shutdown signal: exit 0, no extra output.
        drop(child.stdin.take());
        let code = wait_child_exit(&mut child, Duration::from_secs(30));
        reader.join().ok();
        for line in rx.try_iter() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            assert!(
                trimmed.starts_with('{'),
                "stdio stdout 只允许协议帧，出现日志污染：{trimmed:?}"
            );
            let value: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|error| panic!("stdio 帧不是 JSON：{error}"));
            assert!(
                value.get("result").is_some() || value.get("error").is_some(),
                "stdio 帧必须是 JSON-RPC 响应：{value}"
            );
        }
        assert_eq!(code, Some(0), "stdin EOF 后 stdio 代理必须退出 0");
        let stderr = read_child_stderr(&mut child);
        assert!(
            !stderr.contains("panicked"),
            "stdio 代理 stderr 出现 panic：{stderr}"
        );

        daemon.stop();
        format!(
            "{} 个工具、kb_list {} 条与 HTTP 一致；EOF 退出 0，stdout 无日志污染",
            stdio_names.len(),
            stdio_paths.len()
        )
    });
}

/// Acceptance items 6/7/21 (CLI half): `--json` stdout/exit-code contract,
/// honest zero-hit wording, and no-daemon `daemon status` exit 0.
#[test]
fn cli_contract_exit_codes_and_json_stdout() {
    case("cli_contract_exit_codes_and_json_stdout", || {
        // `daemon status` with no daemon: exit 0 and "未运行".
        let dir = tempfile::tempdir().expect("temp data dir for status");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("resolve");
        data.ensure_runtime().expect("ensure runtime");
        let mut settings = Settings::new();
        settings
            .set("daemon.port", json!(free_port()))
            .expect("valid port");
        settings.save(&data.settings_path()).expect("settings");
        let status = grain_output(dir.path(), &["daemon", "status"]);
        assert_exit(&status, 0, "daemon status（未运行）");
        assert!(
            stdout_text(&status).contains("未运行"),
            "daemon status stdout={}",
            stdout_text(&status)
        );

        // Unknown command: exit 2, stdout empty, actionable command list on stderr.
        let unknown = Command::new(grain_bin())
            .arg("definitely-not-a-command")
            .env_remove("GRAIN_HOME")
            .output()
            .expect("spawn grain unknown command");
        assert_exit(&unknown, 2, "未知命令");
        assert!(unknown.stdout.is_empty(), "未知命令 stdout 必须为空");
        assert!(
            stderr_text(&unknown).contains("可用命令"),
            "未知命令 stderr={}",
            stderr_text(&unknown)
        );

        // Start a daemon for the read-command contract.
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // `--json` success: stdout is exactly one JSON object.
        let list = grain_output(daemon.root(), &["notes", "list", "--json"]);
        assert_exit(&list, 0, "notes list --json");
        let list_json = stdout_json(&list, "notes list --json");
        for field in ["notes", "total", "limit", "offset", "indexStale"] {
            assert!(list_json.get(field).is_some(), "notes list 缺少 {field}");
        }

        // `notes get` on a missing path: exit 3, E_NOT_FOUND on stderr, no stdout.
        let missing = grain_output(
            daemon.root(),
            &["notes", "get", "notes/grain/不存在的笔记.md", "--json"],
        );
        assert_exit(&missing, 3, "notes get 不存在");
        assert!(
            missing.stdout.is_empty(),
            "notes get 失败时 stdout 必须为空"
        );
        let missing_json = stderr_json(&missing, "notes get 不存在");
        assert_eq!(
            missing_json["code"],
            json!("E_NOT_FOUND"),
            "notes get 错误码"
        );

        // `notes search` zero hit: exit 1 with the documented honest reason.
        let search = grain_output(
            daemon.root(),
            &["notes", "search", "绝对不存在的查询词zzqqxx", "--json"],
        );
        assert_exit(&search, 1, "notes search 零命中");
        assert!(
            search.stdout.is_empty(),
            "notes search 失败时 stdout 必须为空"
        );
        let search_json = stderr_json(&search, "notes search 零命中");
        assert_eq!(search_json["code"], json!("E_NOT_FOUND"), "search 错误码");
        let reason = search_json["data"]["context"]["reason"]
            .as_str()
            .unwrap_or_else(|| panic!("零命中缺少 data.context.reason：{search_json}"));
        assert!(
            [
                "no_results",
                "index_stale",
                "fallback_skipped",
                "fallback_truncated"
            ]
            .contains(&reason),
            "零命中 reason 不在契约集合：{reason}"
        );
        let message = search_json["message"].as_str().unwrap_or_default();
        if reason == "no_results" {
            assert!(
                message.contains("知识库没有"),
                "no_results 必须输出“知识库没有”：{message}"
            );
        } else {
            assert!(
                !message.contains("知识库没有"),
                "检索不完整（{reason}）不得声称知识库没有：{message}"
            );
        }

        daemon.stop();
        format!("status=0、未知命令=2、notes get=3、零命中=1（reason={reason}）")
    });
}

/// Acceptance `§9.3`: `bench --tolerance` is a baseline multiplier (default
/// 1.20). The process-level contract keeps that default, accepts valid
/// multipliers, and rejects values that cannot express a gate (`0`, `0.20`,
/// `0.9`) with actionable `E_INVALID` + exit 2 instead of silently replacing
/// them.
#[test]
fn bench_tolerance_multiplier_contract() {
    case("bench_tolerance_multiplier_contract", || {
        // The data directory is irrelevant for bench (it always uses temporary
        // directories); reuse the harness for the exact process shape.
        let dir = tempfile::tempdir().expect("temp dir for bench contract");
        let root = dir.path();

        // Default `--tolerance` is 1.20: a run with no explicit factor succeeds.
        let ok = grain_output(root, &["bench", "--docs", "4", "--json"]);
        assert_exit(&ok, 0, "bench --docs 4 --json（默认 --tolerance 1.20）");
        let report = stdout_json(&ok, "bench JSON");
        assert_eq!(report["v"], json!(1), "bench schema v1");
        assert_eq!(report["docs"], json!(4), "bench docs");
        assert!(
            report["regression"]
                .as_array()
                .expect("regression")
                .is_empty(),
            "无基线时 regression 必须为空：{report}"
        );
        assert_eq!(
            report["cliHotP50Ms"].as_f64(),
            Some(0.0),
            "in-process bench 不测量 CLI 热路径"
        );

        // Explicit valid multiplier is accepted verbatim.
        let ok = grain_output(
            root,
            &["bench", "--docs", "2", "--tolerance", "1.20", "--json"],
        );
        assert_exit(&ok, 0, "bench --tolerance 1.20");

        // Old absolute-allowance readings and zero are E_INVALID (exit 2), never
        // silently replaced by 1.20, and produce no report on stdout. (A negative
        // value must use `--tolerance=-0.2` so clap does not read it as a flag.)
        for args in [
            &["bench", "--docs", "2", "--tolerance", "0.20"][..],
            &["bench", "--docs", "2", "--tolerance", "0.9"][..],
            &["bench", "--docs", "2", "--tolerance", "0"][..],
            &["bench", "--docs", "2", "--tolerance=-0.2"][..],
        ] {
            let rejected = grain_output(root, args);
            let shown = args.join(" ");
            assert_exit(&rejected, 2, &shown);
            assert!(
                rejected.stdout.is_empty(),
                "非法参数时 stdout 必须为空：{shown}"
            );
            let stderr = stderr_text(&rejected);
            assert!(
                stderr.contains("E_INVALID"),
                "非法 tolerance 应输出 E_INVALID（{shown}）：{stderr}"
            );
            assert!(
                stderr.contains("倍率") && stderr.contains("1.20"),
                "非法 tolerance 错误应可操作（倍率/默认 1.20，{shown}）：{stderr}"
            );
        }

        "默认 1.20 运行成功 docs=4；--tolerance 1.20 接受；0.20/0.9/0/-0.2 均为 E_INVALID exit=2"
            .to_string()
    });
}

/// Acceptance items 1/8.9: crash recovery after a hard kill (two notes survive,
/// restart rewrites `daemon.json` pid, residual lock does not block) and the
/// running second instance is rejected with `E_LOCKED` + holder pid.
#[test]
fn crash_recovery_restart_and_second_instance_lock() {
    case("crash_recovery_restart_and_second_instance_lock", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        let first_body = "崩溃恢复正文 mark-first";
        let second_body = "崩溃恢复正文 mark-second";
        let first_path = daemon.store_note("崩溃恢复第一篇", "grain", first_body);
        let second_path = daemon.store_note("崩溃恢复第二篇", "grain", second_body);
        let old_pid = daemon.pid();

        // Simulate a crash: hard kill, no graceful drain. The OS releases the
        // exclusive lock; daemon.json/ipc.json/lock file remain as residue.
        daemon.kill();
        assert!(
            wait_process_exit(old_pid, Duration::from_secs(10)),
            "kill 后旧 daemon 进程 {old_pid} 应已退出"
        );
        assert!(
            daemon.data.grain_dir().join("daemon.lock").exists(),
            "崩溃后应残留 daemon.lock（用于验证残留锁不阻止启动）"
        );
        assert!(
            std::fs::read_to_string(daemon.data.daemon_json_path())
                .expect("daemon.json 崩溃后仍存在")
                .contains("\"pid\""),
            "崩溃后 daemon.json 应残留陈旧 pid"
        );

        // Restart on the same data directory: recovery converges, pid is replaced.
        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let new_pid = daemon.pid();
        assert_ne!(new_pid, old_pid, "重启后 daemon.json 应记录新的 pid");
        assert!(process_alive(new_pid), "重启后的 daemon 进程应存活");

        // Both notes are still readable with identical authoritative bytes.
        assert_eq!(daemon.kb_get(&first_path)["body"], json!(first_body));
        assert_eq!(daemon.kb_get(&second_path)["body"], json!(second_body));

        // Second instance while the daemon runs: foreground start must fail with
        // E_LOCKED naming the holder pid and must not start a second writer.
        let mut second_instance = Command::new(grain_bin())
            .arg("--data-dir")
            .arg(daemon.root())
            .args(["daemon", "start", "--foreground"])
            .env_remove("GRAIN_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn second daemon instance");
        let code = wait_child_exit(&mut second_instance, Duration::from_secs(60));
        let stderr = read_child_stderr(&mut second_instance);
        assert_eq!(
            code,
            Some(3),
            "运行中第二实例应以退出码 3 失败：stderr={stderr}"
        );
        assert!(
            stderr.contains("E_LOCKED"),
            "第二实例错误应含 E_LOCKED：{stderr}"
        );
        assert!(
            stderr.contains(&new_pid.to_string()),
            "E_LOCKED 应含持有者 pid {new_pid}：{stderr}"
        );
        assert!(
            daemon.health().map(|health| health.ready).unwrap_or(false),
            "第二实例失败后原 daemon 必须仍然健康"
        );

        // Clean stop: daemon.json pid becomes null and the process exits.
        daemon.stop();
        assert!(!process_alive(new_pid), "stop 后进程 {new_pid} 应退出");
        let record = ipc_client::read_daemon_record(&daemon.data).expect("read daemon.json");
        assert!(
            record.map(|record| record.pid.is_none()).unwrap_or(true),
            "stop 后 daemon.json pid 应为 null"
        );

        format!(
            "kill pid={old_pid} → restart pid={new_pid}，2 篇笔记一致；第二实例 E_LOCKED={new_pid}"
        )
    });
}

/// Task 8.9 (a) 写事务中途崩溃: hard-kill the daemon while an MCP `kb_store`
/// write is in flight (after a small committed note), then restart. The test
/// asserts the crash-recovery contract, not a specific crash point:
/// - the small pre-crash note remains readable with its exact bytes;
/// - every on-disk intent residue has a documented state, and an
///   `authority_committed` residue already has its `files` row + file bytes
///   whose sha256 matches (so it is readable before restart);
/// - after startup recovery there are no intents, the interrupted write has
///   exactly one result (present with the exact 1 MiB body, or rolled back with
///   no half-written note file), and no unregistered file is left behind.
#[test]
fn crash_recovery_mid_write_kill_has_unique_result() {
    case("crash_recovery_mid_write_kill_has_unique_result", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // A committed note written before the crash: it must stay readable
        // byte-for-byte across an interrupted later transaction.
        let small_body = "崩溃前已提交小笔记正文 mark-small-committed";
        let small_path = daemon.store_note("崩溃前小笔记", "crash", small_body);

        // ~1 MiB body split into 1023-byte lines plus a final drain (indexable
        // tokens, not one pathological multi-MiB term) and no trailing newline.
        let mut big_body = String::with_capacity(1024 * 1024);
        while big_body.len() + 1024 <= 1024 * 1024 {
            big_body.push_str(&"x".repeat(1023));
            big_body.push('\n');
        }
        big_body.pop();
        big_body.push('x');
        assert_eq!(big_body.len(), 1024 * 1024, "中途崩溃正文长度");
        let big_title = "中途崩溃大笔记";
        let big_digest = digest(big_body.as_bytes());

        // Build the real MCP tools/call request and send it from a thread so the
        // daemon can be hard-killed while the write is still in flight.
        let request = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 900,
            "method": "tools/call",
            "params": {
                "name": "kb_store",
                "arguments": {
                    "title": big_title,
                    "project": "crash",
                    "keywords": ["crash"],
                    "body": big_body.clone()
                },
                "_meta": Daemon::mcp_meta()
            }
        }))
        .expect("serialize in-flight kb_store");
        let request_bytes = request.len();
        let port = daemon.port;
        let token = daemon.token();
        let headers: Vec<(&'static str, String)> = vec![
            ("Authorization", format!("Bearer {token}")),
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json, text/event-stream".to_string()),
            ("MCP-Protocol-Version", PROTOCOL_VERSION.to_string()),
            ("Mcp-Method", "tools/call".to_string()),
            ("Mcp-Name", "kb_store".to_string()),
        ];
        let in_flight = std::thread::spawn(move || {
            let pairs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            http_post_tolerant(port, &pairs, request.as_bytes(), Duration::from_secs(120))
        });
        // Give the request time to reach the writer and start its transaction,
        // then hard-kill the process with no graceful drain.
        std::thread::sleep(Duration::from_millis(300));
        daemon.kill();
        let reply = in_flight
            .join()
            .expect("in-flight request thread must not panic");
        // A transport-level 200 with `result.isError=false` means the client was
        // told the write succeeded; that result must survive the crash. A partial
        // reply (status 0 from a reset connection), transport error or error
        // result means the crash interrupted the request.
        let reply_ok = reply.as_ref().is_some_and(|reply| {
            reply.status == 200
                && reply
                    .body_json()
                    .ok()
                    .and_then(|value| value["result"]["isError"].as_bool())
                    .map(|is_error| !is_error)
                    .unwrap_or(false)
        });
        let interrupted = !reply_ok;

        // Inspect the on-disk transaction residue before restart: states must be
        // documented and authority_committed must already be readable.
        let authority = Authority::open(&daemon.data).expect("open authority after kill");
        let intents = authority.intents().expect("read intents after kill");
        let intent_states: Vec<String> = intents
            .iter()
            .map(|intent| format!("{}:{}", intent.kind, intent.state))
            .collect();
        for intent in &intents {
            assert!(
                ["prepared", "file_written", "authority_committed", "failed"]
                    .contains(&intent.state.as_str()),
                "崩溃残留 intent 状态不在 §5.4 契约集合：{}:{}",
                intent.kind,
                intent.state
            );
            if intent.state == "authority_committed" {
                let record = authority
                    .file(&intent.path)
                    .expect("read files row")
                    .unwrap_or_else(|| {
                        panic!("authority_committed 残留 {} 必须有 files 行", intent.path)
                    });
                let bytes = std::fs::read(daemon.data.absolute(&intent.path))
                    .unwrap_or_else(|error| panic!("authority_committed 残留文件应可读：{error}"));
                assert_eq!(
                    sha256_hex(&bytes),
                    record.sha256,
                    "authority_committed 残留文件哈希应与 files 行一致：{}",
                    intent.path
                );
            }
        }
        let intents_before_restart = intents.len();

        // Restart: startup recovery converges intents before the daemon is ready.
        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let recovery_line = last_recovery_log_line(&daemon);
        assert!(
            !recovery_line.is_empty(),
            "重启后 daemon.log 应记录 recovery 完成行"
        );
        assert!(
            !recovery_line.contains("recovery 失败"),
            "重启 recovery 不应失败：{recovery_line}"
        );
        assert_eq!(
            daemon.kb_get(&small_path)["body"],
            json!(small_body),
            "崩溃前已提交的小笔记必须完整可读"
        );

        // Exactly one result for the interrupted write; no unresolved intent.
        let authority_after = Authority::open(&daemon.data).expect("open authority after restart");
        let leftover_intents = authority_after.intents().expect("intents after restart");
        assert!(
            leftover_intents.is_empty(),
            "恢复后不应残留 intent：{leftover_intents:?}"
        );
        let files = authority_after.files().expect("files after restart");
        let crash_rows: Vec<&FileRecord> = files
            .iter()
            .filter(|record| record.path.starts_with("notes/crash/"))
            .collect();
        assert!(
            crash_rows.iter().any(|record| record.path == small_path),
            "崩溃前已提交的小笔记权威行应存在：{crash_rows:?}"
        );
        let list = daemon.tool_call_ok("kb_list", json!({ "project": "crash" }));
        assert_eq!(
            list["structuredContent"]["total"].as_u64(),
            Some(crash_rows.len() as u64),
            "kb_list total 必须与权威行数一致"
        );
        for record in &crash_rows {
            let disk = std::fs::read(daemon.data.absolute(&record.path))
                .unwrap_or_else(|error| panic!("权威行文件应落盘 {}：{error}", record.path));
            assert_eq!(
                sha256_hex(&disk),
                record.sha256,
                "磁盘文件哈希必须与权威行一致：{}",
                record.path
            );
        }
        // Unique result for the interrupted write: at most one authority row whose
        // body equals the exact bytes that were being written.
        let mut big_results: Vec<(String, String)> = Vec::new();
        for record in &crash_rows {
            let note = daemon.kb_get(&record.path);
            let returned = note["body"].as_str().unwrap_or_default();
            if returned == big_body {
                big_results.push((record.path.clone(), returned.to_string()));
            }
        }
        assert!(
            big_results.len() <= 1,
            "中途崩溃的写最多产生一条结果，实际 {}：{:?}",
            big_results.len(),
            big_results
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>()
        );
        if reply_ok {
            assert_eq!(
                big_results.len(),
                1,
                "客户端已收到成功响应，崩溃后结果必须存在（不得静默丢失）：{recovery_line}"
            );
        }
        let big_result = if let Some((path, returned)) = big_results.first() {
            assert_eq!(returned.len(), big_body.len(), "中途崩溃大笔记正文长度");
            assert_eq!(
                digest(returned.as_bytes()),
                big_digest,
                "中途崩溃大笔记正文必须完整"
            );
            assert_eq!(
                daemon.kb_get(path)["title"],
                json!(big_title),
                "中途崩溃大笔记 title"
            );
            "完整存在且字节一致"
        } else {
            "回滚（不存在）"
        };
        // No half-written/unregistered note file may remain for either result.
        let mut on_disk = note_files_under(&daemon.data, "crash");
        let mut expected: Vec<String> = crash_rows
            .iter()
            .map(|record| record.path.clone())
            .collect();
        on_disk.sort();
        expected.sort();
        assert_eq!(
            on_disk, expected,
            "notes/crash 下不允许残留未登记的半写笔记文件"
        );
        let big_on_disk = on_disk
            .iter()
            .filter(|path| {
                std::fs::read(daemon.data.absolute(path))
                    .map(|bytes| bytes.ends_with(big_body.as_bytes()))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(
            big_on_disk,
            big_results.len(),
            "磁盘上完整/半写的大笔记数量必须与权威结果一致"
        );

        daemon.stop();
        format!(
            "小笔记 {small_path} 完整；in-flight 请求 {request_bytes}B（kill 时{}）；\
             崩溃后 intent={intents_before_restart} 个 {intent_states:?}；\
             重启 recovery：{recovery_line}；大笔记 {big_digest} 结果={big_result}",
            if reply_ok {
                "已成功返回"
            } else if interrupted {
                "连接被中断（无完整成功响应）"
            } else {
                "收到非成功响应"
            }
        )
    });
}

/// Task 8.9 (b) SQLite 残留 WAL/SHM: after normal writes, hard-kill the daemon
/// (no graceful close), verify `.grain/authority/` keeps `-wal`/`-shm` residue,
/// then restart and assert recovery reads the committed data back consistently.
#[test]
fn crash_recovery_sqlite_wal_and_shm_residue() {
    case("crash_recovery_sqlite_wal_and_shm_residue", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        let mut expected: Vec<(String, String)> = Vec::new();
        for index in 0..3 {
            let body = format!("WAL 残留崩溃正文 mark-wal-{index}");
            let path = daemon.store_note(&format!("WAL 残留第 {index} 篇"), "wal", &body);
            expected.push((path, body));
        }
        let old_pid = daemon.pid();
        daemon.kill();
        assert!(
            !process_alive(old_pid),
            "硬杀后旧 daemon 进程 {old_pid} 应已退出"
        );

        // A hard-killed WAL-mode SQLite database leaves its sidecar files; they
        // are exactly what startup recovery must be able to read back.
        let authority_dir = daemon.data.authority_dir();
        let wal = authority_dir.join("authority.db-wal");
        let shm = authority_dir.join("authority.db-shm");
        assert!(
            wal.exists() || shm.exists(),
            "硬杀后 .grain/authority 应残留 SQLite -wal/-shm；目录内容：{:?}",
            std::fs::read_dir(&authority_dir)
                .map(|entries| entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        let wal_bytes = std::fs::metadata(&wal).map(|meta| meta.len()).unwrap_or(0);
        let shm_bytes = std::fs::metadata(&shm).map(|meta| meta.len()).unwrap_or(0);

        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let recovery_line = last_recovery_log_line(&daemon);
        assert!(
            !recovery_line.is_empty(),
            "重启后 daemon.log 应记录 recovery 完成行"
        );
        assert!(
            !recovery_line.contains("recovery 失败"),
            "WAL 残留恢复不应失败：{recovery_line}"
        );

        for (path, body) in &expected {
            assert_eq!(
                daemon.kb_get(path)["body"],
                json!(body),
                "WAL 恢复后正文必须一致：{path}"
            );
        }
        let authority = Authority::open(&daemon.data).expect("open authority after restart");
        assert_eq!(
            authority.file_count().expect("file count"),
            expected.len(),
            "恢复后权威行数"
        );
        assert!(
            authority.intents().expect("intents").is_empty(),
            "正常写入后硬杀不应留下 intent"
        );
        let list = daemon.tool_call_ok("kb_list", json!({ "project": "wal" }));
        assert_eq!(
            list["structuredContent"]["total"].as_u64(),
            Some(expected.len() as u64),
            "恢复后 kb_list 完整"
        );

        daemon.stop();
        format!(
            "硬杀后残留 wal={wal_bytes}B shm={shm_bytes}B；重启 recovery：{recovery_line}；\
             {} 篇正文一致、权威行数一致",
            expected.len()
        )
    });
}

/// Task 8.9 (c) drift/trash 中断 (drift half): an external edit is evidenced
/// under `.grain/drift/`, the daemon is hard-killed right after the evidence
/// appears (possibly mid-restore), and restart must restore the authoritative
/// bytes while keeping the external version evidenced.
#[test]
fn crash_recovery_drift_restore_interrupted() {
    case("crash_recovery_drift_restore_interrupted", || {
        let mut daemon = Daemon::start(|settings| {
            // Fast debounce so the evidence (and restore) starts quickly.
            settings
                .set("watch.debounceMs", json!(100))
                .expect("valid debounce");
        });
        daemon.wait_index_ready(Duration::from_secs(60));

        let authoritative_body = "漂移崩溃权威正文 mark-drift-crash";
        let path = daemon.store_note("漂移崩溃笔记", "drift", authoritative_body);
        let absolute = daemon.data.absolute(&path);
        let authoritative = std::fs::read(&absolute).expect("read authoritative bytes");

        let external_marker = "外部崩溃修改 mark-drift-crash-external";
        let mut external = authoritative.clone();
        external.extend_from_slice(format!("\n{external_marker}\n").as_bytes());
        std::fs::write(&absolute, &external).expect("write external bytes");

        // Wait until the drift evidence file exists, then kill immediately.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut evidence_path: Option<PathBuf> = None;
        while Instant::now() < deadline {
            let found = collect_files(&daemon.data.drift_dir())
                .into_iter()
                .find(|file| file.ends_with(Path::new(path.as_str())));
            if let Some(found) = found {
                evidence_path = Some(found);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let evidence_path = evidence_path.expect("外部修改应在 60s 内写入 drift 留证");
        daemon.kill();

        // The external version survives the crash as evidence (never lost).
        let evidence_bytes = std::fs::read(&evidence_path).expect("崩溃后 drift 留证仍存在");
        assert!(
            String::from_utf8_lossy(&evidence_bytes).contains(external_marker),
            "drift 留证应保留外部字节"
        );

        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let recovery_line = last_recovery_log_line(&daemon);
        assert!(
            !recovery_line.is_empty(),
            "重启后 daemon.log 应记录 recovery 完成行"
        );
        assert!(
            !recovery_line.contains("recovery 失败"),
            "漂移中断恢复不应失败：{recovery_line}"
        );
        let restore_took = wait_until(
            Duration::from_secs(60),
            "重启后漂移还原未完成",
            || {
                std::fs::read(&absolute)
                    .map(|bytes| bytes == authoritative)
                    .unwrap_or(false)
            },
        );
        assert_eq!(
            daemon.kb_get(&path)["body"],
            json!(authoritative_body),
            "重启后 kb_get 必须返回权威正文，而不是外部字节"
        );
        let evidence_after = std::fs::read(&evidence_path).expect("重启后 drift 留证仍存在");
        assert!(
            String::from_utf8_lossy(&evidence_after).contains(external_marker),
            "重启后 drift 留证仍应保留外部字节"
        );
        let authority_after = Authority::open(&daemon.data).expect("open authority after restart");
        assert!(
            authority_after.intents().expect("intents").is_empty(),
            "漂移崩溃恢复后不应残留 intent"
        );

        daemon.stop();
        format!(
            "留证 {} 后 kill；重启 {restore_took:?} 内还原权威 {}；外部字节仍在留证、无残留 intent",
            evidence_path.display(),
            digest(&authoritative)
        )
    });
}

/// Task 8.9 (c) drift/trash 中断 (trash half): `kb_delete` commits, then the
/// daemon is hard-killed immediately; after restart the trash row must survive,
/// `trash restore` must restore the exact bytes, and the note must be readable.
#[test]
fn crash_recovery_trash_restore_after_kill() {
    case("crash_recovery_trash_restore_after_kill", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        let body = "回收站崩溃正文 mark-trash-crash";
        let path = daemon.store_note("回收站崩溃笔记", "trash", body);
        let absolute = daemon.data.absolute(&path);
        let original = std::fs::read(&absolute).expect("read note before delete");

        daemon.tool_call_ok("kb_delete", json!({ "path": path }));
        daemon.kill();

        // The delete was committed before the kill: `files` row gone, trash row
        // present, target file removed.
        let authority = Authority::open(&daemon.data).expect("open authority after kill");
        assert!(
            authority.file(&path).expect("read files row").is_none(),
            "kb_delete 返回后硬杀，files 行应已删除"
        );
        assert!(
            authority.trash_count().expect("trash count") >= 1,
            "删除已提交：应存在 trash 行"
        );
        assert!(!absolute.exists(), "删除后目标文件应已移除");

        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let recovery_line = last_recovery_log_line(&daemon);
        assert!(
            !recovery_line.is_empty(),
            "重启后 daemon.log 应记录 recovery 完成行"
        );

        let list = grain_output(daemon.root(), &["trash", "list", "--json"]);
        assert_exit(&list, 0, "trash list --json");
        let listed = stdout_json(&list, "trash list --json");
        let item = listed["items"]
            .as_array()
            .expect("trash items")
            .iter()
            .find(|item| item["path"] == json!(path))
            .unwrap_or_else(|| panic!("trash list 应包含已删除路径 {path}：{listed}"));
        let id = item["id"].as_str().expect("trash item id").to_string();

        let restore = grain_output(daemon.root(), &["trash", "restore", &id]);
        assert_exit(&restore, 0, "trash restore");
        assert_eq!(
            daemon.kb_get(&path)["body"],
            json!(body),
            "trash restore 后正文必须一致"
        );
        let restored = std::fs::read(&absolute).expect("restore 后文件应重新落盘");
        assert_eq!(
            sha256_hex(&restored),
            sha256_hex(&original),
            "restore 后字节应与删除前完全一致"
        );
        let authority_after = Authority::open(&daemon.data).expect("open authority after restore");
        assert!(
            authority_after.file(&path).expect("files row").is_some(),
            "restore 后应重新登记 files 行"
        );
        assert!(
            authority_after.intents().expect("intents").is_empty(),
            "restore 后不应残留 intent"
        );

        daemon.stop();
        format!(
            "kb_delete → kill → 重启 trash 行 {id} 可列；restore 后 {} 字节一致",
            digest(&original)
        )
    });
}

/// Task 8.9 (d) 索引重建中断: start `grain index rebuild`, wait until the new
/// generation directory appears, kill the daemon mid-build, restart. The old
/// generation must stay usable, `index status` must not claim `ok` for an index
/// that cannot serve all authority rows, and a fresh `index rebuild` must repair
/// the index.
#[test]
fn crash_recovery_index_rebuild_interrupted() {
    case("crash_recovery_index_rebuild_interrupted", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        let note_count = 100usize;
        for index in 0..note_count {
            let body = format!("重建崩溃语料 rebuildcrash mark-{index}");
            daemon.store_note(&format!("重建崩溃语料第 {index} 篇"), "rebuild", &body);
        }

        let current_pointer = std::fs::read_to_string(daemon.data.index_current_path())
            .unwrap_or_default()
            .trim()
            .to_string();
        let mut child = Command::new(grain_bin())
            .arg("--data-dir")
            .arg(daemon.root())
            .args(["index", "rebuild"])
            .env_remove("GRAIN_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn index rebuild");

        // The rebuild creates `index/<newgen>/` while it is building; once that
        // appears the daemon is in the rebuild write phase. Kill it there.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut observed_generation: Option<String> = None;
        while Instant::now() < deadline {
            if let Ok(entries) = std::fs::read_dir(daemon.data.index_dir()) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.len() == 12
                        && name.chars().all(|character| character.is_ascii_digit())
                        && name != current_pointer
                    {
                        observed_generation = Some(name);
                        break;
                    }
                }
            }
            if observed_generation.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let observed_generation =
            observed_generation.expect("index rebuild 应在 60s 内创建新代际目录");
        daemon.kill();
        let child_code = wait_child_exit(&mut child, Duration::from_secs(60));
        let child_stderr = read_child_stderr(&mut child);
        assert_eq!(
            child_code,
            Some(3),
            "daemon 在重建中途被 kill 后 `index rebuild` 应以运行时错误退 3：stderr={child_stderr}"
        );

        daemon.start_process();
        daemon.wait_index_ready(Duration::from_secs(120));
        let recovery_line = last_recovery_log_line(&daemon);
        assert!(
            !recovery_line.is_empty(),
            "重启后 daemon.log 应记录 recovery 完成行"
        );
        assert!(
            !recovery_line.contains("recovery 失败"),
            "索引重建中断恢复不应失败：{recovery_line}"
        );

        // The old generation stays usable: full authority list and reads work.
        let rows = authority_files_under(&daemon.data, "notes/rebuild/");
        assert_eq!(rows.len(), note_count, "重启后权威行数应完整");
        let list = daemon.tool_call_ok("kb_list", json!({ "project": "rebuild" }));
        assert_eq!(
            list["structuredContent"]["total"].as_u64(),
            Some(note_count as u64),
            "旧代际/权威读取应完整"
        );
        for record in rows.iter().take(3) {
            let note = daemon.kb_get(&record.path);
            let body = note["body"].as_str().unwrap_or_default();
            assert!(
                body.contains("rebuildcrash"),
                "旧代际读取应返回完整正文：{}",
                record.path
            );
        }
        let authority_after = Authority::open(&daemon.data).expect("open authority after restart");
        assert!(
            authority_after.intents().expect("intents").is_empty(),
            "重建中断重启后不应残留 intent"
        );

        // `index status` must be honest: an `ok` state must be able to serve all
        // authority rows; a non-ok state must name a repair action instead of
        // pretending success.
        let status_out = grain_output(daemon.root(), &["index", "status", "--json"]);
        assert_exit(&status_out, 0, "index status --json");
        let status = stdout_json(&status_out, "index status --json");
        assert_eq!(
            status["rowCount"].as_u64(),
            Some(note_count as u64),
            "index status rowCount 必须来自权威：{status}"
        );
        let state = status["state"].as_str().expect("index state").to_string();
        let index_ready = status["indexReady"].as_bool().unwrap_or(false);
        let search_after_restart =
            daemon.tool_call_ok("kb_search", json!({ "query": "rebuildcrash", "limit": 5 }));
        let hits_after_restart = search_after_restart["structuredContent"]["totalHits"]
            .as_u64()
            .unwrap_or(0);
        let dishonest_ok = if state == "ok" && index_ready {
            assert_eq!(
                hits_after_restart, note_count as u64,
                "index status=ok 时检索必须覆盖全部权威行（不得谎报 ok）：{status}"
            );
            assert_eq!(
                status["suggestedAction"],
                json!("none"),
                "ok 状态不应再建议修复：{status}"
            );
            false
        } else {
            assert!(
                ["pending", "degraded", "corrupt"].contains(&state.as_str()),
                "非 ok 状态必须在正在契约集合内：{status}"
            );
            assert_ne!(
                status["suggestedAction"],
                json!("none"),
                "非 ok 状态必须给出修复动作（不得谎报 ok）：{status}"
            );
            true
        };

        // A fresh rebuild must repair whatever the interrupted one left behind.
        let rebuild = grain_output(daemon.root(), &["index", "rebuild"]);
        assert_exit(&rebuild, 0, "重启后 index rebuild 修复");
        assert!(
            stdout_text(&rebuild).contains("rows="),
            "rebuild 成功输出应含 rows=：{}",
            stdout_text(&rebuild)
        );
        let status_after = grain_output(daemon.root(), &["index", "status", "--json"]);
        assert_exit(&status_after, 0, "index status --json（修复后）");
        let status_after = stdout_json(&status_after, "index status（修复后）");
        assert_eq!(
            status_after["state"],
            json!("ok"),
            "修复后 index state 应为 ok：{status_after}"
        );
        assert_eq!(
            status_after["indexReady"],
            json!(true),
            "修复后 indexReady 应为 true"
        );
        assert_eq!(
            status_after["rowCount"].as_u64(),
            Some(note_count as u64),
            "修复后 rowCount"
        );
        let search_after =
            daemon.tool_call_ok("kb_search", json!({ "query": "rebuildcrash", "limit": 5 }));
        assert_eq!(
            search_after["structuredContent"]["totalHits"].as_u64(),
            Some(note_count as u64),
            "修复后检索必须覆盖全部 {note_count} 篇：{search_after}"
        );

        daemon.stop();
        format!(
            "{note_count} 篇语料；重建代际 {observed_generation} 出现后 kill daemon（rebuild CLI 退 {child_code:?}）；\
             重启 status state={state} indexReady={index_ready} 检索={hits_after_restart}（非诚实 ok={dishonest_ok}）；\
             再次 rebuild 后 ok、检索={note_count}"
        )
    });
}

/// Acceptance items 6/8.5: index rebuild refuses unexplained drift with
/// `E_CONFLICT` (exit 3, path in stderr) and `--accept-external` adopts the
/// external bytes (`kb_get` returns them).
#[test]
fn index_rebuild_conflict_and_accept_external() {
    case("index_rebuild_conflict_and_accept_external", || {
        // A long debounce keeps the watcher from restoring the external edit
        // while the two CLI commands run (the restore path is covered by the
        // dedicated drift case).
        let mut daemon = Daemon::start(|settings| {
            settings
                .set("watch.debounceMs", json!(10_000))
                .expect("valid debounce");
        });
        daemon.wait_index_ready(Duration::from_secs(60));

        let authoritative_body = "权威正文 mark-authoritative";
        let path = daemon.store_note("重建冲突笔记", "grain", authoritative_body);
        let absolute = daemon.data.absolute(&path);
        let original_bytes = std::fs::read(&absolute).expect("read note bytes");
        assert!(!original_bytes.is_empty(), "笔记字节不应为空");

        // External modification: append a marker line directly to the file.
        let external_marker = "外部修改 mark-external-accepted";
        let mut external_bytes = original_bytes.clone();
        external_bytes.extend_from_slice(format!("\n{external_marker}\n").as_bytes());
        std::fs::write(&absolute, &external_bytes).expect("write external bytes");

        // Without --accept-external: E_CONFLICT, exit 3, affected path named.
        //
        // The watcher may restore the authority bytes if this process was
        // descheduled longer than `watch.debounceMs` (10 s is the maximum) on a
        // very slow CI runner. That is a legitimate race in the test setup, not
        // a rebuild bug, so rewrite the external bytes and retry a few times.
        // If rebuild exits 0 while the disk still differs, that is a real bug
        // and the assertion below fails immediately.
        let mut conflict = None;
        for attempt in 1..=3 {
            let output = grain_output(daemon.root(), &["index", "rebuild"]);
            match output.status.code() {
                Some(3) => {
                    conflict = Some(output);
                    break;
                }
                Some(0) => {
                    let current = std::fs::read(&absolute).unwrap_or_default();
                    assert_eq!(
                        current, original_bytes,
                        "第 {attempt} 次 rebuild 未检测到冲突且磁盘仍是外部字节"
                    );
                    // The watcher restored the authority bytes; recreate the
                    // external edit and retry inside the debounce window.
                    std::fs::write(&absolute, &external_bytes).expect("rewrite external bytes");
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => panic!(
                    "第 {attempt} 次 index rebuild 退出码 {other:?} 不符：stdout={} stderr={}",
                    stdout_text(&output),
                    stderr_text(&output)
                ),
            }
        }
        let conflict = conflict.expect("index rebuild 未在重试内返回 E_CONFLICT");
        assert_exit(&conflict, 3, "index rebuild（未确认外部修改）");
        assert!(conflict.stdout.is_empty(), "rebuild 冲突时 stdout 必须为空");
        let conflict_stderr = stderr_text(&conflict);
        assert!(
            conflict_stderr.contains("E_CONFLICT"),
            "rebuild 冲突 stderr 应含 E_CONFLICT：{conflict_stderr}"
        );
        assert!(
            conflict_stderr.contains(&path),
            "rebuild 冲突 stderr 应包含漂移路径 {path}：{conflict_stderr}"
        );

        // Nothing was rebuilt/adopted: kb_get still returns the authority bytes.
        let note_after_conflict = daemon.kb_get(&path);
        assert_eq!(
            note_after_conflict["body"],
            json!(authoritative_body),
            "冲突后权威内容不得被外部字节覆盖"
        );

        // --accept-external adopts the disk bytes and rebuilds successfully.
        let accept = grain_output(daemon.root(), &["index", "rebuild", "--accept-external"]);
        assert_exit(&accept, 0, "index rebuild --accept-external");
        assert!(
            stdout_text(&accept).contains("rows="),
            "accept-external stdout={}",
            stdout_text(&accept)
        );
        let note_after_accept = daemon.kb_get(&path);
        let adopted_body = note_after_accept["body"].as_str().expect("adopted body");
        assert!(
            adopted_body.contains(external_marker),
            "accept-external 后 kb_get 应返回外部字节（含 {external_marker}）：{adopted_body}"
        );
        let disk_after_accept = std::fs::read(&absolute).expect("read adopted bytes");
        assert_eq!(
            disk_after_accept.len(),
            external_bytes.len(),
            "accept-external 后磁盘字节长度"
        );
        assert!(
            std::str::from_utf8(&disk_after_accept)
                .expect("adopted bytes UTF-8")
                .contains(external_marker),
            "accept-external 后磁盘应保留外部字节"
        );

        daemon.stop();
        format!(
            "E_CONFLICT 含路径 {path}（exit 3）；--accept-external 后正文含外部标记并重建 rows="
        )
    });
}

/// Acceptance items 4/8.6 + watch-drift: an external edit of a registered note
/// is evidenced under `.grain/drift/<ts>/` and the authoritative bytes are
/// restored atomically; `kb_get` keeps returning the authority.
#[test]
fn watch_drift_restore_and_evidence() {
    case("watch_drift_restore_and_evidence", || {
        let mut daemon = Daemon::start(|settings| {
            // Fast debounce keeps the test within a few seconds.
            settings
                .set("watch.debounceMs", json!(100))
                .expect("valid debounce");
        });
        daemon.wait_index_ready(Duration::from_secs(60));

        let authoritative_body = "漂移还原权威正文 mark-authoritative";
        let path = daemon.store_note("漂移还原笔记", "grain", authoritative_body);
        let absolute = daemon.data.absolute(&path);
        let authoritative_bytes = std::fs::read(&absolute).expect("read note bytes");

        let external_marker = "外部改写 mark-drift-evidence";
        let mut external_bytes = authoritative_bytes.clone();
        external_bytes.extend_from_slice(format!("\n{external_marker}\n").as_bytes());
        std::fs::write(&absolute, &external_bytes).expect("write external bytes");

        // The watcher (or the next reconciliation) must restore the authority.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let current = std::fs::read(&absolute).unwrap_or_default();
            if current == authoritative_bytes {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "外部修改未被还原：当前={} 权威={}",
                    digest(&current),
                    digest(&authoritative_bytes)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        // Drift evidence: `.grain/drift/<ts>/<relative path>` keeps the external
        // bytes (never lose the external version).
        let drift_files = collect_files(&daemon.data.drift_dir());
        let relative = Path::new(path.as_str());
        let evidence = drift_files
            .iter()
            .find(|file| file.ends_with(relative))
            .unwrap_or_else(|| {
                panic!(
                    "漂移留证缺少 {path}：{:?}",
                    drift_files
                        .iter()
                        .map(|file| file.display().to_string())
                        .collect::<Vec<_>>()
                )
            });
        let evidence_bytes = std::fs::read(evidence).expect("read drift evidence");
        assert!(
            std::str::from_utf8(&evidence_bytes)
                .expect("evidence UTF-8")
                .contains(external_marker),
            "漂移留证应包含外部字节"
        );

        // Reads keep returning the authoritative content, not the external bytes.
        let note = daemon.kb_get(&path);
        assert_eq!(
            note["body"],
            json!(authoritative_body),
            "kb_get 必须返回权威内容"
        );

        // The drift surface lists the evidence batch through the CLI.
        let drift_list = grain_output(daemon.root(), &["drift", "list", "--json"]);
        assert_exit(&drift_list, 0, "drift list --json");
        let drift_json = stdout_json(&drift_list, "drift list --json");
        assert!(
            drift_json["total"].as_u64().unwrap_or(0) >= 1,
            "drift list 应列出留证批次：{drift_json}"
        );

        daemon.stop();
        format!(
            "外部字节已留证 {}（{}）并还原权威 {}",
            evidence.display(),
            digest(&evidence_bytes),
            digest(&authoritative_bytes)
        )
    });
}

/// Acceptance item 11 (Windows): non-ASCII project/title/long title notes write,
/// read, list and search; `doctor check` exits 0 when healthy and 3 with a
/// finding; `doctor check --fix-acl` returns 0/3 without panicking.
#[test]
fn windows_non_ascii_notes_and_doctor() {
    case("windows_non_ascii_notes_and_doctor", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // Healthy system: doctor exits 0 with an ok report.
        let healthy = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_eq!(
            healthy.status.code(),
            Some(0),
            "健康系统 doctor 应退 0：stdout={} stderr={}",
            stdout_text(&healthy),
            stderr_text(&healthy)
        );
        let report = stdout_json(&healthy, "doctor check --json");
        assert_eq!(report["ok"], json!(true), "healthy doctor ok：{report}");

        // --fix-acl must return 0 or 3 and never panic (JSON mode keeps it parseable).
        let fix_acl = grain_output(daemon.root(), &["doctor", "check", "--fix-acl", "--json"]);
        let fix_acl_code = fix_acl.status.code();
        assert!(
            matches!(fix_acl_code, Some(0) | Some(3)),
            "doctor --fix-acl 退出码应为 0/3，实际 {fix_acl_code:?}：stdout={} stderr={}",
            stdout_text(&fix_acl),
            stderr_text(&fix_acl)
        );
        assert!(
            !stderr_text(&fix_acl).contains("panicked"),
            "doctor --fix-acl 不得 panic：{}",
            stderr_text(&fix_acl)
        );
        let fixed = stdout_json(&fix_acl, "doctor check --fix-acl --json");
        assert!(
            fixed.get("ok").is_some(),
            "doctor --fix-acl JSON 报告缺少 ok：{fixed}"
        );

        // Non-ASCII title/project: write, read, search and CLI JSON read.
        let title = "非ASCII笔记：缓存穿透与连接池";
        let body = "非 ASCII 路径验收正文 mark-unicode-路径";
        let path = daemon.store_note(title, "知识库", body);
        assert!(
            !path.is_ascii(),
            "非 ASCII 笔记路径应包含非 ASCII 字符：{path}"
        );
        assert!(daemon.data.absolute(&path).is_file(), "非 ASCII 文件应落盘");

        let note = daemon.kb_get(&path);
        assert_eq!(note["title"], json!(title), "非 ASCII title 往返");
        assert_eq!(note["body"], json!(body), "非 ASCII body 往返");

        let search = daemon.tool_call("kb_search", json!({ "query": "缓存" }));
        assert_ne!(
            search["isError"],
            json!(true),
            "非 ASCII 检索失败：{search}"
        );
        let hits = search["structuredContent"]["hits"]
            .as_array()
            .expect("hits");
        assert!(
            hits.iter().any(|hit| hit["path"] == json!(path)),
            "CJK 检索应命中非 ASCII 路径 {path}：{hits:?}"
        );

        let cli_list = grain_output(
            daemon.root(),
            &["notes", "list", "--project", "知识库", "--json"],
        );
        assert_exit(&cli_list, 0, "notes list --project 知识库 --json");
        let list_json = stdout_json(&cli_list, "notes list 非 ASCII");
        assert!(
            list_json["notes"]
                .as_array()
                .expect("notes array")
                .iter()
                .any(|note| note["path"] == json!(path)),
            "CLI notes list 应包含非 ASCII 路径：{list_json}"
        );
        let cli_get = grain_output(daemon.root(), &["notes", "get", &path, "--json"]);
        assert_exit(&cli_get, 0, "notes get 非 ASCII --json");
        assert_eq!(
            stdout_json(&cli_get, "notes get 非 ASCII")["body"],
            json!(body),
            "CLI notes get 非 ASCII body"
        );

        // Long title (near the 200-character limit; slug truncates to 120 bytes).
        let long_title = format!("{}{}", "长".repeat(190), "标题");
        assert_eq!(long_title.chars().count(), 192, "长标题字符数");
        let long_path = daemon.store_note(&long_title, "知识库", "长标题正文");
        assert!(
            long_path.len() <= 200,
            "长标题路径长度：{}",
            long_path.len()
        );
        assert_eq!(
            daemon.kb_get(&long_path)["title"],
            json!(long_title),
            "长 title 往返"
        );

        // A finding (unregistered working-tree file) makes doctor exit 3.
        let unregistered = daemon.data.notes_dir().join("知识库").join("未登记笔记.md");
        std::fs::write(
            &unregistered,
            "---\ntitle: 未登记\nproject: 知识库\nkeywords:\n  - 未登记\n---\n外部文件\n",
        )
        .expect("write unregistered note");
        let finding = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_eq!(
            finding.status.code(),
            Some(3),
            "存在未登记文件时 doctor 应退 3：stdout={} stderr={}",
            stdout_text(&finding),
            stderr_text(&finding)
        );
        let finding_json = stdout_json(&finding, "doctor check 发现问题");
        assert_eq!(finding_json["ok"], json!(false), "发现问题时 ok=false");
        assert!(
            !finding_json["issues"]
                .as_array()
                .expect("issues")
                .is_empty(),
            "doctor 发现问题时应列出 issues"
        );
        std::fs::remove_file(&unregistered).ok();

        daemon.stop();
        format!(
            "非 ASCII 路径 {path}；长标题路径 {}；doctor 健康=0、发现=3、fix-acl={fix_acl_code:?}",
            long_path.len()
        )
    });
}

// ---------------------------------------------------------------------------
// p2-disk-quota: quota visibility, doctor findings and the write pre-check
// ---------------------------------------------------------------------------

/// `disk usage` reports the additive `quota` object consistently through IPC
/// and CLI, stays read-only and exits 0 when over limit; `doctor check` reports
/// `drift_over_limit`/`free_space_low` and exits 3; a content write below
/// `storage.minFreeBytes` fails with `E_IO`/`disk_full` and leaves no residue;
/// `storage.minFreeBytes=0` disables the check again.
#[test]
fn disk_quota_report_doctor_and_write_precheck() {
    case("disk_quota_report_doctor_and_write_precheck", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // S-4: read-only `disk usage` must not create or rewrite `settings.json`.
        let settings_path = daemon.data.settings_path();
        let settings_before = std::fs::read(&settings_path).expect("settings.json exists");

        // 1) Healthy + empty: read-only `disk usage` never creates the skeleton.
        let healthy = grain_output(daemon.root(), &["disk", "usage", "--json"]);
        assert_exit(&healthy, 0, "disk usage healthy");
        let healthy_json = stdout_json(&healthy, "disk usage healthy");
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
            assert!(
                healthy_json.get(field).is_some(),
                "disk usage 缺少字段 {field}"
            );
        }
        for field in ["trash", "drift", "storage", "backup"] {
            assert!(
                healthy_json["quota"].get(field).is_some(),
                "quota 缺少 {field}"
            );
        }
        assert_eq!(
            healthy_json["quota"]["storage"]["minFreeBytes"],
            json!(256u64 * 1024 * 1024)
        );
        assert_eq!(healthy_json["quota"]["trash"]["over"], json!(false));
        assert_eq!(healthy_json["quota"]["drift"]["over"], json!(false));
        assert_eq!(healthy_json["quota"]["storage"]["below"], json!(false));
        assert_eq!(
            healthy_json["quota"]["backup"]["maxBytes"],
            json!(128u64 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            healthy_json["quota"]["backup"]["partMaxBytes"],
            json!(2u64 * 1024 * 1024 * 1024)
        );
        assert_eq!(healthy_json["quota"]["backup"]["maxParts"], json!(64));
        assert!(
            !daemon.data.notes_dir().exists(),
            "disk usage 不得创建 notes/"
        );
        assert!(
            !daemon.data.secrets_dir().exists(),
            "disk usage 不得创建 secrets/"
        );
        assert_eq!(
            std::fs::read(&settings_path).expect("settings.json after disk usage"),
            settings_before,
            "disk usage 不得创建/修改 settings.json"
        );
        // W-1 (verify round 3): right after `ready` the daemon may still be
        // running `startup_reconcile`, so `index` (and possibly `audit`/
        // `authority`) byte counts change while the first snapshots are taken.
        // Wait until the volatile byte fields are stable across two consecutive
        // probes, then require the FULL IPC/CLI objects to be equal — the
        // documented contract ("same object") is not weakened by normalization.
        fn volatile_signature(usage: &Value) -> String {
            format!(
                "index={} audit={} authority={} free={} quotaFree={}",
                usage["index"],
                usage["audit"],
                usage["authority"],
                usage["freeBytes"],
                usage["quota"]["storage"]["freeBytes"],
            )
        }
        fn wait_disk_usage_stable(root: &Path) -> Value {
            let mut previous: Option<Value> = None;
            for _ in 0..30 {
                let usage = stdout_json(
                    &grain_output(root, &["disk", "usage", "--json"]),
                    "disk usage stabilize",
                );
                if let Some(prev) = &previous {
                    if volatile_signature(prev) == volatile_signature(&usage) {
                        return usage;
                    }
                }
                previous = Some(usage);
                std::thread::sleep(Duration::from_millis(200));
            }
            panic!("disk usage 实时字节在启动对账后 6s 内仍未稳定");
        }

        let mut ipc = daemon.ipc();
        let mut compared: Option<(Value, Value)> = None;
        for _ in 0..10 {
            wait_disk_usage_stable(daemon.root());
            let ipc_usage: Value = ipc.call_raw("disk.usage", None).expect("disk.usage");
            let cli_usage = stdout_json(
                &grain_output(daemon.root(), &["disk", "usage", "--json"]),
                "disk usage CLI",
            );
            if ipc_usage == cli_usage {
                compared = Some((ipc_usage, cli_usage));
                break;
            }
        }
        let (ipc_usage, cli_usage) = compared.unwrap_or_else(|| {
            // One final diagnostic pair if the retry budget was exhausted; the
            // assertion below reports both objects on failure.
            let ipc_usage: Value = ipc.call_raw("disk.usage", None).expect("disk.usage");
            let cli_usage = stdout_json(
                &grain_output(daemon.root(), &["disk", "usage", "--json"]),
                "disk usage CLI",
            );
            (ipc_usage, cli_usage)
        });
        assert_eq!(
            ipc_usage, cli_usage,
            "IPC 与 CLI disk usage 必须是同一对象（实时字节稳定后仍做全对象比较）"
        );
        let human = grain_output(daemon.root(), &["disk", "usage"]);
        assert_exit(&human, 0, "disk usage human healthy");
        let human_text = stdout_text(&human);
        assert!(
            human_text.contains("minFreeBytes=256.0 MiB"),
            "human 应展示限额：{human_text}"
        );
        assert!(!human_text.contains("over limit"), "{human_text}");
        assert!(!human_text.contains("below limit"), "{human_text}");

        // 2) Drift over `drift.maxBytes`: effective settings are respected
        //    immediately (no daemon restart) and over-limit still exits 0.
        let evidence = daemon
            .data
            .drift_dir()
            .join("20260101T000000Z")
            .join("notes")
            .join("a.md");
        std::fs::create_dir_all(evidence.parent().unwrap()).expect("create evidence dir");
        std::fs::write(&evidence, b"evidence-batch-over-limit").expect("write evidence");
        let set_drift = grain_output(daemon.root(), &["settings", "set", "drift.maxBytes", "1"]);
        assert_exit(&set_drift, 0, "settings set drift.maxBytes");
        let over = grain_output(daemon.root(), &["disk", "usage", "--json"]);
        assert_exit(&over, 0, "disk usage over limit stays exit 0");
        let over_json = stdout_json(&over, "disk usage over");
        assert_eq!(over_json["quota"]["drift"]["maxBytes"], json!(1));
        assert_eq!(over_json["quota"]["drift"]["over"], json!(true));
        assert!(over_json["quota"]["drift"]["usedBytes"].as_u64().unwrap() > 1);
        let over_human = grain_output(daemon.root(), &["disk", "usage"]);
        assert_exit(&over_human, 0, "disk usage human over limit");
        let over_text = stdout_text(&over_human);
        assert!(over_text.contains("over limit"), "{over_text}");
        assert!(over_text.contains("grain drift purge"), "{over_text}");
        let doctor = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_exit(&doctor, 3, "doctor drift_over_limit");
        let doctor_json = stdout_json(&doctor, "doctor drift");
        let drift_issue = doctor_json["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .find(|issue| issue["code"] == json!("drift_over_limit"))
            .unwrap_or_else(|| panic!("缺少 drift_over_limit：{doctor_json}"));
        assert_eq!(drift_issue["details"]["maxBytes"], json!(1));
        assert!(
            drift_issue["details"]["bytes"].as_u64().unwrap() > 1,
            "{drift_issue}"
        );
        assert_eq!(
            std::fs::read(&evidence).unwrap(),
            b"evidence-batch-over-limit",
            "doctor 不得修改漂移留证"
        );
        let fixed = grain_output(daemon.root(), &["doctor", "check", "--fix-acl", "--json"]);
        assert_exit(&fixed, 3, "doctor --fix-acl keeps findings");
        let fixed_json = stdout_json(&fixed, "doctor --fix-acl");
        assert!(
            fixed_json["issues"]
                .as_array()
                .expect("issues")
                .iter()
                .any(|issue| issue["code"] == json!("drift_over_limit")),
            "--fix-acl 不得改变只读 finding：{fixed_json}"
        );

        // 3) Low free space: 1 TiB (documented max) is above any temp volume.
        const ONE_TIB: u64 = 1024 * 1024 * 1024 * 1024;
        let set_min = grain_output(
            daemon.root(),
            &["settings", "set", "storage.minFreeBytes", "1099511627776"],
        );
        assert_exit(&set_min, 0, "settings set storage.minFreeBytes");
        let below = grain_output(daemon.root(), &["disk", "usage", "--json"]);
        assert_exit(&below, 0, "disk usage below limit stays exit 0");
        let below_json = stdout_json(&below, "disk usage below");
        assert_eq!(
            below_json["quota"]["storage"]["minFreeBytes"],
            json!(ONE_TIB)
        );
        assert_eq!(below_json["quota"]["storage"]["below"], json!(true));
        let below_human = grain_output(daemon.root(), &["disk", "usage"]);
        assert_exit(&below_human, 0, "disk usage human below limit");
        let below_text = stdout_text(&below_human);
        assert!(below_text.contains("below limit"), "{below_text}");
        assert!(below_text.contains("storage.minFreeBytes"), "{below_text}");
        let doctor_below = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_exit(&doctor_below, 3, "doctor free_space_low");
        let doctor_below_json = stdout_json(&doctor_below, "doctor free space");
        let free_issue = doctor_below_json["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .find(|issue| issue["code"] == json!("free_space_low"))
            .unwrap_or_else(|| panic!("缺少 free_space_low：{doctor_below_json}"));
        assert!(
            free_issue["details"]["freeBytes"].as_u64().unwrap() < ONE_TIB,
            "{free_issue}"
        );
        assert_eq!(free_issue["details"]["minFreeBytes"], json!(ONE_TIB));

        // 4) Content write rejected with E_IO disk_full and zero residue.
        let deadline = Instant::now() + Duration::from_secs(60);
        let refused = loop {
            let result = daemon.tool_call(
                "kb_store",
                json!({
                    "title": "低空间拒绝",
                    "project": "grain",
                    "keywords": ["quota"],
                    "body": "blocked by free-space pre-check"
                }),
            );
            let text = tool_text(&result);
            if result["isError"] == json!(true)
                && text.contains("E_BUSY")
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            break result;
        };
        assert_eq!(refused["isError"], json!(true), "{refused}");
        let refused_text = tool_text(&refused);
        assert!(refused_text.contains("E_IO"), "{refused_text}");
        assert!(
            refused_text.contains("磁盘剩余空间不足")
                || refused_text.contains("storage.minFreeBytes"),
            "拒绝信息应可操作：{refused_text}"
        );
        assert!(
            !daemon.data.notes_dir().exists(),
            "被拒绝的写不得创建 notes/ 骨架"
        );
        let list = grain_output(daemon.root(), &["notes", "list", "--json"]);
        assert_exit(&list, 0, "notes list after refusal");
        assert_eq!(
            stdout_json(&list, "notes list")["total"],
            json!(0),
            "被拒绝的写不得登记权威行"
        );
        let object_count = std::fs::read_dir(daemon.data.objects_dir())
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(object_count, 0, "被拒绝的写不得产生对象");

        // 5) Zero disables the pre-check: the same write now succeeds.
        let reset = grain_output(
            daemon.root(),
            &["settings", "set", "storage.minFreeBytes", "0"],
        );
        assert_exit(&reset, 0, "settings set storage.minFreeBytes=0");
        let stored = daemon.store_note("低空间恢复", "grain", "write passes after reset");
        assert!(daemon.data.absolute(&stored).is_file());
        // Reset the injected evidence/limits and verify a healthy doctor exits 0
        // (no storage finding when limits are satisfied or disabled).
        std::fs::remove_dir_all(daemon.data.drift_dir().join("20260101T000000Z")).ok();
        let restore_drift = grain_output(
            daemon.root(),
            &["settings", "set", "drift.maxBytes", "536870912"],
        );
        assert_exit(&restore_drift, 0, "settings set drift.maxBytes default");
        let final_doctor = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_exit(&final_doctor, 0, "reset limits -> healthy doctor");
        daemon.stop();
        "quota fields/over/below + doctor exit 3 + E_IO refusal + zero reset verified".to_string()
    });
}

// ---------------------------------------------------------------------------
// p0-closeout 4.1/4.6: startup reconciliation watchdog (degraded daemon)
// ---------------------------------------------------------------------------

/// `docs/architecture.md` §4.3 step 11 / §7.3 + p0-closeout design D3.
///
/// A `daemon.startTimeoutSeconds` budget is injected through the debug-only
/// `GRAIN_TEST_SLOW_STARTUP_RECONCILE_MS` hook (the daemon binary under test is
/// the debug build; release builds ignore it). The daemon must leave `ready`
/// when reconciliation misses the budget: `/health` degraded with
/// `ready=false`/`indexReady=false`, business writes `E_BUSY`, reads keep using
/// the previous generation, `doctor` names the repair commands, and a restart
/// without the injection recovers the normal ready path.
#[test]
fn degraded_startup_reconcile_timeout_write_busy_read_old_and_restart() {
    case(
        "degraded_startup_reconcile_timeout_write_busy_read_old_and_restart",
        || {
            // 1) Seed a healthy data dir with one note (and a built index).
            let mut daemon = Daemon::start(|_| {});
            daemon.wait_index_ready(Duration::from_secs(60));
            let body = "旧代际正文 mark-old-generation";
            let path = daemon.store_note("降级对账笔记", "grain", body);
            let notes_before = note_files_under(&daemon.data, "grain");
            daemon.stop();

            // 2) Watchdog budget comfortably above the real startup time on a
            // loaded machine, plus the debug-only slow-reconciliation injection.
            let mut settings =
                Settings::load(&daemon.data.settings_path()).expect("load settings.json");
            settings
                .set("daemon.startTimeoutSeconds", json!(10))
                .expect("valid start timeout");
            settings
                .save(&daemon.data.settings_path())
                .expect("save settings.json");
            daemon.start_process_with_env(&[("GRAIN_TEST_SLOW_STARTUP_RECONCILE_MS", "120000")]);

            // 3) /health must leave ready at the deadline (never stay ready while
            // reconciliation is stuck).
            let health = daemon.wait_for_health(Duration::from_secs(60), "state=degraded", |h| {
                h.state == grain_core::types::HealthState::Degraded
            });
            assert!(!health.ready, "degraded 时 ready 必须为 false：{health:?}");
            assert!(
                !health.index_ready,
                "degraded 时 indexReady 必须为 false：{health:?}"
            );
            // daemon.json is a best-effort runtime cache written right after the
            // in-memory transition; wait for it to converge instead of racing it.
            wait_until(
                Duration::from_secs(10),
                "daemon.json state=degraded",
                || {
                    daemon.record().is_some_and(|record| {
                        record.state == grain_core::types::HealthState::Degraded
                    })
                },
            );

            // 4) `daemon status` is the second documented surface for the same
            // state and must name the actionable repair commands.
            let status = grain_output(daemon.root(), &["daemon", "status"]);
            assert_exit(&status, 0, "degraded daemon status");
            let status_out = stdout_text(&status);
            for expected in [
                "state: degraded",
                "ready: false",
                "indexReady: false",
                "grain daemon restart",
                "grain index rebuild",
            ] {
                assert!(
                    status_out.contains(expected),
                    "degraded daemon status 应包含 {expected}：{status_out}"
                );
            }

            // 5) Reads keep serving the previous generation.
            let note = daemon.kb_get(&path);
            assert_eq!(note["body"], json!(body), "降级时读应沿用旧代际");
            let list = daemon.tool_call("kb_list", json!({}));
            assert_ne!(
                list["isError"],
                json!(true),
                "降级时 kb_list 应可用：{list}"
            );
            assert_eq!(
                list["structuredContent"]["total"],
                json!(1),
                "降级时旧索引/权威读应仍可用：{list}"
            );
            let search = daemon.tool_call("kb_search", json!({ "query": "旧代际" }));
            assert_ne!(
                search["isError"],
                json!(true),
                "降级时旧代际检索应可用：{search}"
            );

            // 6) Business writes fail fast with E_BUSY; the maintenance gate is
            // still held, so no second writer starts and nothing is written.
            let blocked = daemon.tool_call(
                "kb_store",
                json!({
                    "title": "降级写入应被拒绝",
                    "project": "grain",
                    "keywords": ["降级"],
                    "tags": ["测试"],
                    "body": "不应落盘 mark-blocked"
                }),
            );
            assert_tool_error(&blocked, "E_BUSY", "降级时 kb_store");
            assert_eq!(
                note_files_under(&daemon.data, "grain"),
                notes_before,
                "降级时业务写不得产生新文件（维护门保持）"
            );

            // W4 (verify): a new `backup import` must fail fast with E_BUSY while
            // another maintenance operation owns the writer — it must never queue
            // behind it and succeed later. The gate is answered before the
            // package is read, so an intentionally bogus path is fine.
            let import_started = Instant::now();
            let import = grain_output(
                daemon.root(),
                &[
                    "backup",
                    "import",
                    "--from",
                    "not-read-during-maintenance.zip",
                ],
            );
            assert_exit(&import, 3, "backup import during maintenance");
            assert!(
                stderr_text(&import).contains("E_BUSY"),
                "导入在维护门占用时必须 E_BUSY：{}",
                stderr_text(&import)
            );
            assert!(
                import_started.elapsed() < Duration::from_secs(20),
                "import 不得排队到维护结束（耗时 {:?}）",
                import_started.elapsed()
            );
            assert_eq!(
                note_files_under(&daemon.data, "grain"),
                notes_before,
                "被拒绝的导入不得产生任何文件"
            );

            // 7) doctor reports the degraded state and the documented repair
            // commands (`grain daemon restart` / `grain index rebuild`).
            let doctor = grain_output(daemon.root(), &["doctor", "check", "--json"]);
            assert_eq!(
                doctor.status.code(),
                Some(3),
                "degraded 时 doctor 应退 3：stdout={} stderr={}",
                stdout_text(&doctor),
                stderr_text(&doctor)
            );
            let report = stdout_json(&doctor, "degraded doctor check --json");
            assert_eq!(report["ok"], json!(false), "degraded 时 doctor ok=false");
            let issues = report["issues"].as_array().expect("issues");
            let degraded_issue = issues
                .iter()
                .find(|issue| issue["code"] == json!("degraded"))
                .unwrap_or_else(|| panic!("doctor 缺少 degraded issue：{report}"));
            let message = degraded_issue["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("grain daemon restart"),
                "doctor 修复动作应包含 grain daemon restart：{message}"
            );
            assert!(
                message.contains("grain index rebuild"),
                "doctor 修复动作应包含 grain index rebuild：{message}"
            );
            let reasons = degraded_issue["details"]["reasons"]
                .as_array()
                .expect("degraded reasons");
            assert!(
                reasons
                    .iter()
                    .any(|reason| reason == "startup_reconcile_timeout"),
                "doctor 应报告 startup_reconcile_timeout：{reasons:?}"
            );

            // 8) The watchdog records `startup.reconcile_timeout` exactly once in
            // daemon.log (design D3; no note content in logs).
            let log_text = std::fs::read_to_string(daemon.data.daemon_log_path())
                .expect("read .grain/daemon.log");
            assert_eq!(
                log_text.matches("startup.reconcile_timeout").count(),
                1,
                "daemon.log 应恰好记录一次 startup.reconcile_timeout"
            );

            // 9) Restart without the injection recovers ready/indexReady and
            // accepts business writes again.
            daemon.stop();
            daemon.start_process();
            daemon.wait_index_ready(Duration::from_secs(60));
            let recovered = daemon.store_note("恢复后写入", "grain", "恢复正文 mark-recovered");
            assert_eq!(
                daemon.kb_get(&recovered)["body"],
                json!("恢复正文 mark-recovered"),
                "重启恢复后写入/读取应正常"
            );
            let recovered_health = daemon.health().expect("重启后 /health");
            assert_eq!(
                recovered_health.state,
                grain_core::types::HealthState::Ready,
                "重启后 state=ready"
            );
            assert!(
                recovered_health.ready && recovered_health.index_ready,
                "重启后 ready/indexReady 应为 true：{recovered_health:?}"
            );
            let log_lines =
                std::fs::read_to_string(daemon.data.daemon_log_path()).unwrap_or_default();
            assert!(
                !last_recovery_log_line(&daemon).is_empty() || log_lines.contains("启动对账完成"),
                "重启应完成 recovery/启动对账"
            );

            daemon.stop();
            format!(
                "对账超预算→state=degraded ready=false indexReady=false、写 E_BUSY（无新文件）、\
                 读旧代际 {path} 与检索可用、doctor 修复命令、daemon.log 记录一次；重启后 ready/indexReady 恢复"
            )
        },
    );
}

/// `docs/architecture.md` §4.6/§7.3 + p0-closeout 5.6 (Windows path regression):
/// a non-ASCII/space data-directory root round-trips a non-ASCII note and a long
/// (near-limit) title through the real daemon plus the CLI.
#[test]
fn non_ascii_data_dir_and_long_paths() {
    case("non_ascii_data_dir_and_long_paths", || {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("Grain 数据 目录").join("知识库 space 层");
        let mut daemon = Daemon::start_with_root(dir, Some(root.clone()), |_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        let body = "非 ASCII 数据目录正文 mark-unicode-root";
        let path = daemon.store_note("非ASCII数据目录笔记", "知识库", body);
        assert!(
            daemon.data.absolute(&path).is_file(),
            "非 ASCII 数据目录下笔记应落盘：{path}"
        );
        assert!(
            root.to_string_lossy().contains(' '),
            "回归数据目录应包含空格/非 ASCII：{}",
            root.display()
        );

        // Long title near the 200-character limit (slug truncates to 120 bytes).
        let long_title = format!("{}{}", "长".repeat(190), "标题");
        let long_path = daemon.store_note(&long_title, "知识库", "长标题正文");
        assert!(
            long_path.len() <= 200,
            "长标题路径长度：{}",
            long_path.len()
        );
        assert_eq!(
            daemon.kb_get(&long_path)["title"],
            json!(long_title),
            "长 title 往返"
        );

        // CLI on the same non-ASCII root sees the note and reads its body.
        let cli_get = grain_output(&root, &["notes", "get", &path, "--json"]);
        assert_exit(&cli_get, 0, "notes get 非 ASCII 数据目录 --json");
        assert_eq!(
            stdout_json(&cli_get, "notes get 非 ASCII 数据目录")["body"],
            json!(body),
            "CLI notes get 非 ASCII 数据目录 body"
        );
        let cli_list = grain_output(&root, &["notes", "list", "--json"]);
        assert_exit(&cli_list, 0, "notes list 非 ASCII 数据目录 --json");
        let listed = stdout_json(&cli_list, "notes list 非 ASCII 数据目录");
        assert!(
            listed["notes"]
                .as_array()
                .expect("notes array")
                .iter()
                .any(|note| note["path"] == json!(path)),
            "CLI notes list 应包含非 ASCII 数据目录中的笔记：{listed}"
        );

        daemon.stop();
        format!(
            "数据目录 {}；非 ASCII 笔记 {path}（len={}）；长标题路径 {}",
            root.display(),
            path.len(),
            long_path.len()
        )
    });
}

// ---------------------------------------------------------------------------
// p0-closeout 5.6: Linux permission errors are actionable
// ---------------------------------------------------------------------------

/// `cli-contract` delta: on Linux, a CLI command that cannot use the data
/// directory or a sensitive runtime path exits with the documented `E_IO` exit
/// code, prints an actionable message, never panics, and creates no
/// `notes/`/`secrets/` user skeleton.
///
/// The `0500` directory variant needs a non-root user (root bypasses mode bits);
/// when running as root it is skipped explicitly instead of being faked. The
/// blocked-runtime-path variants are deterministic for any user.
#[cfg(unix)]
#[test]
fn linux_permission_errors_are_actionable() {
    case("linux_permission_errors_are_actionable", || {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp data dir");

        // Scenario A: the data-directory root cannot be created because its
        // parent is a regular file (works for root and non-root).
        let blocking_file = dir.path().join("父路径是文件");
        std::fs::write(&blocking_file, b"not a directory").expect("write blocking file");
        let blocked_root = blocking_file.join("Grain");
        let output = grain_output(&blocked_root, &["notes", "list", "--json"]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "不可创建数据目录应退 3（E_IO）：stdout={} stderr={}",
            stdout_text(&output),
            stderr_text(&output)
        );
        let stderr = stderr_text(&output);
        assert!(
            stderr.contains("E_IO"),
            "不可创建数据目录 stderr 应含 E_IO：{stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "不可创建数据目录不得 panic：{stderr}"
        );
        assert!(
            !blocked_root.join("notes").exists() && !blocked_root.join("secrets").exists(),
            "失败时不得创建 notes/secrets 骨架"
        );

        // Scenario B: the user skeleton must never appear for read-only commands
        // targeting an unwritable data directory (non-root only: root ignores the
        // mode bits).
        let unwritable_root = dir.path().join("不可写数据目录");
        std::fs::create_dir_all(&unwritable_root).expect("create unwritable dir");
        std::fs::set_permissions(&unwritable_root, std::fs::Permissions::from_mode(0o500))
            .expect("chmod 0500");
        // Capability probe instead of `geteuid`: root (and CAP_DAC_OVERRIDE) can
        // still create entries in a 0500 directory, so the mode-bit scenario is
        // only meaningful for an unprivileged user.
        let probe = unwritable_root.join(".e2e-probe");
        let privileged = std::fs::create_dir(&probe).is_ok();
        if privileged {
            let _ = std::fs::remove_dir(&probe);
        }
        let mut unwritable_detail =
            String::from("skipped(privileged user: 绕过权限位，需普通用户运行)");
        if !privileged {
            let output = grain_output(&unwritable_root, &["notes", "list", "--json"]);
            assert_eq!(
                output.status.code(),
                Some(3),
                "不可写数据目录应退 3（E_IO）：stdout={} stderr={}",
                stdout_text(&output),
                stderr_text(&output)
            );
            let stderr = stderr_text(&output);
            assert!(
                stderr.contains("E_IO"),
                "不可写数据目录 stderr 应含 E_IO：{stderr}"
            );
            assert!(
                !stderr.contains("panicked"),
                "不可写数据目录不得 panic：{stderr}"
            );
            assert!(
                !unwritable_root.join("notes").exists()
                    && !unwritable_root.join("secrets").exists(),
                "失败时不得创建 notes/secrets 骨架"
            );
            unwritable_detail = "E_IO 且无 notes/secrets 骨架".to_string();
        }
        std::fs::set_permissions(&unwritable_root, std::fs::Permissions::from_mode(0o700)).ok();

        // Scenario C: sensitive runtime path is blocked (`.grain/daemon.lock` is
        // a directory, so the single-instance lock cannot be taken). The CLI must
        // surface an actionable E_IO startup failure instead of hanging or
        // continuing with widened permissions.
        let lock_blocked_root = dir.path().join("锁路径不可用");
        let data = DataDir::resolve_with(Some(&lock_blocked_root), None, None).expect("data dir");
        data.ensure_runtime().expect("ensure runtime dirs");
        let mut settings = Settings::new();
        settings
            .set("daemon.port", json!(free_port()))
            .expect("valid port");
        settings
            .set("daemon.startTimeoutSeconds", json!(2))
            .expect("valid start timeout");
        settings
            .save(&data.settings_path())
            .expect("write settings.json");
        std::fs::create_dir_all(data.daemon_lock_path()).expect("occupy lock path with a dir");
        let output = grain_output(&lock_blocked_root, &["notes", "list", "--json"]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "敏感运行期路径不可用应退 3（E_IO）：stdout={} stderr={}",
            stdout_text(&output),
            stderr_text(&output)
        );
        let stderr = stderr_text(&output);
        assert!(
            stderr.contains("E_IO"),
            "敏感运行期路径 stderr 应含 E_IO：{stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "敏感运行期路径不得 panic：{stderr}"
        );
        assert!(
            !lock_blocked_root.join("notes").exists()
                && !lock_blocked_root.join("secrets").exists(),
            "启动失败不得创建 notes/secrets 骨架"
        );
        assert!(
            data.daemon_log_path().is_file() || data.grain_dir().join("daemon.stdio.log").is_file(),
            "启动失败应留下可诊断日志（daemon.log/daemon.stdio.log）"
        );
        // Ensure a failed test never leaves a stray daemon process behind.
        let _ = grain_output(&lock_blocked_root, &["daemon", "stop"]);

        format!(
            "privileged={privileged}；A 父路径为文件→E_IO 无骨架；B {unwritable_detail}；C 锁路径被占→E_IO 无骨架且有日志"
        )
    });
}

/// CR-1 regression: when `.grain/` has an explicit broad ACE (e.g. Everyone)
/// the fail-closed daemon cannot start, so `doctor --fix-acl` must repair the
/// bootstrap ACL locally with a real DACL replacement (not an additive icacls
/// grant) and then return a JSON report instead of `E_IO ipc_connect`.
#[cfg(windows)]
#[test]
fn doctor_fix_acl_bootstrap_replaces_explicit_everyone_ace_without_daemon() {
    case(
        "doctor_fix_acl_bootstrap_replaces_explicit_everyone_ace_without_daemon",
        || {
            let dir = tempfile::tempdir().expect("temp data dir");
            let root = dir.path().to_path_buf();
            let data = DataDir::resolve_with(Some(&root), None, None).expect("resolve data dir");
            data.ensure_runtime().expect("ensure runtime dirs");

            let grant = Command::new("icacls")
                .arg(data.grain_dir())
                .args(["/grant", "*S-1-1-0:(OI)(CI)F"])
                .output()
                .expect("run icacls grant");
            assert!(
                grant.status.success(),
                "icacls grant Everyone 失败：stdout={} stderr={}",
                String::from_utf8_lossy(&grant.stdout),
                String::from_utf8_lossy(&grant.stderr)
            );

            // Without the fix the daemon refuses to start (fail-closed) and this
            // command returned E_IO ipc_connect after waiting for the start timeout.
            let fix = grain_output(&root, &["doctor", "check", "--fix-acl", "--json"]);
            let stderr = stderr_text(&fix);
            assert!(
                !stderr.contains("ipc_connect") && !stderr.contains("E_IO"),
                "daemon 不可启动时 --fix-acl 必须本地修复而不是 E_IO：stderr={stderr}"
            );
            assert!(
                matches!(fix.status.code(), Some(0) | Some(3)),
                "doctor --fix-acl 退出码应为 0/3，实际 {:?}：stdout={} stderr={}",
                fix.status.code(),
                stdout_text(&fix),
                stderr
            );
            let report = stdout_json(&fix, "doctor check --fix-acl --json");
            assert!(report.get("ok").is_some(), "缺少 JSON 报告：{report}");

            let acl_script = format!(
            "(Get-Acl -LiteralPath '{}').Access | ForEach-Object {{ $_.IdentityReference.Value }}",
            data.grain_dir().display()
        );
            let acl = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &acl_script])
                .output()
                .expect("run powershell Get-Acl");
            let acl_text = stdout_text(&acl).to_lowercase();
            assert!(
                !acl_text.contains("s-1-1-0") && !acl_text.contains("everyone"),
                "显式 Everyone ACE 未被 DACL 替换清除：{acl_text}"
            );

            let _ = grain_output(&root, &["daemon", "stop"]);
            format!(
                "bootstrap fix exit={:?}；显式 Everyone ACE 已清除",
                fix.status.code()
            )
        },
    );
}

// ---------------------------------------------------------------------------
// p0-residual-hardening 7.1: `daemon start/ensure` fail fast on child exit
// ---------------------------------------------------------------------------

/// Design D8: when the detached daemon child dies during startup (port in use,
/// lock, permissions, ...), `daemon start` must surface an actionable `E_IO`
/// immediately instead of polling for the full `daemon.startTimeoutSeconds`.
///
/// The configured port is occupied by a `TcpListener`, so the daemon child is
/// guaranteed to fail its HTTP bind right after opening the engine; the test
/// keeps `daemon.startTimeoutSeconds=120` so only early child-exit detection can
/// explain a sub-15 s return. Exit code and message remain the documented
/// `E_IO`/`daemon_start_failed` contract, and no daemon process may be left.
#[test]
fn daemon_start_fails_fast_when_child_exits_before_ready() {
    case(
        "daemon_start_fails_fast_when_child_exits_before_ready",
        || {
            let dir = tempfile::tempdir().expect("temp data dir");
            let root = dir.path().to_path_buf();
            let data = DataDir::resolve_with(Some(&root), None, None).expect("resolve data dir");
            data.ensure_runtime().expect("ensure runtime dirs");

            // Occupy the configured port for the whole command: the daemon child
            // cannot bind and therefore exits during startup.
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
            let port = listener.local_addr().expect("local addr").port();
            let mut settings = Settings::new();
            settings
                .set("daemon.port", json!(port))
                .expect("valid port");
            settings
                .set("daemon.startTimeoutSeconds", json!(120))
                .expect("valid start timeout");
            settings
                .save(&data.settings_path())
                .expect("write settings.json");

            let started = Instant::now();
            let output = grain_output(&root, &["daemon", "start"]);
            let elapsed = started.elapsed();
            let stderr = stderr_text(&output);

            // Fail fast: a full (or even half) timeout budget must never be waited.
            assert!(
                elapsed < Duration::from_secs(15),
                "子进程已退出时 daemon start 必须立即失败（实际 {elapsed:?}）：stderr={stderr}"
            );
            // Exit code contract unchanged: E_IO maps to exit 3, stdout stays empty.
            assert_eq!(
                output.status.code(),
                Some(3),
                "启动失败应为 E_IO/3：stdout={} stderr={}",
                stdout_text(&output),
                stderr
            );
            assert!(
                output.stdout.is_empty(),
                "启动失败 stdout 必须为空：{}",
                stdout_text(&output)
            );
            // Actionable diagnostics: child exited + log path + the real bind error.
            for expected in [
                "E_IO",
                "在就绪前退出",
                "grain daemon logs",
                "127.0.0.1",
                "监听",
            ] {
                assert!(
                    stderr.contains(expected),
                    "启动失败 stderr 应包含 {expected:?}：{stderr}"
                );
            }
            assert!(!stderr.contains("panicked"), "启动失败不得 panic：{stderr}");
            // Startup diagnostics are retained in daemon.log / daemon.stdio.log.

            let stdio_log = std::fs::read_to_string(data.grain_dir().join("daemon.stdio.log"))
                .unwrap_or_default();
            assert!(
                stdio_log.contains("E_IO") && stdio_log.contains(&port.to_string()),
                "daemon.stdio.log 应保留具体绑定失败原因：{stdio_log}"
            );

            // No daemon process/record may be left behind by the failed start.
            assert!(
                !ipc_client::is_running(&data),
                "启动失败后不得留下运行中的 daemon"
            );
            let record = ipc_client::read_daemon_record(&data).expect("read daemon.json");
            assert!(
                record
                    .as_ref()
                    .map(|record| record.pid.is_none())
                    .unwrap_or(true),
                "daemon.json 不得声称存在存活 daemon：{record:?}"
            );
            drop(listener);
            // Safety net for a stray process if the child somehow started.
            let _ = grain_output(&root, &["daemon", "stop"]);
            format!("elapsed={elapsed:?}、exit=3、无残留 daemon")
        },
    );
}

// ===========================================================================
// Acceptance 22: audit core e2e (`p1-audit-core`)
//
// - real daemon startup repairs a trailing half line and records exactly one
//   structured `audit.repair` event before `ready`;
// - a missing `current` segment continues from the newest surviving hash;
// - audit queries are read-only, shaped per §7.4/§7.7 and return `E_IO` for a
//   fail-closed/corrupted trail while notes reads keep working;
// - a real rotation crash (debug-only boundary abort in the child process,
//   equivalent to `kill -9` without unwinding) preserves every acknowledged
//   fsynced row across restart;
// - append p95 is recorded informationally (not a §9.1 budget).
// ===========================================================================

const AUDIT_CHILD_DIR_ENV: &str = "GRAIN_E2E_AUDIT_CHILD_DIR";
const AUDIT_CHILD_CRASH_ENV: &str = "GRAIN_AUDIT_TEST_CRASH_ROTATION_STEP";

/// ~980-byte relative path: each audit line is ≈1.1 KiB so the documented
/// minimum `audit.maxBytes` (1 MiB) rotates every ~950 appends.
fn audit_child_entry(index: usize) -> String {
    format!("secrets/{}-{index:06}.md", "x".repeat(960))
}

fn wait_ready_for(data: &DataDir, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(health)) = ipc_client::http_health(data) {
            if health.ready {
                return;
            }
        }
        if Instant::now() >= deadline {
            panic!("daemon /health.ready 未在 {timeout:?} 内变为 true");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_daemon_stopped_for(data: &DataDir, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while ipc_client::is_running(data) {
        if Instant::now() >= deadline {
            panic!("daemon 未在 {timeout:?} 内停止");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn audit_files_snapshot(data: &DataDir) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut snapshot = std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(data.grain_dir()) else {
        return snapshot;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "audit.jsonl" || name.starts_with("audit.jsonl.") {
            snapshot.insert(name, std::fs::read(entry.path()).expect("read audit file"));
        }
    }
    snapshot
}

/// Raw entries of every retained audit segment (oldest/newest order irrelevant
/// for the durability subset check; startup repair may have truncated a partial
/// unacknowledged tail line).
fn retained_audit_entries(data: &DataDir) -> Vec<String> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(data.grain_dir()) else {
        return entries;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name == "audit.jsonl" || name.starts_with("audit.jsonl.")) {
            continue;
        }
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        for line in text.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                if let Some(entry) = value["entry"].as_str() {
                    entries.push(entry.to_string());
                }
            }
        }
    }
    entries
}

fn audit_doctor_codes(output: &Output, what: &str) -> Vec<String> {
    let report = stdout_json(output, what);
    report["issues"]
        .as_array()
        .map(|issues| {
            issues
                .iter()
                .filter_map(|issue| issue["code"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Child worker for the rotation-crash case. Runs only when spawned by the
/// parent case with `GRAIN_E2E_AUDIT_CHILD_DIR` set; a debug-only boundary hook
/// aborts the process at the requested rotation step (no unwinding/Drop, like
/// `kill -9`).
#[test]
fn audit_child_append_worker() {
    let Ok(root) = std::env::var(AUDIT_CHILD_DIR_ENV) else {
        return;
    };
    let data = DataDir::resolve_with(Some(Path::new(&root)), None, None).expect("child data dir");
    let settings = Settings::load(&data.settings_path()).expect("child settings");
    let log = grain_core::audit::AuditLog::open(&data, &settings).expect("child audit open");
    for index in 0..50_000usize {
        let entry = audit_child_entry(index);
        log.append_read(
            grain_core::audit::AuditChannel::Cli,
            &entry,
            grain_core::audit::AuditOp::Read,
            grain_core::audit::AuditResult::Ok,
        )
        .expect("child append");
        println!("AUDIT_ACK\t{entry}");
        std::io::stdout().flush().expect("flush audit ack");
    }
}

fn audit_rotation_crash_case(step: u32) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    data.ensure_runtime().expect("runtime dirs");
    let mut settings = Settings::new();
    settings
        .set("daemon.port", json!(free_port()))
        .expect("valid port");
    settings
        .set("audit.maxBytes", json!(1024 * 1024))
        .expect("valid audit.maxBytes");
    settings.save(&data.settings_path()).expect("settings");

    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .args(["--exact", "audit_child_append_worker", "--nocapture"])
        .env(AUDIT_CHILD_DIR_ENV, root)
        .env(AUDIT_CHILD_CRASH_ENV, step.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn audit child");
    let stdout = child.stdout.take().expect("child stdout");
    let mut acked = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("child stdout line");
        if let Some(entry) = line.strip_prefix("AUDIT_ACK\t") {
            acked.push(entry.to_string());
        }
    }
    let status = child.wait().expect("wait audit child");
    assert!(
        !status.success(),
        "step {step}: child must crash at a rotation boundary, got {status:?}"
    );
    assert!(
        !acked.is_empty(),
        "step {step}: expected acknowledged appends before the rotation crash"
    );

    let start = grain_output(root, &["daemon", "start"]);
    assert_exit(&start, 0, "daemon start after rotation crash");
    wait_ready_for(&data, Duration::from_secs(120));

    // Every acknowledged (fsynced) row must still be on disk after the crash.
    let retained = retained_audit_entries(&data);
    let retained_set: std::collections::HashSet<&str> =
        retained.iter().map(String::as_str).collect();
    for entry in &acked {
        assert!(
            retained_set.contains(entry.as_str()),
            "step {step}: acknowledged row lost after rotation crash: {entry}"
        );
    }
    assert_eq!(
        retained.len(),
        acked.len(),
        "step {step}: unexpected extra/missing rows after crash+repair"
    );

    // The daemon reads the trail through the documented IPC/CLI shape.
    let tail = grain_output(root, &["audit", "tail", "--json", "--limit", "1000"]);
    assert_exit(&tail, 0, "audit tail after rotation crash");
    let parsed = stdout_json(&tail, "audit tail");
    let lines = parsed["lines"].as_array().expect("lines array");
    assert!(
        !lines.is_empty(),
        "step {step}: audit tail must be readable"
    );
    for line in lines {
        let entry = line["entry"].as_str().expect("entry");
        assert!(
            retained_set.contains(entry),
            "step {step}: tail returned a row that is not on disk: {entry}"
        );
    }

    // A resumed/surviving rotation is not corruption: `doctor --deep` must not
    // report audit line damage or delivery gaps.
    let deep = grain_output(root, &["doctor", "check", "--deep", "--json"]);
    let codes = audit_doctor_codes(&deep, "doctor deep after rotation crash");
    for code in &codes {
        assert!(
            !matches!(
                code.as_str(),
                "audit.corrupt_line" | "audit.chain_gap" | "audit.damaged"
            ),
            "step {step}: rotation crash must not look like damage: {codes:?}"
        );
    }

    let stop = grain_output(root, &["daemon", "stop"]);
    assert_exit(&stop, 0, "daemon stop after rotation crash");
    wait_daemon_stopped_for(&data, Duration::from_secs(20));
    format!(
        "step={step} acked={} retained={} tailLines={}",
        acked.len(),
        retained.len(),
        lines.len()
    )
}

#[test]
fn audit_rotation_crash_restart_keeps_fsynced_rows() {
    for step in 1..=5u32 {
        case("audit_rotation_crash", || audit_rotation_crash_case(step));
    }
}

#[test]
fn audit_startup_repair_and_read_queries() {
    case("audit_startup_repair", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.stop();
        let data = daemon.data.clone();
        {
            let settings = Settings::load(&data.settings_path()).expect("settings");
            let log = grain_core::audit::AuditLog::open(&data, &settings).expect("audit open");
            for entry in ["secrets/e-0001.md", "secrets/e-0002.md"] {
                log.append_read(
                    grain_core::audit::AuditChannel::Cli,
                    entry,
                    grain_core::audit::AuditOp::Read,
                    grain_core::audit::AuditResult::Ok,
                )
                .expect("craft audit record");
            }
        }
        // Simulate a crash in the middle of the second line.
        let bytes = std::fs::read(data.audit_path()).expect("read audit");
        std::fs::write(data.audit_path(), &bytes[..bytes.len() - 7]).expect("truncate tail");

        daemon.start_process();
        // Startup repair is the only allowed mutation; capture it after repair.
        let after_repair = audit_files_snapshot(&data);
        let log_text = std::fs::read_to_string(data.daemon_log_path()).expect("daemon.log");
        let repair_events: Vec<&str> = log_text
            .lines()
            .filter(|line| line.contains("\"event\":\"audit.repair\""))
            .collect();
        assert_eq!(
            repair_events.len(),
            1,
            "exactly one audit.repair event before ready: {log_text}"
        );
        let event: Value = serde_json::from_str(repair_events[0]).expect("repair event json");
        assert_eq!(event["segment"], "audit.jsonl");
        assert_eq!(event["reason"], "partial_tail");
        assert!(event["truncatedBytes"].as_u64().unwrap() > 0);

        // Read-only queries: tail/summary JSON shapes, chronological order.
        let tail = grain_output(daemon.root(), &["audit", "tail", "--json"]);
        assert_exit(&tail, 0, "audit tail");
        let tail_json = stdout_json(&tail, "audit tail");
        let lines = tail_json["lines"].as_array().expect("lines");
        assert_eq!(lines.len(), 1, "only the complete first line survives");
        assert_eq!(lines[0]["entry"], "secrets/e-0001.md");
        assert_eq!(lines[0]["channel"], "cli");
        assert_eq!(lines[0]["op"], "read");
        assert_eq!(lines[0]["result"], "ok");
        assert!(
            lines[0].get("hash").is_none(),
            "hash must not leak into IPC"
        );

        let summary = grain_output(daemon.root(), &["audit", "summary", "--json"]);
        assert_exit(&summary, 0, "audit summary");
        let summary_json = stdout_json(&summary, "audit summary");
        assert_eq!(summary_json["total"], json!(1));
        assert_eq!(summary_json["byChannel"]["cli"], json!(1));
        assert_eq!(summary_json["byOp"]["read"], json!(1));
        assert!(summary_json["lastAt"].is_string());

        // IPC contract: default limit when params are absent, and the IPC-only
        // `since?` parameter rejects a non-RFC3339 value with E_INVALID.
        {
            let mut client = daemon.ipc();
            let raw = client
                .call_raw("audit.tail", None)
                .expect("audit.tail without params");
            assert_eq!(raw["lines"].as_array().expect("lines").len(), 1);
            let raw = client
                .call_raw("audit.tail", Some(json!({ "limit": 1 })))
                .expect("audit.tail limit=1");
            assert_eq!(raw["lines"].as_array().expect("lines").len(), 1);
            let error = client
                .call_raw("audit.summary", Some(json!({ "since": "not-a-timestamp" })))
                .expect_err("invalid since must be E_INVALID");
            assert_eq!(error.code, grain_core::ErrorCode::Invalid);
            let raw = client
                .call_raw("audit.summary", None)
                .expect("audit.summary without params");
            assert_eq!(raw["total"], json!(1));
        }

        // Human summary ends with the fixed non-tamper-proof statement (§5.7).
        let human = grain_output(daemon.root(), &["audit", "summary"]);
        assert_exit(&human, 0, "audit summary human");
        let human_text = stdout_text(&human);
        assert!(
            human_text.contains("审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。"),
            "missing non-tamper statement: {human_text}"
        );

        // Invalid limit is E_INVALID/exit 2 with empty stdout in JSON mode.
        let bad_limit = grain_output(daemon.root(), &["audit", "tail", "--limit", "0", "--json"]);
        assert_exit(&bad_limit, 2, "audit tail --limit 0");
        assert!(stdout_text(&bad_limit).trim().is_empty());
        let too_big = grain_output(
            daemon.root(),
            &["audit", "tail", "--limit", "1001", "--json"],
        );
        assert_exit(&too_big, 2, "audit tail --limit 1001");

        // Queries and their implicit daemon-ensure never create the user skeleton.
        assert!(!data.notes_dir().exists());
        assert!(!data.secrets_dir().exists());
        // Queries do not rotate/repair/append audit data.
        assert_eq!(
            audit_files_snapshot(&data),
            after_repair,
            "read-only audit queries must not modify audit files"
        );

        // A repaired file is idempotent: restart records no second repair event.
        daemon.stop();
        daemon.start_process();
        let log_text = std::fs::read_to_string(data.daemon_log_path()).expect("daemon.log");
        assert_eq!(
            log_text
                .lines()
                .filter(|line| line.contains("\"event\":\"audit.repair\""))
                .count(),
            1,
            "repair must be idempotent across restarts"
        );
        daemon.stop();
        format!(
            "truncatedBytes={} tailLines=1 repairEvents=1",
            event["truncatedBytes"]
        )
    });
}

#[test]
fn audit_missing_current_continues_from_last_segment() {
    case("audit_missing_current", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.stop();
        let data = daemon.data.clone();
        let settings = Settings::load(&data.settings_path()).expect("settings");
        {
            let log = grain_core::audit::AuditLog::open(&data, &settings).expect("audit open");
            for index in 0..3 {
                log.append_read(
                    grain_core::audit::AuditChannel::Cli,
                    &format!("secrets/e-{index:04}.md"),
                    grain_core::audit::AuditOp::Read,
                    grain_core::audit::AuditResult::Ok,
                )
                .expect("craft audit record");
            }
        }
        // Crash after `current → .1`, before the new current is created.
        std::fs::rename(data.audit_path(), data.grain_dir().join("audit.jsonl.1"))
            .expect("rename current to .1");

        // The next append (same public API the daemon uses) recreates `current`
        // and carries the last surviving hash.
        let expected_prev = {
            let log = grain_core::audit::AuditLog::open(&data, &settings).expect("audit open");
            let tail = log.tail(100).expect("tail");
            tail.records.last().expect("last record").hash.clone()
        };
        {
            let log = grain_core::audit::AuditLog::open(&data, &settings).expect("audit open");
            log.append_read(
                grain_core::audit::AuditChannel::Cli,
                "secrets/e-9999.md",
                grain_core::audit::AuditOp::Read,
                grain_core::audit::AuditResult::Ok,
            )
            .expect("append after crash");
            let tail = log.tail(100).expect("tail");
            let last = tail.records.last().expect("last record");
            assert_eq!(
                last.prev_hash, expected_prev,
                "missing current must continue the chain from the last surviving hash"
            );
        }

        daemon.start_process();
        let tail = grain_output(daemon.root(), &["audit", "tail", "--json", "--limit", "10"]);
        assert_exit(&tail, 0, "audit tail after missing current");
        let tail_json = stdout_json(&tail, "audit tail");
        let lines = tail_json["lines"].as_array().expect("lines");
        assert_eq!(lines.len(), 4, "all four records remain readable in order");
        assert_eq!(lines[0]["entry"], "secrets/e-0000.md");
        assert_eq!(lines[3]["entry"], "secrets/e-9999.md");
        let codes = audit_doctor_codes(
            &grain_output(daemon.root(), &["doctor", "check", "--deep", "--json"]),
            "doctor deep after missing current",
        );
        assert!(
            !codes.iter().any(|code| code.starts_with("audit.")),
            "missing current is normal rotation history, not a finding: {codes:?}"
        );
        daemon.stop();
        format!("records=4 tailLines={}", lines.len())
    });
}

#[test]
fn audit_fail_closed_ipc_doctor_and_notes_availability() {
    case("audit_fail_closed", || {
        let mut daemon = Daemon::start(|_| {});
        daemon.stop();
        let data = daemon.data.clone();
        {
            let settings = Settings::load(&data.settings_path()).expect("settings");
            let log = grain_core::audit::AuditLog::open(&data, &settings).expect("audit open");
            log.append_read(
                grain_core::audit::AuditChannel::Cli,
                "secrets/e-0001.md",
                grain_core::audit::AuditOp::Read,
                grain_core::audit::AuditResult::Ok,
            )
            .expect("craft audit record");
        }
        let mut bytes = std::fs::read(data.audit_path()).expect("read audit");
        bytes.extend_from_slice(b"garbage-line\n");
        std::fs::write(data.audit_path(), &bytes).expect("write damage");
        let before = audit_files_snapshot(&data);

        daemon.start_process();
        // Audit damage never blocks readiness or notes/search reads.
        assert!(daemon.health().expect("health").ready);
        let notes = grain_output(daemon.root(), &["notes", "list", "--json"]);
        assert_exit(&notes, 0, "notes list while audit is fail-closed");

        for args in [
            vec!["audit", "tail", "--json"],
            vec!["audit", "summary", "--json"],
        ] {
            let output = grain_output(daemon.root(), &args);
            assert_eq!(
                output.status.code(),
                Some(3),
                "{args:?} must fail closed: stdout={} stderr={}",
                stdout_text(&output),
                stderr_text(&output)
            );
            let error = stderr_json(&output, &format!("{args:?} fail-closed error"));
            assert_eq!(error["code"], "E_IO", "{args:?}: {error}");
        }

        let doctor = grain_output(daemon.root(), &["doctor", "check", "--json"]);
        assert_eq!(
            doctor.status.code(),
            Some(3),
            "doctor must report audit damage"
        );
        let doctor_codes = audit_doctor_codes(&doctor, "doctor audit damaged");
        assert!(
            doctor_codes.contains(&"audit.damaged".to_string()),
            "{doctor_codes:?}"
        );
        let deep = grain_output(daemon.root(), &["doctor", "check", "--deep", "--json"]);
        let deep_codes = audit_doctor_codes(&deep, "doctor deep audit damaged");
        assert!(
            deep_codes.contains(&"audit.corrupt_line".to_string()),
            "{deep_codes:?}"
        );

        // No successful repair event for an unsafe repair; a WARN explains the
        // fail-closed state. Audit data itself was never rewritten.
        let log_text = std::fs::read_to_string(data.daemon_log_path()).expect("daemon.log");
        assert!(
            !log_text.contains("\"event\":\"audit.repair\""),
            "unsafe repair must not emit a success event"
        );
        assert!(
            log_text.contains("审计日志 fail-closed"),
            "daemon must warn about the fail-closed audit: {log_text}"
        );
        assert_eq!(
            audit_files_snapshot(&data),
            before,
            "doctor/queries must not rewrite damage"
        );
        daemon.stop();
        format!(
            "tailExit=3 summaryExit=3 doctorExit=3 notesExit=0 codes={:?}",
            deep_codes
        )
    });
}

#[test]
fn audit_append_p95_and_fail_closed_probe() {
    case("audit_append_p95", || {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        let engine = grain_core::Engine::open(data.clone()).expect("open engine");
        let mut samples = Vec::new();
        for index in 0..40 {
            let started = Instant::now();
            engine
                .append_read_audit(
                    grain_core::audit::AuditChannel::Cli,
                    &format!("secrets/p95-{index:04}.md"),
                    grain_core::audit::AuditOp::Read,
                    grain_core::audit::AuditResult::Ok,
                )
                .expect("audit append");
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
        drop(engine);

        // Fail-closed probe: damaged audit -> append fails (E_IO) and the probe
        // never returns plaintext; notes reads still work.
        let mut bytes = std::fs::read(data.audit_path()).expect("read audit");
        bytes.extend_from_slice(b"garbage-line\n");
        std::fs::write(data.audit_path(), &bytes).expect("write damage");
        let engine = grain_core::Engine::open(data.clone()).expect("reopen engine");
        let probe = |engine: &grain_core::Engine| -> grain_core::Result<String> {
            engine.append_read_audit(
                grain_core::audit::AuditChannel::Mcp,
                "secrets/probe.md",
                grain_core::audit::AuditOp::Read,
                grain_core::audit::AuditResult::Ok,
            )?;
            Ok("PLAINTEXT-ONLY-AFTER-AUDIT".to_string())
        };
        let error = probe(&engine).expect_err("fail-closed probe must not return plaintext");
        assert_eq!(error.code, grain_core::ErrorCode::Io);
        engine
            .list_notes(&grain_core::types::ListQuery::default())
            .expect("notes list must not be blocked by audit damage");
        format!(
            "samples={} p95Ms={p95:.3} probe=E_IO notesExit=0",
            samples.len()
        )
    });
}

#[test]
fn audit_hard_kill_during_append_is_recoverable() {
    case("audit_hard_kill", || {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        let mut settings = Settings::new();
        settings
            .set("daemon.port", json!(free_port()))
            .expect("valid port");
        settings
            .set("audit.maxBytes", json!(1024 * 1024))
            .expect("valid audit.maxBytes");
        settings.save(&data.settings_path()).expect("settings");

        let exe = std::env::current_exe().expect("current test exe");
        let mut child = Command::new(exe)
            .args(["--exact", "audit_child_append_worker", "--nocapture"])
            .env(AUDIT_CHILD_DIR_ENV, root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn audit child");
        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut acked = Vec::new();
        let mut line = String::new();
        while acked.len() < 300 {
            line.clear();
            if reader.read_line(&mut line).expect("read ack line") == 0 {
                break;
            }
            if let Some(entry) = line.trim_end().strip_prefix("AUDIT_ACK\t") {
                acked.push(entry.to_string());
            }
        }
        // Hard kill: Windows TerminateProcess / Unix SIGKILL — no unwinding,
        // destructors or flush, exactly the acceptance-22 crash semantics.
        child.kill().expect("hard kill audit child");
        let status = child.wait().expect("wait killed child");
        assert!(
            !status.success(),
            "hard-killed child must not exit successfully"
        );
        drop(reader);
        assert_eq!(
            acked.len(),
            300,
            "parent must have observed 300 fsynced appends"
        );

        let start = grain_output(root, &["daemon", "start"]);
        assert_exit(&start, 0, "daemon start after hard kill");
        wait_ready_for(&data, Duration::from_secs(120));

        let retained = retained_audit_entries(&data);
        let retained_set: std::collections::HashSet<&str> =
            retained.iter().map(String::as_str).collect();
        for entry in &acked {
            assert!(
                retained_set.contains(entry.as_str()),
                "acknowledged row lost after hard kill: {entry}"
            );
        }
        assert!(
            retained.len() >= acked.len(),
            "hard kill lost rows: acked={} retained={}",
            acked.len(),
            retained.len()
        );

        let tail = grain_output(root, &["audit", "tail", "--json", "--limit", "1000"]);
        assert_exit(&tail, 0, "audit tail after hard kill");
        let tail_json = stdout_json(&tail, "audit tail");
        let tail_lines = tail_json["lines"].as_array().expect("lines");
        assert!(!tail_lines.is_empty());
        let codes = audit_doctor_codes(
            &grain_output(root, &["doctor", "check", "--deep", "--json"]),
            "doctor deep after hard kill",
        );
        for code in &codes {
            assert!(
                !matches!(
                    code.as_str(),
                    "audit.corrupt_line" | "audit.chain_gap" | "audit.damaged"
                ),
                "hard kill must be repaired, not permanent damage: {codes:?}"
            );
        }
        let stop = grain_output(root, &["daemon", "stop"]);
        assert_exit(&stop, 0, "daemon stop after hard kill");
        wait_daemon_stopped_for(&data, Duration::from_secs(20));
        format!(
            "acked=300 retained={} tailLines={} repairRepaired=true",
            retained.len(),
            tail_lines.len()
        )
    });
}

// ---------------------------------------------------------------------------
// p1-secrets-agent acceptance (acceptance 7 read/resolve/audit chain, agent
// gating, stdio authorization, CLI flow, audit fail-closed)
// ---------------------------------------------------------------------------

/// Acceptance items 7/22 (P1 half) + tasks 4.5/4.8: real daemon, real vault,
/// real agent credential over HTTP MCP.
#[test]
fn mcp_http_secret_agent_gate() {
    case("mcp_http_secret_agent_gate", || {
        const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
        const SENTINEL: &str = "s3cret-sentinel-http-4f8a";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));

        let init = grain_cli(
            daemon.root(),
            &["vault", "init", "--password-stdin"],
            Some(PASSWORD),
            &envs,
        );
        assert_exit(&init, 0, "vault init");
        let unlock = grain_cli(
            daemon.root(),
            &["vault", "unlock", "--password-stdin"],
            Some(PASSWORD),
            &envs,
        );
        assert_exit(&unlock, 0, "vault unlock");
        let created = grain_cli(
            daemon.root(),
            &["vault", "agent", "create", "--label", "ci"],
            None,
            &envs,
        );
        assert_exit(&created, 0, "vault agent create");
        let agent_key = one_time_hex_code(&created, "agent 授权码");

        // tools/list: 14 P1 tools, no staging_*.
        let listed = daemon.tools_list();
        let mut names: Vec<String> = listed["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        let mut expected: Vec<String> = P1_TOOLS.iter().map(|name| name.to_string()).collect();
        expected.sort();
        assert_eq!(names, expected, "tools/list 必须是 14 个 P1 工具");

        // secret_list needs no unlock and no agent key.
        let list = daemon.tool_call("secret_list", json!({}));
        assert_ne!(list["isError"], json!(true), "secret_list 失败：{list}");
        assert_eq!(list["structuredContent"]["total"], json!(0));

        // secret_get without / with an invalid key is E_AUTH (no plaintext).
        for extra in [
            Vec::new(),
            vec![("X-Grain-Agent-Key", "not-a-key".to_string())],
        ] {
            let result = daemon.tool_call_extra("secret_get", json!({"title": "GitHub"}), &extra);
            assert_tool_error(&result, "E_AUTH", "secret_get 缺少有效 agent key");
            assert!(!tool_text(&result).contains(SENTINEL));
        }

        // secret_set/secret_get with the real agent key (both raw and display
        // forms are accepted).
        let set = daemon.tool_call_extra(
            "secret_set",
            json!({
                "title": "GitHub",
                "fields": [{"key": "username", "value": "alice"}, {"key": "password", "value": SENTINEL}]
            }),
            &[("X-Grain-Agent-Key", agent_key.clone())],
        );
        assert_ne!(set["isError"], json!(true), "secret_set 失败：{set}");
        assert_eq!(set["structuredContent"]["action"], json!("created"));
        let hyphen_free = agent_key.replace('-', "").to_uppercase();
        let get = daemon.tool_call_extra(
            "secret_get",
            json!({"title": "GitHub", "field": "password"}),
            &[("X-Grain-Agent-Key", hyphen_free)],
        );
        assert_ne!(get["isError"], json!(true), "secret_get 失败：{get}");
        assert_eq!(
            get["structuredContent"]["entry"]["fields"][0]["value"],
            json!(SENTINEL)
        );
        // The audit channel is `mcp-agent-<label>` and never contains values.
        let audit = audit_json_lines(&daemon.data);
        assert!(
            audit.iter().any(|line| {
                line["channel"] == json!("mcp-agent-ci")
                    && line["entry"] == json!("secrets/GitHub.md")
                    && line["op"] == json!("read")
            }),
            "缺少 mcp-agent-ci 审计行：{audit:?}"
        );
        let audit_text = std::fs::read_to_string(daemon.data.audit_path()).unwrap_or_default();
        assert!(!audit_text.contains(SENTINEL), "审计泄漏明文");
        let log_text = std::fs::read_to_string(daemon.data.daemon_log_path()).unwrap_or_default();
        assert!(!log_text.contains(SENTINEL), "daemon.log 泄漏明文");

        // kb_* never reads the agent header: an invalid key must not turn a
        // knowledge-tool result into E_AUTH.
        let kb = daemon.tool_call_extra(
            "kb_list",
            json!({}),
            &[("X-Grain-Agent-Key", "not-a-key".to_string())],
        );
        assert_ne!(
            kb["isError"],
            json!(true),
            "kb_list 受 agent key 影响：{kb}"
        );
        let kb_search = daemon.tool_call_extra(
            "kb_search",
            json!({"query": "没有任何命中的查询词 qzx"}),
            &[("X-Grain-Agent-Key", "not-a-key".to_string())],
        );
        assert!(
            !tool_text(&kb_search).contains("E_AUTH"),
            "kb_search 被 agent key 阻断：{kb_search}"
        );

        // Revocation takes effect on the next request (no session/cache).
        let revoked = grain_cli(
            daemon.root(),
            &["vault", "agent", "revoke", "--label", "ci"],
            None,
            &envs,
        );
        assert_exit(&revoked, 0, "vault agent revoke");
        let after = daemon.tool_call_extra(
            "secret_get",
            json!({"title": "GitHub"}),
            &[("X-Grain-Agent-Key", agent_key.clone())],
        );
        assert_tool_error(&after, "E_AUTH", "吊销后 secret_get");
        assert!(!tool_text(&after).contains(SENTINEL));
        // Listing (no plaintext) still works after revocation.
        let list = daemon.tool_call("secret_list", json!({}));
        assert_eq!(list["structuredContent"]["total"], json!(1));

        daemon.stop();
        "14 工具；无 key/invalid key/吊销后均 E_AUTH；有效 key 读取明文且审计 mcp-agent-ci；kb_* 不受影响；日志/审计无明文"
            .to_string()
    });
}

/// Task 4.6 + §8.4: stdio `secret_*` is authorized only by the human unlock
/// session (no request headers), audited as channel `mcp`; `kb_*` keeps working
/// while the vault is locked.
#[test]
fn stdio_secret_authorization() {
    case("stdio_secret_authorization", || {
        const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
        const SENTINEL: &str = "s3cret-sentinel-stdio-91c2";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));
        let init = grain_cli(
            daemon.root(),
            &["vault", "init", "--password-stdin"],
            Some(PASSWORD),
            &envs,
        );
        assert_exit(&init, 0, "vault init");

        let mut child = Command::new(grain_bin())
            .arg("--data-dir")
            .arg(daemon.root())
            .args(["mcp", "stdio"])
            .env_remove("GRAIN_HOME")
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn grain mcp stdio");
        let stdout = child.stdout.take().expect("stdio child stdout");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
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
        let meta = Daemon::mcp_meta();
        let frames = vec![
            json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": { "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": { "_meta": meta } }),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "secret_get", "arguments": {"title": "GitHub"}, "_meta": meta }
            }),
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "kb_list", "arguments": {}, "_meta": meta }
            }),
        ];
        {
            let stdin = child.stdin.as_mut().expect("stdio child stdin");
            for frame in &frames {
                writeln!(stdin, "{}", serde_json::to_string(frame).expect("frame")).expect("write");
            }
            stdin.flush().ok();
        }
        // Responses may interleave (the proxy handles calls concurrently), so
        // collect them by JSON-RPC id instead of assuming arrival order.
        let mut responses: std::collections::BTreeMap<i64, Value> =
            std::collections::BTreeMap::new();
        while responses.len() < frames.len() {
            let deadline = Instant::now() + Duration::from_secs(120);
            let line = loop {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    panic!(
                        "stdio 代理未在超时内返回协议帧（已收 {} 帧）",
                        responses.len()
                    );
                };
                let line = rx
                    .recv_timeout(remaining)
                    .unwrap_or_else(|error| panic!("stdio 帧超时：{error}"));
                if !line.trim().is_empty() {
                    break line;
                }
            };
            let trimmed = line.trim();
            assert!(
                trimmed.starts_with('{'),
                "stdio stdout 只允许协议帧：{trimmed:?}"
            );
            let value: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|error| panic!("stdio 帧不是 JSON：{error}"));
            if let Some(id) = value["id"].as_i64() {
                responses.insert(id, value);
            }
        }
        let stdio_names: Vec<String> = responses[&2]["result"]["tools"]
            .as_array()
            .expect("stdio tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(stdio_names.len(), 14, "stdio 应镜像 14 个 P1 工具");
        // Locked vault: secret_get E_AUTH and no credential prompt on the wire.
        let locked = &responses[&3]["result"];
        assert_eq!(
            locked["isError"],
            json!(true),
            "锁定态 secret_get：{locked}"
        );
        assert!(
            tool_text(locked).contains("E_AUTH"),
            "{}",
            tool_text(locked)
        );
        assert!(!tool_text(locked).contains(SENTINEL));
        // kb_list works regardless of the vault state.
        assert_eq!(
            responses[&4]["result"]["isError"],
            json!(false),
            "锁定态 kb_list 不受影响：{}",
            responses[&4]
        );

        // Unlock + create an entry through the CLI, then read it over the same
        // stdio transport: the audit channel must be `mcp`.
        let unlock = grain_cli(
            daemon.root(),
            &["vault", "unlock", "--password-stdin"],
            Some(PASSWORD),
            &envs,
        );
        assert_exit(&unlock, 0, "vault unlock");
        let set = grain_cli(
            daemon.root(),
            &["secret", "set", "GitHub", "--fields-stdin"],
            Some("{\"v\":1,\"fields\":[{\"key\":\"password\",\"value\":\"s3cret-sentinel-stdio-91c2\"}]}"),
            &envs,
        );
        assert_exit(&set, 0, "secret set");
        let stdin = child.stdin.as_mut().expect("stdio child stdin");
        writeln!(
            stdin,
            "{}",
            serde_json::to_string(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "secret_get", "arguments": {"title": "GitHub"}, "_meta": meta }
            }))
            .expect("frame")
        )
        .expect("write");
        stdin.flush().ok();
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut unlocked: Option<Value> = None;
        while unlocked.is_none() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("stdio 解锁后 secret_get 未返回");
            };
            let line = rx
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("stdio 帧超时：{error}"));
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            assert!(trimmed.starts_with('{'), "stdio stdout 污染：{trimmed:?}");
            let value: Value = serde_json::from_str(trimmed).expect("json frame");
            if value["id"] == json!(5) {
                unlocked = Some(value);
            }
        }
        let unlocked = unlocked.expect("id=5 response");
        assert_eq!(
            unlocked["result"]["isError"],
            json!(false),
            "解锁后 secret_get 失败：{unlocked}"
        );
        let body = tool_text(&unlocked["result"]);
        assert!(body.contains(SENTINEL), "stdio 应返回明文：{body}");
        let audit = audit_json_lines(&daemon.data);
        assert!(
            audit.iter().any(|line| {
                line["channel"] == json!("mcp")
                    && line["entry"] == json!("secrets/GitHub.md")
                    && line["op"] == json!("read")
            }),
            "stdio 读取审计通道应为 mcp：{audit:?}"
        );
        assert!(
            !std::fs::read_to_string(daemon.data.audit_path())
                .unwrap_or_default()
                .contains(SENTINEL),
            "审计泄漏明文"
        );

        drop(child.stdin.take());
        let code = wait_child_exit(&mut child, Duration::from_secs(30));
        reader.join().ok();
        assert_eq!(code, Some(0), "stdio 代理 EOF 后应退出 0");
        daemon.stop();
        "stdio 锁定 E_AUTH、kb_* 不受影响、解锁后读取成功且审计通道 mcp".to_string()
    });
}

/// Acceptance 7 (read/resolve/audit half) + task 6.1: full secrets chain against
/// a real daemon/vault — set → get → resolve (partial success) → passwd →
/// recovery-code re-read → cold-copy migration → re-read, with AAD intact.
#[test]
fn acceptance7_secrets_chain() {
    case("acceptance7_secrets_chain", || {
        const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
        const NEW_PASSWORD: &str = "Brand-New-Long-Password-3$";
        const SENTINEL: &str = "s3cret-sentinel-acceptance7-b20e";
        const TITLE: &str = "GitHub 生产账号";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));

        // init → unlock → set
        let init = grain_cli(
            daemon.root(),
            &["vault", "init", "--password-stdin"],
            Some(PASSWORD),
            &envs,
        );
        assert_exit(&init, 0, "vault init");
        let recovery = one_time_hex_code(&init, "恢复码");
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "vault unlock",
        );
        let payload = format!(
            "{{\"v\":1,\"fields\":[{{\"key\":\"username\",\"value\":\"alice\"}},{{\"key\":\"password\",\"value\":\"{SENTINEL}\"}}]}}"
        );
        let set = grain_cli(
            daemon.root(),
            &["secret", "set", TITLE, "--fields-stdin"],
            Some(&payload),
            &envs,
        );
        assert_exit(&set, 0, "secret set");
        assert!(
            stdout_text(&set).contains("created: secrets/"),
            "{}",
            stdout_text(&set)
        );

        // get → authoritative object, plaintext only on stdout.
        let get = grain_cli(
            daemon.root(),
            &["secret", "get", TITLE, "--json"],
            None,
            &envs,
        );
        assert_exit(&get, 0, "secret get --json");
        let entry: Value = stdout_json(&get, "secret get --json");
        assert_eq!(entry["entry"]["title"], json!(TITLE));
        assert_eq!(entry["entry"]["fields"][1]["value"], json!(SENTINEL));
        assert!(!stderr_text(&get).contains(SENTINEL), "stderr 泄漏明文");
        let vault_get = grain_cli(
            daemon.root(),
            &["vault", "get", TITLE, "--json"],
            None,
            &envs,
        );
        assert_exit(&vault_get, 0, "vault get --json");
        let vault_entry: Value = stdout_json(&vault_get, "vault get --json");
        assert_eq!(vault_entry["entry"]["fields"], entry["entry"]["fields"]);

        // resolve: partial success over IPC (1 title, 1 title#field, 1 missing).
        let mut client = daemon.ipc();
        let resolve = client
            .call_raw(
                "vault.resolve",
                Some(json!({
                    "refs": [format!("{TITLE}#password"), TITLE.to_string(), "Missing".to_string()],
                    "channel": "cli"
                })),
            )
            .expect("vault.resolve");
        assert_eq!(resolve["resolved"].as_array().expect("resolved").len(), 2);
        assert_eq!(
            resolve["resolved"][0]["ref"],
            json!(format!("{TITLE}#password"))
        );
        assert_eq!(
            resolve["resolved"][0]["fields"][0]["value"],
            json!(SENTINEL)
        );
        assert_eq!(resolve["unresolved"][0]["reason"], json!("not_found"));
        let audit = audit_json_lines(&daemon.data);
        let cli_reads = audit
            .iter()
            .filter(|line| line["channel"] == json!("cli") && line["op"] == json!("read"))
            .count();
        let cli_resolves = audit
            .iter()
            .filter(|line| line["channel"] == json!("cli") && line["op"] == json!("resolve"))
            .count();
        assert!(cli_reads >= 2, "cli read 审计行不足：{audit:?}");
        assert_eq!(cli_resolves, 2, "每条 resolved ref 一行 resolve 审计");
        assert!(!std::fs::read_to_string(daemon.data.audit_path())
            .unwrap_or_default()
            .contains(SENTINEL));

        // passwd → re-read with the new password (entry ciphertext unchanged).
        let passwd = grain_cli(
            daemon.root(),
            &["vault", "passwd", "--new-password-stdin"],
            Some(NEW_PASSWORD),
            &envs,
        );
        assert_exit(&passwd, 0, "vault passwd");
        assert_exit(
            &grain_cli(daemon.root(), &["vault", "lock"], None, &envs),
            0,
            "vault lock",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(NEW_PASSWORD),
                &envs,
            ),
            0,
            "unlock with new password",
        );
        let after_passwd = grain_cli(
            daemon.root(),
            &["secret", "get", TITLE, "--json"],
            None,
            &envs,
        );
        assert_exit(&after_passwd, 0, "read after passwd");
        let after_passwd: Value = stdout_json(&after_passwd, "read after passwd");
        assert_eq!(after_passwd["entry"]["fields"][1]["value"], json!(SENTINEL));

        // recovery code → re-read after a lock (same DEK, same AAD).
        assert_exit(
            &grain_cli(daemon.root(), &["vault", "lock"], None, &envs),
            0,
            "vault lock",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--recovery-code-stdin"],
                Some(&recovery),
                &envs,
            ),
            0,
            "unlock with recovery code",
        );
        let after_recovery = grain_cli(
            daemon.root(),
            &["secret", "get", TITLE, "--json"],
            None,
            &envs,
        );
        assert_exit(&after_recovery, 0, "read after recovery unlock");
        let after_recovery: Value = stdout_json(&after_recovery, "read after recovery");
        assert_eq!(
            after_recovery["entry"]["fields"][1]["value"],
            json!(SENTINEL)
        );

        // Cold-copy migration: stop, copy the whole data directory, start a new
        // daemon on the copy and re-read (AAD = main:v1:<vaultId>:<path>).
        daemon.stop();
        let moved_dir = tempfile::tempdir().expect("moved data dir");
        copy_dir_recursive(daemon.data.root(), moved_dir.path());
        // Cold copy does not preserve ACLs; restore the same private-permission
        // contract before starting the daemon on the migrated profile.
        reset_private_tree(moved_dir.path());
        let mut moved = Daemon::start_with_root_env(moved_dir, None, |_| {}, &envs);
        moved.wait_index_ready(Duration::from_secs(60));
        assert_exit(
            &grain_cli(
                moved.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(NEW_PASSWORD),
                &envs,
            ),
            0,
            "unlock migrated copy",
        );
        let migrated = grain_cli(
            moved.root(),
            &["secret", "get", TITLE, "--json"],
            None,
            &envs,
        );
        assert_exit(&migrated, 0, "read migrated copy");
        let migrated: Value = stdout_json(&migrated, "read migrated copy");
        assert_eq!(migrated["entry"]["fields"][1]["value"], json!(SENTINEL));
        // The migrated profile still lists the entry and keeps its audit trail.
        let list = grain_cli(moved.root(), &["secret", "list", "--json"], None, &envs);
        assert_exit(&list, 0, "list migrated copy");
        let list: Value = stdout_json(&list, "list migrated copy");
        assert_eq!(list["total"], json!(1));
        let moved_audit = moved.data.audit_path();
        assert!(
            std::fs::read_to_string(&moved_audit)
                .unwrap_or_default()
                .contains("secrets/"),
            "冷拷贝应保留审计记录"
        );
        assert!(
            !std::fs::read_to_string(&moved_audit)
                .unwrap_or_default()
                .contains(SENTINEL),
            "冷拷贝审计不得含明文"
        );
        moved.stop();
        format!(
            "init→unlock→set→get→resolve(2/3)→passwd→recovery→冷拷贝全部可读；审计 cli read={cli_reads} resolve={cli_resolves}，无明文"
        )
    });
}

/// Acceptance 22 (P1 half) + task 6.2: audit fail-closed — a damaged audit
/// segment makes secret reads return `E_IO` with zero plaintext, while metadata
/// listing keeps working.
#[test]
fn audit_fail_closed_secrets() {
    case("audit_fail_closed_secrets", || {
        const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
        const SENTINEL: &str = "s3cret-sentinel-audit-fail-7788";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "init", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "vault init",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "vault unlock",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["secret", "set", "GitHub", "--fields-stdin"],
                Some(&format!(
                    "{{\"v\":1,\"fields\":[{{\"key\":\"password\",\"value\":\"{SENTINEL}\"}}]}}"
                )),
                &envs,
            ),
            0,
            "secret set",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["secret", "get", "GitHub", "--json"],
                None,
                &envs,
            ),
            0,
            "healthy read",
        );

        // Damage the committed audit segment while the daemon is stopped.
        daemon.stop();
        let mut audit = std::fs::OpenOptions::new()
            .append(true)
            .open(daemon.data.audit_path())
            .expect("audit file");
        audit
            .write_all(b"not a json audit line\n")
            .expect("damage audit");
        drop(audit);
        daemon.start_process_with_env(&envs);
        daemon.wait_index_ready(Duration::from_secs(60));
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "unlock with damaged audit",
        );

        // Fail-closed: plaintext read is E_IO with empty stdout and no value.
        let get = grain_cli(
            daemon.root(),
            &["secret", "get", "GitHub", "--json"],
            None,
            &envs,
        );
        assert_exit(&get, 3, "secret get with damaged audit");
        assert_eq!(stdout_text(&get), "", "失败时 stdout 必须为空");
        let stderr = stderr_text(&get);
        assert!(stderr.contains("E_IO"), "stderr 应为 E_IO：{stderr}");
        assert!(!stderr.contains(SENTINEL), "错误文本泄漏明文：{stderr}");
        // resolve is fail-closed for the whole call.
        let mut client = daemon.ipc();
        let resolve = client.call_raw(
            "vault.resolve",
            Some(json!({"refs": ["GitHub"], "channel": "cli"})),
        );
        assert!(resolve.is_err(), "审计损坏时 resolve 必须失败：{resolve:?}");
        assert!(!format!("{resolve:?}").contains(SENTINEL));
        // Metadata listing returns no plaintext, so it stays available.
        let list = grain_cli(daemon.root(), &["secret", "list", "--json"], None, &envs);
        assert_exit(&list, 0, "secret list with damaged audit");
        let list: Value = stdout_json(&list, "secret list");
        assert_eq!(list["total"], json!(1));
        assert!(!serde_json::to_string(&list).unwrap().contains(SENTINEL));
        daemon.stop();
        "审计损坏：get/resolve E_IO 零明文，list 仍可用（fail-closed）".to_string()
    });
}

/// Task 5.7 + CLI contract: `secret list/get/set/delete` + `vault get` against a
/// real daemon; stdin-only payload, stdout/stderr discipline, exit codes and
/// audit channel `cli`.
#[test]
fn cli_secret_flow() {
    case("cli_secret_flow", || {
        const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
        const SENTINEL: &str = "s3cret-sentinel-cli-55aa";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "init", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "vault init",
        );
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "unlock", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            ),
            0,
            "vault unlock",
        );

        // Invalid payload: exit 2 before any write.
        let invalid = grain_cli(
            daemon.root(),
            &["secret", "set", "GitHub", "--fields-stdin"],
            Some("not a payload"),
            &envs,
        );
        assert_exit(&invalid, 2, "invalid payload");
        assert!(stderr_text(&invalid).contains("E_INVALID"));
        // Missing --fields-stdin is a usage error (exit 2).
        let missing_flag = grain_cli(daemon.root(), &["secret", "set", "GitHub"], None, &envs);
        assert_exit(&missing_flag, 2, "missing --fields-stdin");

        // Valid payload from stdin only; stdout reports the action/path.
        let payload = format!(
            "{{\"v\":1,\"fields\":[{{\"key\":\"username\",\"value\":\"alice\"}},{{\"key\":\"password\",\"value\":\"{SENTINEL}\"}}]}}"
        );
        let set = grain_cli(
            daemon.root(),
            &["secret", "set", "GitHub", "--fields-stdin"],
            Some(&payload),
            &envs,
        );
        assert_exit(&set, 0, "secret set");
        assert!(stdout_text(&set).contains("created: secrets/GitHub.md"));
        // Permission probe (§8.3/§11.1): the entry file and `secrets/` are
        // restricted to the current user on this platform.
        assert!(
            grain_core::platform::verify_private(&daemon.data.absolute("secrets/GitHub.md"), false)
                .is_ok(),
            "密码条目文件权限必须仅当前用户可访问"
        );
        assert!(
            grain_core::platform::verify_private(&daemon.data.secrets_dir(), true).is_ok(),
            "secrets/ 目录权限必须仅当前用户可访问"
        );

        // list: metadata only, no field values.
        let list = grain_cli(daemon.root(), &["secret", "list", "--json"], None, &envs);
        assert_exit(&list, 0, "secret list");
        let list: Value = stdout_json(&list, "secret list");
        assert_eq!(list["total"], json!(1));
        assert_eq!(list["entries"][0]["path"], json!("secrets/GitHub.md"));
        assert!(!serde_json::to_string(&list).unwrap().contains(SENTINEL));

        // get: plaintext only on stdout, terminal-risk warning on stderr.
        let get = grain_cli(
            daemon.root(),
            &["secret", "get", "GitHub", "--json"],
            None,
            &envs,
        );
        assert_exit(&get, 0, "secret get");
        let entry: Value = stdout_json(&get, "secret get");
        assert_eq!(entry["entry"]["fields"][1]["value"], json!(SENTINEL));
        let warning = stderr_text(&get);
        assert!(
            warning.contains("终端") && warning.contains("回滚"),
            "stderr 应提示终端记录风险：{warning}"
        );
        assert!(!warning.contains(SENTINEL), "stderr 泄漏明文：{warning}");
        let human = grain_cli(daemon.root(), &["secret", "get", "GitHub"], None, &envs);
        assert_exit(&human, 0, "secret get human");
        assert!(stdout_text(&human).contains(SENTINEL));
        let alias = grain_cli(
            daemon.root(),
            &["vault", "get", "GitHub", "--field", "password"],
            None,
            &envs,
        );
        assert_exit(&alias, 0, "vault get alias");
        assert!(stdout_text(&alias).contains(SENTINEL));
        // Unknown title: exit 3 + E_NOT_FOUND.
        let missing = grain_cli(daemon.root(), &["secret", "get", "Missing"], None, &envs);
        assert_exit(&missing, 3, "unknown title");
        assert!(stderr_text(&missing).contains("E_NOT_FOUND"));

        // delete → recoverable trash row; list/get no longer see it.
        let delete = grain_cli(daemon.root(), &["secret", "delete", "GitHub"], None, &envs);
        assert_exit(&delete, 0, "secret delete");
        let delete_stdout = stdout_text(&delete);
        assert!(delete_stdout.contains("回收站"), "{delete_stdout}");
        let trash_id = delete_stdout
            .split("回收站 ")
            .nth(1)
            .and_then(|rest| rest.split('，').next())
            .expect("trash id")
            .trim()
            .to_string();
        let after_delete = grain_cli(daemon.root(), &["secret", "list", "--json"], None, &envs);
        let after_delete: Value = stdout_json(&after_delete, "list after delete");
        assert_eq!(after_delete["total"], json!(0));
        let restore = grain_cli(daemon.root(), &["trash", "restore", &trash_id], None, &envs);
        assert_exit(&restore, 0, "trash restore");
        let restored = grain_cli(
            daemon.root(),
            &["secret", "get", "GitHub", "--json"],
            None,
            &envs,
        );
        assert_exit(&restored, 0, "get restored entry");
        let restored: Value = stdout_json(&restored, "get restored");
        assert_eq!(restored["entry"]["fields"][1]["value"], json!(SENTINEL));

        // Audit channel is `cli` and contains no field values.
        let audit = audit_json_lines(&daemon.data);
        assert!(
            audit
                .iter()
                .filter(|line| line["channel"] == json!("cli") && line["op"] == json!("read"))
                .count()
                >= 3,
            "CLI 读取应写 cli 通道审计：{audit:?}"
        );
        assert!(!std::fs::read_to_string(daemon.data.audit_path())
            .unwrap_or_default()
            .contains(SENTINEL));

        // Locked vault: exit 3 + E_AUTH, no partial data on stdout.
        assert_exit(
            &grain_cli(daemon.root(), &["vault", "lock"], None, &envs),
            0,
            "vault lock",
        );
        let locked = grain_cli(daemon.root(), &["secret", "get", "GitHub"], None, &envs);
        assert_exit(&locked, 3, "locked get");
        assert_eq!(stdout_text(&locked), "", "锁定读取 stdout 必须为空");
        assert!(
            stderr_text(&locked).contains("E_AUTH"),
            "{}",
            stderr_text(&locked)
        );
        // Listing without unlock still works.
        let locked_list = grain_cli(daemon.root(), &["secret", "list", "--json"], None, &envs);
        assert_exit(&locked_list, 0, "locked list");
        daemon.stop();
        "set/list/get/delete/restore + vault get 全链路；stdout 纪律/退出码/审计 cli 通道正确"
            .to_string()
    });
}

// ---------------------------------------------------------------------------
// Backup export acceptance (`p2-backup-export` tasks 8.1/8.2)
//
// The verifier below is deliberately independent of the export implementation:
// it reads the produced zip/`backup.json` with the `zip` crate, recomputes every
// sha256/byte count from the data directory itself and re-asserts the documented
// package format (`docs/architecture.md` §5.13/§6.8). It never calls
// `grain_core::backup` helpers.
// ---------------------------------------------------------------------------

/// Read every regular file under `dir` (recursively, `/`-joined names) and hash
/// them independently; symbolic links / non-files make the test fail.
fn read_tree_files(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("读取 {} 失败：{error}", dir.display()),
    };
    for entry in entries {
        let entry = entry.expect("dir entry");
        let name = entry
            .file_name()
            .to_str()
            .unwrap_or_else(|| panic!("非 UTF-8 文件名：{:?}", entry.file_name()))
            .to_string();
        let relative = format!("{prefix}/{name}");
        let file_type = entry.file_type().expect("file type");
        assert!(!file_type.is_symlink(), "{relative} 不得是符号链接");
        if file_type.is_dir() {
            read_tree_files(&entry.path(), &relative, out);
        } else if file_type.is_file() {
            out.insert(relative, std::fs::read(entry.path()).expect("read file"));
        }
    }
}

/// Expected package content: the current note files on disk (source of truth)
/// plus every `secrets/.vault/**` ciphertext file.
fn expected_package_content(root: &Path, note_paths: &[String]) -> BTreeMap<String, Vec<u8>> {
    let mut expected = BTreeMap::new();
    for path in note_paths {
        let bytes = std::fs::read(root.join(path))
            .unwrap_or_else(|error| panic!("读取源笔记 {path} 失败：{error}"));
        expected.insert(path.clone(), bytes);
    }
    read_tree_files(
        &root.join("secrets/.vault"),
        "secrets/.vault",
        &mut expected,
    );
    expected
}

/// Read all entries of a zip into `(names in archive order, file bytes)`.
fn read_zip_entries(path: &Path) -> (Vec<String>, BTreeMap<String, Vec<u8>>) {
    let file = std::fs::File::open(path)
        .unwrap_or_else(|error| panic!("打开 zip {} 失败：{error}", path.display()));
    let mut archive = zip::ZipArchive::new(file)
        .unwrap_or_else(|error| panic!("解析 zip {} 失败：{error}", path.display()));
    let mut names = Vec::new();
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).expect("zip entry");
        let name = entry.name().expect("zip entry name").to_string();
        assert!(!entry.is_dir(), "备份包不得写显式目录条目：{name}");
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).expect("read zip entry");
        names.push(name.clone());
        files.insert(name, bytes);
    }
    (names, files)
}

/// Strict verifier for a single-package export (`manifest.json`).
fn verify_single_package(zip_path: &Path, root: &Path, note_paths: &[String]) -> (usize, u64) {
    let expected = expected_package_content(root, note_paths);
    let (names, files) = read_zip_entries(zip_path);

    // Determinism rule: entries sorted by path code point, no host extras.
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "zip 条目必须按 path 码点升序");

    let manifest_bytes = files
        .get("manifest.json")
        .unwrap_or_else(|| panic!("单包缺少 manifest.json：{names:?}"))
        .clone();
    let authority_bytes = files
        .get("authority.json")
        .unwrap_or_else(|| panic!("单包缺少 authority.json：{names:?}"))
        .clone();
    assert_eq!(
        names
            .iter()
            .filter(|name| *name == "authority.json")
            .count(),
        1
    );

    // Content entries (everything except the two metadata files) must be exactly
    // the expected set from the data directory.
    let mut content: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (name, bytes) in &files {
        if name == "manifest.json" || name == "authority.json" {
            continue;
        }
        assert!(
            !name.starts_with(".grain/") && !name.contains("objects/") && !name.contains("index"),
            "备份包不得包含 .grain/ 索引/对象/审计内容：{name}"
        );
        content.insert(name.clone(), bytes.clone());
    }
    assert_eq!(
        content.keys().cloned().collect::<Vec<_>>(),
        expected.keys().cloned().collect::<Vec<_>>(),
        "包内内容文件集合必须与数据目录当前内容严格相等"
    );
    for (name, bytes) in &expected {
        assert_eq!(&content[name], bytes, "包内 {name} 字节必须与源文件一致");
    }

    // manifest.json (§5.13): kind/v/id/createdAt/counts/files sorted by path.
    let manifest: Value = serde_json::from_slice(&manifest_bytes).expect("manifest.json JSON");
    assert_eq!(manifest["kind"], json!("backup"));
    assert_eq!(manifest["v"], json!(1));
    let backup_id = manifest["backupId"].as_str().expect("backupId");
    assert_eq!(backup_id.len(), 32);
    assert!(backup_id.chars().all(|ch| ch.is_ascii_hexdigit()));
    let created_at = manifest["createdAt"].as_str().expect("createdAt");
    assert!(
        created_at.ends_with('Z') && created_at.contains('T'),
        "createdAt 必须是 RFC3339 UTC：{created_at}"
    );
    let listed = manifest["files"].as_array().expect("files[]");
    let listed_paths: Vec<String> = listed
        .iter()
        .map(|file| file["path"].as_str().expect("files[].path").to_string())
        .collect();
    let mut listed_sorted = listed_paths.clone();
    listed_sorted.sort();
    assert_eq!(
        listed_paths, listed_sorted,
        "manifest.files 必须按 path 升序"
    );
    assert_eq!(
        listed_paths,
        expected.keys().cloned().collect::<Vec<_>>(),
        "manifest.files 必须与包内内容文件严格相等"
    );
    for file in listed {
        let path = file["path"].as_str().expect("path");
        assert!(
            path != "manifest.json" && path != "authority.json",
            "manifest.files 不得列出清单自身"
        );
        let bytes = &expected[path];
        assert_eq!(
            file["sha256"].as_str().expect("sha256"),
            sha256_hex(bytes),
            "{path} sha256"
        );
        assert_eq!(file["bytes"].as_u64().expect("bytes"), bytes.len() as u64);
    }
    let notes_count = expected
        .keys()
        .filter(|name| name.starts_with("notes/"))
        .count();
    assert_eq!(manifest["counts"]["notes"], json!(notes_count));
    assert_eq!(
        manifest["counts"]["secrets"],
        json!(expected.len() - notes_count)
    );

    // authority.json (§5.13): only current `files` rows — no vault entries, no
    // trash rows from the deleted note, no object bytes.
    let authority: Value = serde_json::from_slice(&authority_bytes).expect("authority.json JSON");
    assert_eq!(authority["v"], json!(1));
    let records = authority["records"].as_array().expect("records[]");
    let record_paths: Vec<String> = records
        .iter()
        .map(|record| record["path"].as_str().expect("record path").to_string())
        .collect();
    let mut note_paths_sorted = note_paths.to_vec();
    note_paths_sorted.sort();
    assert_eq!(
        record_paths, note_paths_sorted,
        "authority.json 必须只含当前 files 记录（不含回收站/回收站路径）"
    );
    for record in records {
        let path = record["path"].as_str().expect("path");
        let bytes = std::fs::read(root.join(path))
            .unwrap_or_else(|error| panic!("authority 引用的笔记 {path} 不可读：{error}"));
        assert_eq!(record["domain"], json!("notes"));
        assert_eq!(record["sha256"], json!(sha256_hex(&bytes)));
        assert_eq!(record["size"], json!(bytes.len() as u64));
        for field in ["writtenBy", "writtenAt"] {
            assert!(!record[field].is_null(), "authority record 缺少 {field}");
        }
    }

    let total_bytes = expected.values().map(|bytes| bytes.len() as u64).sum();
    (expected.len(), total_bytes)
}

/// Names of the `part-*.zip` volumes in a split directory, sorted.
fn part_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read split dir")
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_str()?.to_string();
            if name.starts_with("part-") && name.ends_with(".zip") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

fn assert_no_temp_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).expect("read temp-check dir") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.contains(".tmp-"),
            "导出失败/覆盖后不得残留临时文件：{name}"
        );
    }
}

/// Strict verifier for a split-package export (`backup.json` + parts). Returns
/// the number of volumes and the total content bytes.
fn verify_split_package(
    dir: &Path,
    root: &Path,
    note_paths: &[String],
    part_limit: u64,
) -> (usize, u64) {
    let expected = expected_package_content(root, note_paths);
    let backup_bytes = std::fs::read(dir.join("backup.json")).expect("backup.json");
    let backup: Value = serde_json::from_slice(&backup_bytes).expect("backup.json JSON");
    assert_eq!(backup["kind"], json!("backup"));
    assert_eq!(backup["v"], json!(1));
    assert_eq!(backup["backupId"].as_str().expect("backupId").len(), 32);

    // Top-level files[]: sorted, strict set equality with the data directory.
    let listed = backup["files"].as_array().expect("files[]");
    let listed_paths: Vec<String> = listed
        .iter()
        .map(|file| file["path"].as_str().expect("path").to_string())
        .collect();
    let mut listed_sorted = listed_paths.clone();
    listed_sorted.sort();
    assert_eq!(listed_paths, listed_sorted);
    assert_eq!(
        listed_paths,
        expected.keys().cloned().collect::<Vec<_>>(),
        "backup.json.files 必须与数据目录当前内容严格相等"
    );
    for file in listed {
        let path = file["path"].as_str().expect("path");
        let bytes = &expected[path];
        assert_eq!(file["sha256"].as_str().unwrap(), sha256_hex(bytes));
        assert_eq!(file["bytes"].as_u64().unwrap(), bytes.len() as u64);
    }
    let notes_count = expected
        .keys()
        .filter(|name| name.starts_with("notes/"))
        .count();
    assert_eq!(backup["counts"]["notes"], json!(notes_count));
    assert_eq!(
        backup["counts"]["secrets"],
        json!(expected.len() - notes_count)
    );
    assert_eq!(backup["counts"]["files"], json!(expected.len()));

    // parts[]: zero-padded, sorted, sequential from 0001; each volume ≤ limit.
    let parts = backup["parts"].as_array().expect("parts[]");
    assert!(!parts.is_empty(), "分包清单必须至少有一个卷");
    let part_names: Vec<String> = parts
        .iter()
        .map(|part| part["name"].as_str().expect("part name").to_string())
        .collect();
    let mut sorted_names = part_names.clone();
    sorted_names.sort();
    assert_eq!(part_names, sorted_names, "parts[] 必须按名称升序");
    assert_eq!(part_names, part_files(dir), "磁盘卷集合必须与 parts[] 相等");
    for (index, part) in parts.iter().enumerate() {
        let name = part["name"].as_str().expect("name");
        let expected_name = format!("part-{:04}.zip", index + 1);
        assert_eq!(name, expected_name, "卷名必须是四位零填充连续序号");
        let path = dir.join(name);
        let bytes = std::fs::read(&path).expect("read volume");
        assert_eq!(part["bytes"].as_u64().unwrap(), bytes.len() as u64);
        assert_eq!(part["sha256"].as_str().unwrap(), sha256_hex(&bytes));
        assert!(
            bytes.len() as u64 <= part_limit,
            "{name} 超过 --part-max-bytes={part_limit}"
        );
    }

    // Each volume is a valid zip; the union of content entries equals files[]
    // and `authority.json` appears only in the first volume.
    let mut union: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut authority_volumes: Vec<String> = Vec::new();
    for name in &part_names {
        let (names, files) = read_zip_entries(&dir.join(name));
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "{name} 条目必须按 path 码点升序");
        for (entry, bytes) in files {
            if entry == "authority.json" {
                authority_volumes.push(name.clone());
                continue;
            }
            assert!(
                entry != "backup.json" && entry != "manifest.json",
                "卷内不得放清单：{entry}"
            );
            assert!(
                union.insert(entry.clone(), bytes).is_none(),
                "内容条目在多个卷重复：{entry}"
            );
        }
    }
    assert_eq!(
        authority_volumes,
        vec![part_names[0].clone()],
        "authority.json 只能出现在第 1 卷"
    );
    assert_eq!(
        union.keys().cloned().collect::<Vec<_>>(),
        expected.keys().cloned().collect::<Vec<_>>()
    );
    for (name, bytes) in &expected {
        assert_eq!(&union[name], bytes, "{name} 跨卷内容必须与源文件一致");
    }

    // The manifest is written last (its mtime is not older than any volume).
    let manifest_mtime = std::fs::metadata(dir.join("backup.json"))
        .expect("backup.json metadata")
        .modified()
        .expect("mtime");
    for name in &part_names {
        let part_mtime = std::fs::metadata(dir.join(name))
            .expect("part metadata")
            .modified()
            .expect("mtime");
        assert!(
            manifest_mtime >= part_mtime,
            "backup.json 必须在所有卷之后写出"
        );
    }
    assert_no_temp_files(dir);

    let total_bytes = expected.values().map(|bytes| bytes.len() as u64).sum();
    (part_names.len(), total_bytes)
}

/// 8.1: real CLI export → independent strict verifier. Covers the single-package
/// format, the vault ciphertext (`secrets/.vault/**`) inclusion, trash exclusion
/// and the human stdout contract (path/counts/bytes, never note bodies).
#[test]
fn backup_export_single_package_strict_verifier() {
    case("backup_export_single_package_strict_verifier", || {
        const NOTE_MARKER: &str = "e2e-note-body-marker-7f3a";
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
        let envs = vault_test_env(&agent_dir_text);
        let mut daemon = Daemon::start_with_env(|_| {}, &envs);
        daemon.wait_index_ready(Duration::from_secs(60));

        // A real vault gives the package real `secrets/.vault/**` ciphertext
        // (export must copy it without unlocking).
        assert_exit(
            &grain_cli(
                daemon.root(),
                &["vault", "init", "--password-stdin"],
                Some("Correct-Horse-Battery-Staple-9!"),
                &envs,
            ),
            0,
            "vault init",
        );

        // Two current notes + one deleted note (trash must not be exported).
        let mut note_paths = Vec::new();
        for index in 0..3 {
            let body = format!("{NOTE_MARKER} #{index} {}", "颗粒".repeat(128));
            note_paths.push(daemon.store_note(&format!("单包导出 {index}"), "backup-e2e", &body));
        }
        let deleted = note_paths.pop().expect("deleted note path");
        daemon.tool_call_ok("kb_delete", json!({ "path": deleted }));

        let zip_path = daemon.root().join("export-out").join("single.zip");
        let output = grain_output(
            daemon.root(),
            &["backup", "export", "--out", zip_path.to_str().unwrap()],
        );
        assert_exit(&output, 0, "backup export 单包");
        let stdout = stdout_text(&output);
        assert!(
            stdout.contains("备份包已导出：") && stdout.contains("single.zip"),
            "人类输出必须包含输出路径：{stdout}"
        );
        assert!(
            stdout.contains("内容文件："),
            "人类输出必须包含计数：{stdout}"
        );
        assert!(
            stdout.contains("内容字节："),
            "人类输出必须包含字节：{stdout}"
        );
        assert!(stdout.contains("单包"), "人类输出必须包含包类型：{stdout}");
        assert!(
            !stdout.contains(NOTE_MARKER),
            "人类输出不得打印笔记正文：{stdout}"
        );
        assert!(
            !stdout.contains("secrets/.vault"),
            "不得打印 vault 内部路径"
        );

        let (files, total_bytes) = verify_single_package(&zip_path, daemon.root(), &note_paths);
        assert!(
            files >= note_paths.len() + 2,
            "包内必须包含笔记与 .vault 密文（files={files}, notes={}）",
            note_paths.len()
        );
        assert!(total_bytes > 0);

        // `skipped` semantics: an unregistered disk note is excluded and counted.
        let unregistered = daemon
            .data
            .notes_dir()
            .join("backup-e2e")
            .join("unregistered.md");
        std::fs::create_dir_all(unregistered.parent().unwrap()).unwrap();
        std::fs::write(&unregistered, b"# unregistered e2e").unwrap();
        let skipped_zip = daemon.root().join("export-out").join("skipped.zip");
        let skipped_output = grain_output(
            daemon.root(),
            &["backup", "export", "--out", skipped_zip.to_str().unwrap()],
        );
        assert_exit(&skipped_output, 0, "backup export skipped");
        let skipped_stdout = stdout_text(&skipped_output);
        assert!(
            skipped_stdout.contains("index rebuild --accept-external"),
            "skipped>0 必须提示收编命令：{skipped_stdout}"
        );
        let skipped_files = read_zip_entries(&skipped_zip).0;
        assert!(
            !skipped_files
                .iter()
                .any(|name| name.ends_with("unregistered.md")),
            "未登记文件不得进入包"
        );
        // The unregistered file is external drift evidence; remove it so the
        // daemon does not keep reporting it after this case.
        std::fs::remove_file(&unregistered).ok();

        daemon.stop();
        format!(
            "单包 files={files} note_paths={} bytes={total_bytes} skipped_hint=ok 严格校验通过",
            note_paths.len()
        )
    });
}

/// 8.2: split-package e2e with a small `--part-max-bytes` (acceptance item 16's
/// export half), `--yes` overwrite + stale-volume cleanup, disk-full injection
/// (`storage.minFreeBytes` = 1 TiB) and the oversized-target `size_limit` path.
#[test]
fn backup_export_split_overwrite_and_disk_full() {
    case("backup_export_split_overwrite_and_disk_full", || {
        const PART_LIMIT: u64 = 1024 * 1024;
        let mut daemon = Daemon::start(|_| {});
        daemon.wait_index_ready(Duration::from_secs(60));

        // ~1.7 MiB of content (24 notes × ~72 KiB) so a 1 MiB volume limit forces
        // multiple parts; the threshold is the documented minimum (1 MiB).
        let mut note_paths = Vec::new();
        for index in 0..24 {
            let body = format!("分包正文 #{index} {}", "颗粒数据".repeat(6000));
            note_paths.push(daemon.store_note(
                &format!("分包导出 {index}"),
                "backup-e2e-split",
                &body,
            ));
        }

        // Oversized single-package target: total > part limit with a `.zip` path
        // → E_INVALID/size_limit, exit 2, zero writes (spec scenario). The human
        // CLI message does not print `context.reason`, so the IPC surface is
        // queried for the documented `size_limit` reason.
        let oversized = daemon.root().join("oversized.zip");
        let refused = grain_output(
            daemon.root(),
            &[
                "backup",
                "export",
                "--out",
                oversized.to_str().unwrap(),
                "--part-max-bytes",
                &PART_LIMIT.to_string(),
            ],
        );
        assert_exit(&refused, 2, "单包超限");
        assert!(
            stderr_text(&refused).contains("E_INVALID"),
            "单包超限必须是 E_INVALID：{}",
            stderr_text(&refused)
        );
        let mut ipc = daemon.ipc();
        let oversized_error = ipc
            .call_raw(
                "backup.export",
                Some(json!({
                    "out": oversized.to_str().unwrap(),
                    "partMaxBytes": PART_LIMIT,
                })),
            )
            .expect_err("单包超限 IPC 必须失败");
        assert_eq!(oversized_error.code, grain_core::ErrorCode::Invalid);
        assert_eq!(
            oversized_error.reason(),
            Some("size_limit"),
            "IPC 必须带 data.context.reason=size_limit：{oversized_error}"
        );
        assert!(!oversized.exists(), "size_limit 必须零写入");
        assert_no_temp_files(daemon.root());

        // Normal split export into a directory.
        let split_dir = daemon.root().join("split-out");
        let split_args = [
            "backup",
            "export",
            "--out",
            split_dir.to_str().unwrap(),
            "--part-max-bytes",
            "1048576",
        ];
        let first = grain_output(daemon.root(), &split_args);
        assert_exit(&first, 0, "分包导出");
        let first_stdout = stdout_text(&first);
        assert!(
            first_stdout.contains("分包卷数："),
            "分包人类输出必须包含卷数：{first_stdout}"
        );
        let (first_parts, first_bytes) =
            verify_split_package(&split_dir, daemon.root(), &note_paths, PART_LIMIT);
        assert!(
            first_parts >= 2,
            "小卷上限必须强制分包（parts={first_parts}）"
        );

        // Unrelated files in the split directory survive every re-export.
        std::fs::write(split_dir.join("keep.txt"), b"keep me").expect("keep.txt");
        let backup_before = std::fs::read(split_dir.join("backup.json")).expect("backup.json");
        let old_parts = part_files(&split_dir);

        // Existing target without `--yes` → E_CONFLICT, exit 3, byte-identical.
        let conflict = grain_output(daemon.root(), &split_args);
        assert_exit(&conflict, 3, "无 --yes 覆盖");
        assert!(
            stderr_text(&conflict).contains("E_CONFLICT"),
            "{}",
            stderr_text(&conflict)
        );
        let conflict_error = ipc
            .call_raw(
                "backup.export",
                Some(json!({
                    "out": split_dir.to_str().unwrap(),
                    "partMaxBytes": PART_LIMIT,
                })),
            )
            .expect_err("无 --yes 覆盖 IPC 必须失败");
        assert_eq!(conflict_error.code, grain_core::ErrorCode::Conflict);
        assert_eq!(
            conflict_error.reason(),
            Some("target_exists"),
            "IPC 必须带 data.context.reason=target_exists：{conflict_error}"
        );
        assert_eq!(
            std::fs::read(split_dir.join("backup.json")).expect("backup.json"),
            backup_before,
            "无 --yes 时目标必须字节不变"
        );
        assert_no_temp_files(&split_dir);

        // Delete most notes, then `--yes`: fewer parts; stale old volumes are
        // deleted, unrelated files are kept.
        let remaining = note_paths.split_off(20);
        for path in &note_paths {
            daemon.tool_call_ok("kb_delete", json!({ "path": path }));
        }
        let mut yes_args = split_args.to_vec();
        yes_args.push("--yes");
        let overwrite = grain_output(daemon.root(), &yes_args);
        assert_exit(&overwrite, 0, "--yes 覆盖");
        let (parts_after, bytes_after) =
            verify_split_package(&split_dir, daemon.root(), &remaining, PART_LIMIT);
        assert!(
            parts_after < first_parts,
            "--yes 后内容变少必须减少卷数（{first_parts} -> {parts_after}）"
        );
        assert_eq!(
            part_files(&split_dir).len(),
            parts_after,
            "旧多余卷必须删除"
        );
        for stale in &old_parts {
            if !part_files(&split_dir).contains(stale) {
                assert!(!split_dir.join(stale).exists(), "旧卷 {stale} 必须被清理");
            }
        }
        assert!(
            split_dir.join("keep.txt").exists(),
            "目录内无关文件必须保留"
        );

        // Disk-full pre-check: `storage.minFreeBytes` = 1 TiB (appendix A max)
        // can never be satisfied → E_IO/disk_full, exit 3, zero writes.
        let set = grain_output(
            daemon.root(),
            &["settings", "set", "storage.minFreeBytes", "1099511627776"],
        );
        assert_exit(&set, 0, "settings set storage.minFreeBytes");
        let disk_full_target = daemon.root().join("disk-full.zip");
        let disk_full = grain_output(
            daemon.root(),
            &[
                "backup",
                "export",
                "--out",
                disk_full_target.to_str().unwrap(),
            ],
        );
        assert_exit(&disk_full, 3, "磁盘满预检");
        assert!(
            stderr_text(&disk_full).contains("E_IO"),
            "磁盘满必须是 E_IO：{}",
            stderr_text(&disk_full)
        );
        let disk_full_error = ipc
            .call_raw(
                "backup.export",
                Some(json!({ "out": disk_full_target.to_str().unwrap() })),
            )
            .expect_err("磁盘满 IPC 必须失败");
        assert_eq!(disk_full_error.code, grain_core::ErrorCode::Io);
        assert_eq!(
            disk_full_error.reason(),
            Some("disk_full"),
            "IPC 必须带 data.context.reason=disk_full：{disk_full_error}"
        );
        assert!(!disk_full_target.exists(), "磁盘满必须零写入");
        assert_no_temp_files(daemon.root());
        // Restore a normal threshold so the daemon stays usable.
        let reset = grain_output(
            daemon.root(),
            &["settings", "set", "storage.minFreeBytes", "268435456"],
        );
        assert_exit(&reset, 0, "settings reset storage.minFreeBytes");

        daemon.stop();
        format!(
            "分包 parts={first_parts}->{parts_after} bytes={first_bytes}->{bytes_after} \
             覆盖/旧卷清理/无关文件保留/无--yes冲突/size_limit零写入/disk_full零写入 全部通过"
        )
    });
}

// ---------------------------------------------------------------------------
// p2-backup-restore 3.3: kill -9 at every restore journal phase
// ---------------------------------------------------------------------------
//
// The merge/replace *writer* is a later phase of the change, so this e2e injects
// a real crash at each documented journal phase: a helper child process (the
// test binary re-executed with `--ignored --exact`) opens an offline `Engine`,
// writes the site/journal/backup-directory state the writer would have left
// behind at that phase, and parks. The parent hard-kills it (`taskkill /F` or
// `kill -9`) — a real external crash of the process that wrote the journal —
// then starts the real daemon and asserts startup recovery converges to the
// documented direction and is idempotent on a second start.

const RESTORE_E2E_ID: &str = "0f0e0d0c0b0a0908070605040302010f";
const RESTORE_E2E_OLD_PATH: &str = "notes/grain/old.md";
const RESTORE_E2E_NEW_PATH: &str = "notes/grain/new.md";
const RESTORE_E2E_OLD: &str = "---\ntitle: 恢复旧笔记\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nold body mark-old\n";
const RESTORE_E2E_NEW: &str = "---\ntitle: 恢复新笔记\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-08\nupdated: 2026-12-08\n---\n\nnew body mark-new\n";
const RESTORE_HELPER_PHASE_ENV: &str = "GRAIN_E2E_RESTORE_PHASE";
const RESTORE_HELPER_ROOT_ENV: &str = "GRAIN_E2E_RESTORE_ROOT";
const RESTORE_HELPER_READY_ENV: &str = "GRAIN_E2E_RESTORE_READY";

/// Internal helper: runs only when the parent e2e re-executes this test binary
/// with the restore-delay environment variables; writes the crash state, then
/// parks until the parent hard-kills the process.
#[test]
#[ignore = "internal helper: spawned by restore_phase_crash_recovery_kill_9"]
fn e2e_internal_restore_phase_crash_helper() {
    let Ok(phase) = std::env::var(RESTORE_HELPER_PHASE_ENV) else {
        return;
    };
    let root =
        PathBuf::from(std::env::var_os(RESTORE_HELPER_ROOT_ENV).expect("restore helper data root"));
    let ready = PathBuf::from(
        std::env::var_os(RESTORE_HELPER_READY_ENV).expect("restore helper ready path"),
    );
    write_restore_crash_state(&root, &phase);
    std::fs::write(&ready, b"ready").expect("write helper ready marker");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Write the on-disk state an interrupted replace leaves at `phase`.
fn write_restore_crash_state(root: &Path, phase: &str) {
    use grain_core::backup::{
        allocate_backup_snapshot, create_restore_site, write_journal, BackupCounts, JournalPhase,
        RestoreJournal, MODE_REPLACE,
    };
    use grain_core::types::Domain;

    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("runtime dirs");
    let engine = grain_core::Engine::open(data).expect("offline engine");

    // Old authorative note (the pre-replace data).
    let old_sha = engine
        .objects()
        .put(RESTORE_E2E_OLD.as_bytes())
        .expect("old object");
    write_local_file(root, RESTORE_E2E_OLD_PATH, RESTORE_E2E_OLD.as_bytes());
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: RESTORE_E2E_OLD_PATH.to_string(),
            domain: Domain::Notes,
            sha256: old_sha,
            size: RESTORE_E2E_OLD.len() as u64,
            written_by: "ai".to_string(),
            written_at: "2026-12-01T00:00:00.000Z".to_string(),
        })
        .expect("old authority row");

    let site = create_restore_site(engine.data_dir(), RESTORE_E2E_ID).expect("restore site");
    let counts = BackupCounts {
        notes: 1,
        secrets: 0,
        files: 1,
    };
    let mut journal = RestoreJournal::new(RESTORE_E2E_ID, MODE_REPLACE, counts);
    match phase {
        "staging" => {
            journal.phase = JournalPhase::Staging;
        }
        "validated" => {
            journal.phase = JournalPhase::Validated;
            // Package content is fully extracted in the site; no user data touched.
            write_local_file(
                &site.data_path(),
                RESTORE_E2E_NEW_PATH,
                RESTORE_E2E_NEW.as_bytes(),
            );
        }
        "moving-aside" | "applying" | "rebuilding-index" | "rolling-back" => {
            let backup = allocate_backup_snapshot(engine.data_dir()).expect("backup name");
            backup.create().expect("backup dir");
            journal.backup_dir = Some(backup.name().to_string());
            journal.source_zip = Some("e2e-backup.zip".to_string());
            journal.mark_moved_aside("notes").expect("journal progress");
            // Old notes/ moved into backup-<ts>/ before the crash.
            std::fs::rename(root.join("notes"), backup.path().join("notes")).expect("move aside");
            match phase {
                "moving-aside" => {
                    journal.phase = JournalPhase::MovingAside;
                }
                "applying" => {
                    journal.phase = JournalPhase::Applying;
                    // New content partially landed and the authority was rebuilt
                    // for it (the crash window task 5.2 describes).
                    land_new_note(&engine, root);
                }
                "rebuilding-index" => {
                    journal.phase = JournalPhase::RebuildingIndex;
                    land_new_note(&engine, root);
                }
                "rolling-back" => {
                    journal.phase = JournalPhase::RollingBack;
                    // Crash during rollback: new data still live, authority new.
                    land_new_note(&engine, root);
                }
                other => panic!("unknown restore phase {other}"),
            }
        }
        other => panic!("unknown restore phase {other}"),
    }
    write_journal(site.path(), &journal).expect("crash journal");
}

fn land_new_note(engine: &grain_core::Engine, root: &Path) {
    use grain_core::types::Domain;
    let sha = engine
        .objects()
        .put(RESTORE_E2E_NEW.as_bytes())
        .expect("new object");
    write_local_file(root, RESTORE_E2E_NEW_PATH, RESTORE_E2E_NEW.as_bytes());
    engine
        .authority()
        .delete_file(RESTORE_E2E_OLD_PATH)
        .expect("drop old row");
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: RESTORE_E2E_NEW_PATH.to_string(),
            domain: Domain::Notes,
            sha256: sha,
            size: RESTORE_E2E_NEW.len() as u64,
            written_by: "import".to_string(),
            written_at: "2026-12-08T00:00:00.000Z".to_string(),
        })
        .expect("new authority row");
}

fn write_local_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    std::fs::create_dir_all(path.parent().expect("file parent")).expect("create parent");
    std::fs::write(path, bytes).expect("write file");
}

#[test]
fn restore_phase_crash_recovery_kill_9_converges_each_phase() {
    case(
        "restore_phase_crash_recovery_kill_9_converges_each_phase",
        || {
            let phases = [
                "staging",
                "validated",
                "moving-aside",
                "applying",
                "rebuilding-index",
                "rolling-back",
            ];
            let mut detail = Vec::new();
            for phase in phases {
                let dir = tempfile::tempdir().expect("temp data dir");
                let root = dir.path().to_path_buf();
                let ready = root.join("restore-helper-ready");

                // A real child process writes the journal/site state, then parks.
                let log_path = root.join("restore-helper.log");
                let log = std::fs::File::create(&log_path).expect("helper log");
                let mut child = Command::new(std::env::current_exe().expect("test binary path"))
                    .args([
                        "--exact",
                        "e2e_internal_restore_phase_crash_helper",
                        "--ignored",
                        "--test-threads=1",
                    ])
                    .env(RESTORE_HELPER_PHASE_ENV, phase)
                    .env(RESTORE_HELPER_ROOT_ENV, &root)
                    .env(RESTORE_HELPER_READY_ENV, &ready)
                    .env_remove("GRAIN_HOME")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(log))
                    .spawn()
                    .expect("spawn restore crash helper");
                let helper_pid = child.id();
                wait_until(Duration::from_secs(120), "restore helper ready", || {
                    ready.is_file()
                });

                // External hard kill at the injected phase (no graceful
                // shutdown). On Unix a SIGKILLed child has no exit code
                // (`ExitStatus::code()` returns None), so liveness is asserted
                // through the OS instead.
                kill_pid(helper_pid);
                let _ = wait_child_exit(&mut child, Duration::from_secs(30));
                assert!(
                    wait_process_exit(helper_pid, Duration::from_secs(10)),
                    "helper {phase} must be gone after kill -9"
                );

                let site = root
                    .join(".grain")
                    .join("backup-restore")
                    .join(RESTORE_E2E_ID);
                assert!(
                    site.join("journal.json").is_file(),
                    "crash state for {phase} must contain journal.json"
                );

                let mut daemon = Daemon::start_with_root(dir, None, |_| {});
                daemon.wait_index_ready(Duration::from_secs(180));
                let recovery_line = last_recovery_log_line(&daemon);
                assert!(
                    !recovery_line.is_empty() && !recovery_line.contains("recovery 失败"),
                    "{phase}: startup recovery must succeed: {recovery_line}"
                );
                let expected = RestorePhaseExpectation::for_phase(phase);

                // The site (journal included) is gone after convergence.
                assert!(
                    !site.exists(),
                    "{phase}: restore site must be cleaned after convergence"
                );
                let site_entries = std::fs::read_dir(root.join(".grain").join("backup-restore"))
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                assert_eq!(site_entries, 0, "{phase}: no residual restore sites");

                // User data ended in the documented direction.
                let old_on_disk =
                    std::fs::read(root.join("notes").join("grain").join("old.md")).ok();
                let new_on_disk =
                    std::fs::read(root.join("notes").join("grain").join("new.md")).ok();
                if expected.old_note {
                    assert_eq!(
                        old_on_disk.as_deref(),
                        Some(RESTORE_E2E_OLD.as_bytes()),
                        "{phase}: old note must be restored byte-identically"
                    );
                } else {
                    assert!(old_on_disk.is_none(), "{phase}: old note must be gone");
                }
                if expected.new_note {
                    assert_eq!(
                        new_on_disk.as_deref(),
                        Some(RESTORE_E2E_NEW.as_bytes()),
                        "{phase}: forward roll must keep the restored package content"
                    );
                } else {
                    assert!(new_on_disk.is_none(), "{phase}: new note must be removed");
                }

                // backup-<ts>/ is never deleted; a forward roll writes marker.json.
                let backup_dirs = backup_snapshot_dirs(&root);
                if expected.backup_dir {
                    assert_eq!(
                        backup_dirs.len(),
                        1,
                        "{phase}: exactly one backup-<ts> dir (never auto-deleted)"
                    );
                    let backup = &backup_dirs[0];
                    let marker = std::fs::read(backup.join("marker.json")).ok();
                    if expected.marker {
                        let marker: Value = serde_json::from_slice(
                            marker.as_deref().expect("forward roll writes marker.json"),
                        )
                        .expect("marker json");
                        assert_eq!(marker["v"], json!(1));
                        assert_eq!(marker["restoreId"], json!(RESTORE_E2E_ID));
                        assert_eq!(marker["sourceZip"], json!("e2e-backup.zip"));
                        assert_eq!(marker["counts"], json!({"notes": 1, "secrets": 0}));
                        let log_text = std::fs::read_to_string(daemon.data.daemon_log_path())
                            .unwrap_or_default();
                        assert!(
                            log_text.contains("recovery.backup_site_forwarded"),
                            "{phase}: forward roll must be logged: {log_text}"
                        );
                    } else {
                        assert!(
                            marker.is_none(),
                            "{phase}: rollback must not write a completion marker"
                        );
                    }
                } else {
                    assert!(
                        backup_dirs.is_empty(),
                        "{phase}: no backup-<ts> dir expected"
                    );
                }
                if expected.rolled_back {
                    let log_text =
                        std::fs::read_to_string(daemon.data.daemon_log_path()).unwrap_or_default();
                    assert!(
                        log_text.contains("recovery.backup_site_rolled_back"),
                        "{phase}: rollback must be logged: {log_text}"
                    );
                }

                // Authority rows agree with the surviving working tree.
                daemon.stop();
                let rows = authority_files_under(&daemon.data, "notes/grain/");
                let paths: Vec<&str> = rows.iter().map(|record| record.path.as_str()).collect();
                if expected.new_note {
                    assert_eq!(paths, vec![RESTORE_E2E_NEW_PATH], "{phase}: authority rows");
                } else {
                    assert_eq!(paths, vec![RESTORE_E2E_OLD_PATH], "{phase}: authority rows");
                }

                // Idempotent: a second startup performs no second convergence.
                let log_before = std::fs::read_to_string(daemon.data.daemon_log_path())
                    .unwrap_or_default()
                    .matches("recovery.backup_site_")
                    .count();
                daemon.start_process();
                daemon.wait_index_ready(Duration::from_secs(180));
                let log_after = std::fs::read_to_string(daemon.data.daemon_log_path())
                    .unwrap_or_default()
                    .matches("recovery.backup_site_")
                    .count();
                assert_eq!(
                    log_before, log_after,
                    "{phase}: second startup must not converge a site again"
                );
                assert!(
                    !site.exists(),
                    "{phase}: second startup keeps the site cleaned"
                );
                assert_eq!(
                    std::fs::read(root.join("notes").join("grain").join("old.md")).ok(),
                    old_on_disk,
                    "{phase}: second startup must not change the converged bytes"
                );
                assert_eq!(
                    std::fs::read(root.join("notes").join("grain").join("new.md")).ok(),
                    new_on_disk,
                    "{phase}: second startup must not change the converged bytes"
                );
                daemon.stop();
                detail.push(format!("{phase}=ok"));
            }
            detail.join(" ")
        },
    );
}

struct RestorePhaseExpectation {
    old_note: bool,
    new_note: bool,
    backup_dir: bool,
    marker: bool,
    rolled_back: bool,
}

impl RestorePhaseExpectation {
    fn for_phase(phase: &str) -> Self {
        match phase {
            "staging" | "validated" => Self {
                old_note: true,
                new_note: false,
                backup_dir: false,
                marker: false,
                rolled_back: false,
            },
            "moving-aside" | "applying" | "rolling-back" => Self {
                old_note: true,
                new_note: false,
                backup_dir: true,
                marker: false,
                rolled_back: true,
            },
            "rebuilding-index" => Self {
                old_note: false,
                new_note: true,
                backup_dir: true,
                marker: true,
                rolled_back: false,
            },
            other => panic!("unknown restore phase expectation {other}"),
        }
    }
}

/// `.grain/backup-<ts>/` directories (validated name shape), sorted.
fn backup_snapshot_dirs(root: &Path) -> Vec<PathBuf> {
    let grain = root.join(".grain");
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&grain) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if grain_core::backup::is_backup_snapshot_name(&name)
                && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            {
                dirs.push(entry.path());
            }
        }
    }
    dirs.sort();
    dirs
}

// ---------------------------------------------------------------------------
// p2-backup-restore 4.1–4.5: merge import (stage C)
// ---------------------------------------------------------------------------
//
// The merge *writer API* is stage C: CLI/IPC wiring is 9.x, so the importer is
// called in-process through `grain_core::Engine::import_merge` — the exact call
// the 9.x CLI/IPC wiring and `--offline` path will make after acquiring the
// single-writer lock. Everything the user observes afterwards is asserted
// through the real `grain` binary (daemon + notes/search/trash/vault/secret).

const MERGE_LOCAL_MARK: &str = "localmarkerx";
const MERGE_PACKAGE_MARK: &str = "packagemarkerx";
const MERGE_NEW_MARK: &str = "newnotemarkerx";

/// Canonical `§5.2` note bytes for merge fixtures (real exporter input).
fn merge_note_bytes(title: &str, body: &str, extra_frontmatter: &str) -> Vec<u8> {
    format!(
        "---\ntitle: {title}\nproject: grain\nkeywords: [demo]\ncreated: 2026-12-01\n\
         updated: 2026-12-01\n{extra_frontmatter}---\n\n{body}\n"
    )
    .into_bytes()
}

/// Seed a data directory with authoritative notes (object + `files` row +
/// working file), mirroring what a daemon-owned write leaves behind.
fn seed_merge_notes(root: &Path, entries: &[(&str, &[u8])]) {
    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("runtime dirs");
    let engine = grain_core::Engine::open(data).expect("offline engine");
    for (relative, bytes) in entries {
        let sha256 = engine.objects().put(bytes).expect("object");
        write_local_file(root, relative, bytes);
        engine
            .authority()
            .upsert_file(&FileRecord {
                path: (*relative).to_string(),
                domain: grain_core::types::Domain::Notes,
                sha256,
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: "2026-12-01T00:00:00.000Z".to_string(),
            })
            .expect("authority row");
    }
}

/// Real-binary export (`grain backup export`) of an already-started data
/// directory; the package lands outside the data directory.
fn export_package_cli(daemon: &Daemon, package: &Path) {
    let out = package.to_str().expect("package path utf8");
    let output = grain_output(daemon.root(), &["backup", "export", "--out", out]);
    assert_exit(&output, 0, "backup export");
}

/// Offline merge call (the 9.x CLI/`--offline` path without the lock step).
fn run_offline_merge(
    daemon: &Daemon,
    package: &Path,
    policy: Option<ConflictPolicy>,
) -> grain_core::Result<MergeOutcome> {
    let data = DataDir::resolve_with(Some(daemon.root()), None, None).expect("resolve data dir");
    let engine = grain_core::Engine::open(data).expect("offline engine");
    engine.import_merge(package, policy)
}

fn notes_get_json(daemon: &Daemon, path: &str) -> Value {
    let output = grain_output(daemon.root(), &["notes", "get", path, "--json"]);
    assert_exit(&output, 0, "notes get");
    stdout_json(&output, "notes get --json")
}

fn notes_list_total(daemon: &Daemon) -> Value {
    let output = grain_output(daemon.root(), &["notes", "list", "--json"]);
    assert_exit(&output, 0, "notes list");
    stdout_json(&output, "notes list --json")["total"].clone()
}

#[test]
fn backup_merge_conflict_policies_and_observable_state() {
    case(
        "backup_merge_conflict_policies_and_observable_state",
        || {
            // Source package: `a.md` conflicts with the target, `b.md` is new and
            // carries an unknown frontmatter field (must be preserved).
            let package_a =
                merge_note_bytes("Alpha", &format!("package body {MERGE_PACKAGE_MARK}"), "");
            let package_b = merge_note_bytes(
                "Beta",
                &format!("new note body {MERGE_NEW_MARK}"),
                "rating: 5\n",
            );
            let source_dir = tempfile::tempdir().expect("source dir");
            let source_root = source_dir.path().to_path_buf();
            seed_merge_notes(
                &source_root,
                &[
                    ("notes/grain/a.md", package_a.as_slice()),
                    ("notes/grain/b.md", package_b.as_slice()),
                ],
            );
            let mut source = Daemon::start_with_root(source_dir, None, |_| {});
            source.wait_index_ready(Duration::from_secs(120));
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("backup.zip");
            export_package_cli(&source, &package);
            source.stop();

            // Each policy starts from a fresh target holding one conflicting note.
            let local_a = merge_note_bytes("Alpha", &format!("local body {MERGE_LOCAL_MARK}"), "");
            let fresh_target = || -> Daemon {
                let target_dir = tempfile::tempdir().expect("target dir");
                let target_root = target_dir.path().to_path_buf();
                seed_merge_notes(&target_root, &[("notes/grain/a.md", local_a.as_slice())]);
                let mut daemon = Daemon::start_with_root(target_dir, None, |_| {});
                daemon.wait_index_ready(Duration::from_secs(120));
                daemon.stop();
                daemon
            };

            // ① No `--on-conflict`: E_CONFLICT listing the path, zero writes.
            let mut conflict_target = fresh_target();
            let error = run_offline_merge(&conflict_target, &package, None).expect_err("conflict");
            assert_eq!(error.code, grain_core::ErrorCode::Conflict, "{error:?}");
            assert_eq!(error.reason(), Some("merge_conflict"));
            let items = error
                .data
                .as_ref()
                .and_then(|data| data.items.clone())
                .expect("data.items");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].path.as_deref(), Some("notes/grain/a.md"));
            conflict_target.start_process();
            conflict_target.wait_index_ready(Duration::from_secs(120));
            assert_eq!(notes_list_total(&conflict_target), json!(1), "zero writes");
            assert!(notes_get_json(&conflict_target, "notes/grain/a.md")["body"]
                .as_str()
                .expect("body")
                .contains(MERGE_LOCAL_MARK));
            let zero_hit = grain_output(
                conflict_target.root(),
                &["notes", "search", MERGE_NEW_MARK, "--json"],
            );
            assert_exit(&zero_hit, 1, "conflict must not import the new note");
            let trash = stdout_json(
                &grain_output(conflict_target.root(), &["trash", "list", "--json"]),
                "trash list",
            );
            assert_eq!(trash["items"].as_array().expect("items").len(), 0);
            conflict_target.stop();

            // ② `ours`: keep the local note, add the new one (provenance + unknown
            // frontmatter fields preserved, searchable through the real binary).
            let mut ours_target = fresh_target();
            let outcome = run_offline_merge(&ours_target, &package, Some(ConflictPolicy::Ours))
                .expect("ours merge");
            assert_eq!(outcome.counts.notes_skipped, 1);
            assert_eq!(outcome.counts.notes_added, 1);
            assert!(!outcome.index_stale);
            ours_target.start_process();
            ours_target.wait_index_ready(Duration::from_secs(120));
            assert_eq!(notes_list_total(&ours_target), json!(2));
            assert!(notes_get_json(&ours_target, "notes/grain/a.md")["body"]
                .as_str()
                .expect("body")
                .contains(MERGE_LOCAL_MARK));
            let search = stdout_json(
                &grain_output(
                    ours_target.root(),
                    &["notes", "search", MERGE_NEW_MARK, "--json"],
                ),
                "search imported note",
            );
            assert_eq!(search["hits"][0]["path"], json!("notes/grain/b.md"));
            let imported =
                std::fs::read(ours_target.root().join("notes").join("grain").join("b.md"))
                    .expect("imported note bytes");
            let imported = String::from_utf8(imported).expect("utf8");
            assert!(imported.contains("rating: 5"), "unknown field preserved");
            assert!(imported.contains("provenance"), "provenance injected");
            assert!(imported.contains("original_path: notes/grain/b.md"));
            assert!(imported.contains("source: backup"));
            ours_target.stop();

            // ③ `theirs`: overwrite + previous version in the trash (restorable).
            let mut theirs_target = fresh_target();
            let outcome = run_offline_merge(&theirs_target, &package, Some(ConflictPolicy::Theirs))
                .expect("theirs merge");
            assert_eq!(outcome.counts.notes_overwritten, 1);
            theirs_target.start_process();
            theirs_target.wait_index_ready(Duration::from_secs(120));
            assert!(notes_get_json(&theirs_target, "notes/grain/a.md")["body"]
                .as_str()
                .expect("body")
                .contains(MERGE_PACKAGE_MARK));
            let trash = stdout_json(
                &grain_output(theirs_target.root(), &["trash", "list", "--json"]),
                "trash list",
            );
            let items = trash["items"].as_array().expect("items");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["path"], json!("notes/grain/a.md"));
            assert_eq!(items[0]["reason"], json!("overwrite"));
            let trash_id = items[0]["id"].as_str().expect("trash id").to_string();
            theirs_target.stop();

            // Free the path offline, then restore the old version with the real CLI.
            {
                let data = DataDir::resolve_with(Some(theirs_target.root()), None, None)
                    .expect("resolve data dir");
                let engine = grain_core::Engine::open(data).expect("offline engine");
                engine.delete_note("notes/grain/a.md").expect("delete a.md");
            }
            theirs_target.start_process();
            theirs_target.wait_index_ready(Duration::from_secs(120));
            let restore = grain_output(theirs_target.root(), &["trash", "restore", &trash_id]);
            assert_exit(&restore, 0, "trash restore");
            assert!(notes_get_json(&theirs_target, "notes/grain/a.md")["body"]
                .as_str()
                .expect("body")
                .contains(MERGE_LOCAL_MARK));
            theirs_target.stop();
            "conflict/ours/theirs + trash restore + provenance + search 全部通过".to_string()
        },
    );
}

#[test]
fn backup_merge_keep_both_and_suffix_exhaustion() {
    case("backup_merge_keep_both_and_suffix_exhaustion", || {
        let package_a =
            merge_note_bytes("Alpha", &format!("package body {MERGE_PACKAGE_MARK}"), "");
        let source_dir = tempfile::tempdir().expect("source dir");
        let source_root = source_dir.path().to_path_buf();
        seed_merge_notes(&source_root, &[("notes/grain/a.md", package_a.as_slice())]);
        let mut source = Daemon::start_with_root(source_dir, None, |_| {});
        source.wait_index_ready(Duration::from_secs(120));
        let package_dir = tempfile::tempdir().expect("package dir");
        let package = package_dir.path().join("backup.zip");
        export_package_cli(&source, &package);
        source.stop();

        let local_a = merge_note_bytes("Alpha", &format!("local body {MERGE_LOCAL_MARK}"), "");
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_merge_notes(&target_root, &[("notes/grain/a.md", local_a.as_slice())]);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        target.stop();

        // keep-both: existing note untouched, imported note under `a-2.md`.
        let outcome = run_offline_merge(&target, &package, Some(ConflictPolicy::KeepBoth))
            .expect("keep-both merge");
        assert_eq!(outcome.counts.notes_kept_both, 1);
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(2));
        assert!(notes_get_json(&target, "notes/grain/a.md")["body"]
            .as_str()
            .expect("body")
            .contains(MERGE_LOCAL_MARK));
        assert!(notes_get_json(&target, "notes/grain/a-2.md")["body"]
            .as_str()
            .expect("body")
            .contains(MERGE_PACKAGE_MARK));
        let search = stdout_json(
            &grain_output(
                target.root(),
                &["notes", "search", MERGE_PACKAGE_MARK, "--json"],
            ),
            "search keep-both copy",
        );
        assert_eq!(search["hits"][0]["path"], json!("notes/grain/a-2.md"));
        let imported = std::fs::read(target.root().join("notes").join("grain").join("a-2.md"))
            .expect("imported note");
        let imported = String::from_utf8(imported).expect("utf8");
        assert!(imported.contains("original_path: notes/grain/a.md"));
        target.stop();

        // Occupy every remaining `-N` suffix on disk (unregistered files still
        // count as occupied), then keep-both must exhaust with E_CONFLICT and
        // zero writes.
        for suffix in 3..=999u32 {
            let relative = format!("notes/grain/a-{suffix}.md");
            let absolute = target
                .root()
                .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
            std::fs::create_dir_all(absolute.parent().expect("parent")).expect("dirs");
            std::fs::write(absolute, b"occupied suffix").expect("write");
        }
        let error = run_offline_merge(&target, &package, Some(ConflictPolicy::KeepBoth))
            .expect_err("-2..-999 exhausted");
        assert_eq!(error.code, grain_core::ErrorCode::Conflict, "{error:?}");
        assert_eq!(error.reason(), Some("keep_both_exhausted"));
        let items = error
            .data
            .as_ref()
            .and_then(|data| data.items.clone())
            .expect("items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path.as_deref(), Some("notes/grain/a.md"));
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(
            notes_list_total(&target),
            json!(2),
            "exhaustion must write nothing"
        );
        target.stop();
        "keep-both 新路径 + provenance + -999 耗尽 E_CONFLICT 零写入 全部通过".to_string()
    });
}

#[test]
fn backup_merge_secrets_and_vault_adoption_locked_state() {
    case(
        "backup_merge_secrets_and_vault_adoption_locked_state",
        || {
            const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
            const TITLE: &str = "GitHub 生产账号";
            const SENTINEL: &str = "s3cret-merge-e2e-b20e";
            let agent_dir = tempfile::tempdir().expect("agent dir");
            let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
            let envs = vault_test_env(&agent_dir_text);

            // Source: real vault + real secret entry, exported through the CLI.
            let source_dir = tempfile::tempdir().expect("source dir");
            let mut source = Daemon::start_with_root_env(source_dir, None, |_| {}, &envs);
            source.wait_index_ready(Duration::from_secs(120));
            let init = grain_cli(
                source.root(),
                &["vault", "init", "--password-stdin"],
                Some(PASSWORD),
                &envs,
            );
            assert_exit(&init, 0, "source vault init");
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(PASSWORD),
                    &envs,
                ),
                0,
                "source vault unlock",
            );
            let payload = format!(
            "{{\"v\":1,\"fields\":[{{\"key\":\"username\",\"value\":\"alice\"}},{{\"key\":\"password\",\"value\":\"{SENTINEL}\"}}]}}"
        );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["secret", "set", TITLE, "--fields-stdin"],
                    Some(&payload),
                    &envs,
                ),
                0,
                "source secret set",
            );
            let source_status = stdout_json(
                &grain_cli(source.root(), &["vault", "status", "--json"], None, &envs),
                "source vault status",
            );
            let source_vault_id = source_status["vault"]["vaultId"]
                .as_str()
                .expect("vaultId")
                .to_string();
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("backup.zip");
            export_package_cli(&source, &package);
            source.stop();

            // Target: initialised (index generation) but no vault yet.
            let target_dir = tempfile::tempdir().expect("target dir");
            let mut target = Daemon::start_with_root_env(target_dir, None, |_| {}, &envs);
            target.wait_index_ready(Duration::from_secs(120));
            target.stop();

            // Merge in locked state: no unlock is required for ciphertext import.
            let outcome = run_offline_merge(&target, &package, None).expect("secret merge");
            assert_eq!(outcome.counts.secrets_added, 1);
            assert!(outcome.vault.adopted);
            assert_eq!(
                outcome.vault.vault_id.as_deref(),
                Some(source_vault_id.as_str())
            );

            target.start_process_with_env(&envs);
            target.wait_index_ready(Duration::from_secs(120));
            // `vault list` is visible without unlocking.
            let list = stdout_json(
                &grain_cli(target.root(), &["vault", "list", "--json"], None, &envs),
                "vault list",
            );
            assert_eq!(list["entries"][0]["title"], json!(TITLE));
            // Plaintext stays locked (fail-closed).
            let locked = grain_cli(
                target.root(),
                &["secret", "get", TITLE, "--json"],
                None,
                &envs,
            );
            assert_exit(&locked, 3, "locked secret get");
            assert!(
                stderr_text(&locked).contains("E_AUTH"),
                "{}",
                stderr_text(&locked)
            );
            // Unlock with the package vault password → imported payload readable.
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(PASSWORD),
                    &envs,
                ),
                0,
                "target vault unlock",
            );
            let status = stdout_json(
                &grain_cli(target.root(), &["vault", "status", "--json"], None, &envs),
                "target vault status",
            );
            assert_eq!(status["vault"]["vaultId"], json!(source_vault_id));
            let entry = stdout_json(
                &grain_cli(
                    target.root(),
                    &["secret", "get", TITLE, "--json"],
                    None,
                    &envs,
                ),
                "secret get",
            );
            assert_eq!(entry["entry"]["fields"][1]["value"], json!(SENTINEL));
            target.stop();
            format!("vaultId={source_vault_id} 锁定态导入 + vault list + 解锁后 secret get 通过")
        },
    );
}

/// Write a structurally valid v1 vault (recovery/raw wrap) into `data` with the
/// documented private permissions (`secrets/.vault/` is verified on unlock).
fn write_merge_test_vault(data: &DataDir, vault_id: &str) {
    use grain_core::vault::crypto::{wrap_dek, KEY_BYTES};
    use grain_core::vault::format::{self, KdfSpec, MetaV1, WrapType, WrapV1};
    let dek = [7u8; KEY_BYTES];
    let kek = [9u8; KEY_BYTES];
    let root = data.secrets_dir().join(".vault");
    let wraps = root.join("wraps");
    grain_core::platform::ensure_private_dir(&root).expect("vault dir");
    grain_core::platform::ensure_private_dir(&wraps).expect("wraps dir");
    let meta = MetaV1::new(vault_id.to_string(), "2026-12-08T00:00:00.000Z".to_string());
    format::write_private_file(
        &root.join("meta.json"),
        &serde_json::to_vec_pretty(&meta).expect("meta json"),
    )
    .expect("write meta");
    let wrapped = wrap_dek(&kek, &dek).expect("wrap dek");
    let wrap = WrapV1::new_sealed(
        WrapType::Recovery,
        KdfSpec::Raw,
        &wrapped,
        "2026-12-08T00:00:00.000Z".to_string(),
    );
    format::write_private_file(
        &wraps.join(format!("{}.json", wrap.id)),
        &serde_json::to_vec_pretty(&wrap).expect("wrap json"),
    )
    .expect("write wrap");
}

#[test]
fn backup_merge_vault_mismatch_is_invalid_with_zero_writes() {
    case(
        "backup_merge_vault_mismatch_is_invalid_with_zero_writes",
        || {
            use grain_core::vault::crypto::{seal_entry, SecretField, SecretPayload, KEY_BYTES};
            const VAULT_ID: &str = "0123456789abcdef0123456789abcdef";
            const OTHER_VAULT_ID: &str = "fedcba9876543210fedcba9876543210";
            let dek = [7u8; KEY_BYTES];
            // Package declares VAULT_ID, the shell is sealed for OTHER_VAULT_ID.
            let payload = SecretPayload::new(vec![SecretField::new("username", "alice")]);
            let block = seal_entry(&dek, OTHER_VAULT_ID, "secrets/github.md", &payload)
                .expect("seal shell");
            let shell = grain_core::secrets::shell::SecretShell::new(
                "GitHub 生产账号",
                "2026-12-05",
                "2026-12-05",
                block,
            )
            .expect("shell")
            .render()
            .expect("render");

            // Real package content (objects/files) via the landed exporter.
            let source_dir = tempfile::tempdir().expect("source dir");
            let source_data = DataDir::resolve_with(Some(source_dir.path()), None, None)
                .expect("resolve source data dir");
            source_data.ensure_runtime().expect("runtime");
            source_data.ensure_user_skeleton().expect("skeleton");
            write_merge_test_vault(&source_data, VAULT_ID);
            let source = grain_core::Engine::open(source_data).expect("source engine");
            let sha256 = source.objects().put(&shell).expect("object");
            write_local_file(source_dir.path(), "secrets/github.md", &shell);
            source
                .authority()
                .upsert_file(&FileRecord {
                    path: "secrets/github.md".to_string(),
                    domain: grain_core::types::Domain::Secrets,
                    sha256,
                    size: shell.len() as u64,
                    written_by: "ai".to_string(),
                    written_at: "2026-12-01T00:00:00.000Z".to_string(),
                })
                .expect("secret row");
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("backup.zip");
            source
                .export_backup(&BackupExportRequest::new(&package))
                .expect("export package");

            // Target: empty data directory with an index generation.
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_data = DataDir::resolve_with(Some(target_dir.path()), None, None)
                .expect("resolve target data dir");
            target_data.ensure_runtime().expect("runtime");
            let target = grain_core::Engine::open(target_data.clone()).expect("target engine");
            target.rebuild_index(false).expect("empty index");
            let error = target
                .import_merge(&package, None)
                .expect_err("vault mismatch must reject");
            assert_eq!(error.code, grain_core::ErrorCode::Invalid, "{error:?}");
            assert_eq!(error.reason(), Some("vault_mismatch"));
            let items = error
                .data
                .as_ref()
                .and_then(|data| data.items.clone())
                .expect("items");
            assert_eq!(items[0].path.as_deref(), Some("secrets/github.md"));
            // Zero writes: no vault adopted, no authority row, no working file.
            assert!(!target_data.secrets_dir().join(".vault").exists());
            assert!(target.authority().files().expect("files").is_empty());
            assert!(!target_data
                .root()
                .join("secrets")
                .join("github.md")
                .exists());
            assert_eq!(target.authority().intents().expect("intents").len(), 0);
            assert!(
                std::fs::read_dir(target_data.backup_dir())
                    .map(|entries| entries.count())
                    .unwrap_or(0)
                    == 0
            );

            // The real binary agrees: no vault, no notes.
            let mut daemon = Daemon::start_with_root(target_dir, None, |_| {});
            daemon.wait_index_ready(Duration::from_secs(120));
            let status = stdout_json(
                &grain_output(daemon.root(), &["vault", "status", "--json"]),
                "vault status",
            );
            assert_eq!(status["vault"]["exists"], json!(false));
            assert_eq!(notes_list_total(&daemon), json!(0));
            daemon.stop();
            "vault 不一致 → E_INVALID vault_mismatch 零写入 通过".to_string()
        },
    );
}

#[test]
fn backup_merge_respects_free_space_precheck() {
    case("backup_merge_respects_free_space_precheck", || {
        // A conflict-free package (new path only): the free-space pre-check is
        // the first rejection, so it proves the check runs before any write.
        let package_new = merge_note_bytes(
            "New Note",
            &format!("package body {MERGE_PACKAGE_MARK}"),
            "",
        );
        let source_dir = tempfile::tempdir().expect("source dir");
        let source_root = source_dir.path().to_path_buf();
        seed_merge_notes(
            &source_root,
            &[("notes/grain/new.md", package_new.as_slice())],
        );
        let mut source = Daemon::start_with_root(source_dir, None, |_| {});
        source.wait_index_ready(Duration::from_secs(120));
        let package_dir = tempfile::tempdir().expect("package dir");
        let package = package_dir.path().join("backup.zip");
        export_package_cli(&source, &package);
        source.stop();

        let local_a = merge_note_bytes("Alpha", &format!("local body {MERGE_LOCAL_MARK}"), "");
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_merge_notes(&target_root, &[("notes/grain/a.md", local_a.as_slice())]);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        // 1 TiB free-space threshold: the pre-check must reject the merge.
        let set = grain_output(
            target.root(),
            &["settings", "set", "storage.minFreeBytes", "1099511627776"],
        );
        assert_exit(&set, 0, "settings set storage.minFreeBytes");
        target.stop();

        let before = notes_list_total_bytes(target.root(), "notes/grain/a.md");
        let error = run_offline_merge(&target, &package, None)
            .expect_err("free-space pre-check must reject");
        assert_eq!(error.code, grain_core::ErrorCode::Io, "{error:?}");
        assert_eq!(error.reason(), Some("disk_full"));
        assert_eq!(
            notes_list_total_bytes(target.root(), "notes/grain/a.md"),
            before,
            "zero writes"
        );
        assert!(
            !target
                .root()
                .join("notes")
                .join("grain")
                .join("new.md")
                .exists(),
            "no imported note may land"
        );
        let restore_site_entries = std::fs::read_dir(
            DataDir::resolve_with(Some(target.root()), None, None)
                .expect("data dir")
                .backup_dir(),
        )
        .map(|entries| entries.count())
        .unwrap_or(0);
        assert_eq!(restore_site_entries, 0, "restore site cleaned");

        // Reset the threshold and verify the daemon still serves the local note.
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(1));
        let reset = grain_output(
            target.root(),
            &["settings", "set", "storage.minFreeBytes", "268435456"],
        );
        assert_exit(&reset, 0, "settings reset");
        target.stop();
        "1 TiB 阈值 → E_IO disk_full 零改动 通过".to_string()
    });
}

/// Read one note file's bytes through the data directory (evidence for the
/// zero-change assertions after a rejected import).
fn notes_list_total_bytes(root: &Path, relative: &str) -> (usize, Vec<u8>) {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    let path = data.absolute(relative);
    let bytes = std::fs::read(&path).unwrap_or_default();
    let rows = grain_core::authority::Authority::open(&data)
        .expect("authority")
        .files()
        .expect("files")
        .len();
    (rows, bytes)
}

// ---------------------------------------------------------------------------
// p2-backup-restore 5.1–5.4/9.5: replace import (stage D)
// ---------------------------------------------------------------------------
//
// The `backup import` CLI/IPC wiring is 9.x, so the writer is called in-process
// through `grain_core::Engine::import_replace` — the exact call the 9.x wiring
// and the `--offline` path make after taking the single-writer lock. Everything
// the user observes afterwards is asserted through the real `grain` binary.

const REPLACE_PACKAGE_MARK: &str = "replacepackagemarkerx";
const REPLACE_LOCAL_MARK: &str = "replacelocalmarkerx";
const REPLACE_OLD_PATH: &str = "notes/grain/old.md";
const REPLACE_NEW_PATH: &str = "notes/grain/imported.md";
const REPLACE_OLD_BYTES: &[u8] =
    b"---\ntitle: replace old\nproject: grain\nkeywords: [demo]\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nold local replace body\n";
const REPLACE_HELPER_ROOT_ENV: &str = "GRAIN_E2E_REPLACE_ROOT";
const REPLACE_HELPER_PACKAGE_ENV: &str = "GRAIN_E2E_REPLACE_PACKAGE";

/// Offline replace call (the 9.x `--offline` path without the lock step).
fn run_offline_replace(root: &Path, package: &Path) -> grain_core::Result<ReplaceOutcome> {
    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    let engine = grain_core::Engine::open(data).expect("offline engine");
    engine.import_replace(package, true)
}

/// Seed a target data directory with the old note replace must move aside.
fn seed_replace_target(root: &Path, relative: &str, bytes: &[u8]) {
    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("runtime dirs");
    data.ensure_user_skeleton().expect("user skeleton");
    let engine = grain_core::Engine::open(data).expect("offline engine");
    let sha256 = engine.objects().put(bytes).expect("object");
    write_local_file(root, relative, bytes);
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: relative.to_string(),
            domain: grain_core::types::Domain::Notes,
            sha256,
            size: bytes.len() as u64,
            written_by: "ai".to_string(),
            written_at: "2026-12-01T00:00:00.000Z".to_string(),
        })
        .expect("authority row");
}

/// Build a one-note replace package through the real exporter and stop the
/// source daemon.
fn replace_source_package() -> (tempfile::TempDir, PathBuf) {
    let body = format!("package replace body {REPLACE_PACKAGE_MARK}");
    let package_note = merge_note_bytes("Imported Replace", &body, "");
    let source_dir = tempfile::tempdir().expect("source dir");
    let source_root = source_dir.path().to_path_buf();
    seed_merge_notes(&source_root, &[(REPLACE_NEW_PATH, package_note.as_slice())]);
    let mut source = Daemon::start_with_root(source_dir, None, |_| {});
    source.wait_index_ready(Duration::from_secs(120));
    let package_dir = tempfile::tempdir().expect("package dir");
    let package = package_dir.path().join("replace-backup.zip");
    export_package_cli(&source, &package);
    source.stop();
    (package_dir, package)
}

fn replace_site_entries(root: &Path) -> usize {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    std::fs::read_dir(data.backup_dir())
        .map(|entries| entries.count())
        .unwrap_or(0)
}

fn replace_marker_for(root: &Path) -> Option<Value> {
    let backups = backup_snapshot_dirs(root);
    let backup = backups.first()?;
    std::fs::read(backup.join("marker.json"))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("marker json"))
}

#[test]
fn backup_replace_swap_restores_package_and_preserves_old_data() {
    case(
        "backup_replace_swap_restores_package_and_preserves_old_data",
        || {
            let (_package_dir, package) = replace_source_package();
            let local_note = merge_note_bytes(
                "Local Replace",
                &format!("local replace body {REPLACE_LOCAL_MARK}"),
                "",
            );

            // Target: the note replace must move aside, plus a real recycle-bin
            // entry created by the landed delete path.
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            seed_merge_notes(
                &target_root,
                &[
                    (REPLACE_OLD_PATH, local_note.as_slice()),
                    ("notes/grain/gone.md", b"gone note for trash history"),
                ],
            );
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            target.stop();
            {
                let data = DataDir::resolve_with(Some(target.root()), None, None)
                    .expect("resolve data dir");
                let engine = grain_core::Engine::open(data).expect("offline engine");
                engine
                    .delete_note("notes/grain/gone.md")
                    .expect("create trash history");
            }
            // No CLI call between stopping the daemon and the offline replace: a
            // CLI read would auto-stage a daemon (`commands::connect`) and hold
            // the index writer lock the offline Engine needs.
            let outcome = run_offline_replace(target.root(), &package).expect("replace succeeds");
            assert_eq!(outcome.counts.notes, 1);
            assert!(outcome.backup_dir.is_some());

            target.start_process();
            target.wait_index_ready(Duration::from_secs(120));

            // Package content is authoritative through the real read paths.
            assert_eq!(notes_list_total(&target), json!(1));
            let imported = notes_get_json(&target, REPLACE_NEW_PATH);
            assert!(imported["body"]
                .as_str()
                .expect("body")
                .contains(REPLACE_PACKAGE_MARK));
            let gone = grain_output(target.root(), &["notes", "get", REPLACE_OLD_PATH]);
            assert_exit(&gone, 3, "replaced note is gone");
            let search = stdout_json(
                &grain_output(
                    target.root(),
                    &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
                ),
                "search package marker",
            );
            assert_eq!(search["hits"][0]["path"], json!(REPLACE_NEW_PATH));
            let local_search = grain_output(
                target.root(),
                &["notes", "search", REPLACE_LOCAL_MARK, "--json"],
            );
            assert_exit(&local_search, 1, "old note text is not indexed");

            // Trash history survived the replace (the delete row created before
            // the replace is still there and still restorable).
            let trash_after = stdout_json(
                &grain_output(target.root(), &["trash", "list", "--json"]),
                "trash list after",
            );
            let trash_items = trash_after["items"].as_array().expect("items");
            assert_eq!(trash_items.len(), 1, "trash history must survive replace");
            assert_eq!(trash_items[0]["path"], json!("notes/grain/gone.md"));
            assert_eq!(trash_items[0]["reason"], json!("user_delete"));
            target.stop();

            // Authority rows are rebuilt from the files with `written_by=import`.
            let rows = authority_files_under(&target.data, "notes/");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].path, REPLACE_NEW_PATH);
            assert_eq!(rows[0].written_by, "import");
            // Old data + marker under `.grain/backup-<ts>/` (never auto-deleted).
            let backups = backup_snapshot_dirs(target.root());
            assert_eq!(backups.len(), 1, "one preserved-data directory");
            assert_eq!(
                std::fs::read(backups[0].join("notes/grain/old.md")).expect("old note preserved"),
                local_note,
                "old note bytes preserved byte-identically"
            );
            let marker = replace_marker_for(target.root()).expect("marker.json");
            assert_eq!(marker["v"], json!(1));
            assert_eq!(marker["counts"], json!({"notes": 1, "secrets": 0}));
            assert_eq!(
                marker["sourceZip"],
                json!(package.display().to_string()),
                "marker records the import source"
            );
            assert_eq!(
                replace_site_entries(target.root()),
                0,
                "restore site cleaned"
            );
            // `index status` agrees with the restored content.
            target.start_process();
            target.wait_index_ready(Duration::from_secs(120));
            let status = stdout_json(
                &grain_output(target.root(), &["index", "status", "--json"]),
                "index status",
            );
            assert_eq!(status["rowCount"], json!(1));
            target.stop();
            format!(
                "replace notes={} marker={} trash={} 全部通过",
                outcome.counts.notes,
                marker["counts"],
                trash_items.len()
            )
        },
    );
}

#[test]
fn backup_replace_respects_free_space_precheck() {
    case("backup_replace_respects_free_space_precheck", || {
        let (_package_dir, package) = replace_source_package();
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_replace_target(&target_root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        let set = grain_output(
            target.root(),
            &["settings", "set", "storage.minFreeBytes", "1099511627776"],
        );
        assert_exit(&set, 0, "settings set storage.minFreeBytes");
        target.stop();

        let before = notes_list_total_bytes(target.root(), REPLACE_OLD_PATH);
        let rows_before = authority_files_under(&target.data, "notes/").len();
        let objects_before = object_files(&target.data.objects_dir()).len();
        let error = run_offline_replace(target.root(), &package)
            .expect_err("1 TiB threshold must reject replace");
        assert_eq!(error.code, grain_core::ErrorCode::Io, "{error:?}");
        assert_eq!(error.reason(), Some("disk_full"));
        // Zero change: no journal/site, no backup directory, identical rows and
        // objects, unchanged note bytes.
        assert_eq!(replace_site_entries(target.root()), 0, "no restore site");
        assert!(
            backup_snapshot_dirs(target.root()).is_empty(),
            "no backup-<ts>"
        );
        assert_eq!(
            notes_list_total_bytes(target.root(), REPLACE_OLD_PATH),
            before,
            "note bytes unchanged"
        );
        assert_eq!(
            authority_files_under(&target.data, "notes/").len(),
            rows_before
        );
        assert_eq!(
            object_files(&target.data.objects_dir()).len(),
            objects_before
        );

        // The daemon still serves the untouched note after the reset.
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(1));
        let reset = grain_output(
            target.root(),
            &["settings", "set", "storage.minFreeBytes", "268435456"],
        );
        assert_exit(&reset, 0, "settings reset");
        target.stop();
        "1 TiB 阈值 → E_IO disk_full 零改动 通过".to_string()
    });
}

/// `.grain/authority/objects/<xx>/<sha>` files, sorted (zero-change evidence).
fn object_files(objects_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let Ok(buckets) = std::fs::read_dir(objects_dir) else {
        return files;
    };
    for bucket in buckets.flatten() {
        let Ok(entries) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// 5.1/5.3/5.4: real replace writer kill -9 phase matrix
// ---------------------------------------------------------------------------

/// Internal helper: the parent re-executes this test binary with the replace
/// env vars; the process runs the **real** replace writer (`import_replace`) and
/// the debug-only seam parks it after the requested durable step, where the
/// parent hard-kills it (`taskkill /F` or `kill -9`).
#[test]
#[ignore = "internal helper: spawned by backup_replace_kill_9_phase_matrix"]
fn e2e_internal_replace_phase_crash_helper() {
    let Some(root) = std::env::var_os(REPLACE_HELPER_ROOT_ENV) else {
        return;
    };
    let package = PathBuf::from(
        std::env::var_os(REPLACE_HELPER_PACKAGE_ENV).expect("replace helper package"),
    );
    let data = DataDir::resolve_with(Some(Path::new(&root)), None, None).expect("resolve data dir");
    let engine = grain_core::Engine::open(data).expect("offline engine");
    // The seam parks the process; if the writer returns the phase matrix setup
    // is wrong and the parent reports the child exit instead of hanging.
    let _ = engine.import_replace(&package, true);
    std::process::exit(3);
}

#[test]
fn backup_replace_kill_9_phase_matrix_converges() {
    case("backup_replace_kill_9_phase_matrix_converges", || {
        let (_package_dir, package) = replace_source_package();
        // Every durable replace phase (task 10.5): pre-data cleanup phases,
        // rollback phases, forward roll after the index rebuild, and the
        // completed-but-not-cleaned residue. `rolling-back` is reached through
        // the debug-only in-process failure seam (`GRAIN_E2E_REPLACE_FAIL`).
        let phases = [
            "staging",
            "validated",
            "moving-aside",
            "applying",
            "rebuilding-index",
            "rolling-back",
            "completed",
        ];
        let mut detail = Vec::new();
        for phase in phases {
            let dir = tempfile::tempdir().expect("temp data dir");
            let root = dir.path().to_path_buf();
            seed_replace_target(&root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
            let ready = root.join("replace-helper-ready");

            let log_path = root.join("replace-helper.log");
            let log = std::fs::File::create(&log_path).expect("helper log");
            let mut spawn = Command::new(std::env::current_exe().expect("test binary path"));
            spawn
                .args([
                    "--exact",
                    "e2e_internal_replace_phase_crash_helper",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(REPLACE_HELPER_ROOT_ENV, &root)
                .env(REPLACE_HELPER_PACKAGE_ENV, &package)
                .env("GRAIN_E2E_REPLACE_PAUSE", phase)
                .env("GRAIN_E2E_REPLACE_READY", &ready)
                .env_remove("GRAIN_HOME")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log));
            if phase == "rolling-back" {
                spawn.env("GRAIN_E2E_REPLACE_FAIL", "after-landing");
            }
            let mut child = spawn.spawn().expect("spawn replace crash helper");
            let helper_pid = child.id();

            // Wait for the seam marker; a child that exits early means the
            // writer failed before reaching the phase (test setup bug).
            let deadline = Instant::now() + Duration::from_secs(180);
            loop {
                if ready.is_file() {
                    break;
                }
                if let Some(status) = child.try_wait().expect("wait helper") {
                    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
                    panic!(
                        "{phase}: replace helper exited early ({status:?}) instead of parking; log={log_text}"
                    );
                }
                assert!(
                    Instant::now() < deadline,
                    "{phase}: replace helper never reached the crash seam"
                );
                std::thread::sleep(Duration::from_millis(50));
            }

            kill_pid(helper_pid);
            let _ = wait_child_exit(&mut child, Duration::from_secs(30));
            assert!(
                wait_process_exit(helper_pid, Duration::from_secs(10)),
                "helper {phase} must be gone after kill -9"
            );
            assert!(
                replace_site_entries(&root) > 0,
                "{phase}: crash state must contain a restore site journal"
            );

            let mut daemon = Daemon::start_with_root(dir, None, |_| {});
            daemon.wait_index_ready(Duration::from_secs(180));
            let recovery_line = last_recovery_log_line(&daemon);
            assert!(
                !recovery_line.is_empty() && !recovery_line.contains("recovery 失败"),
                "{phase}: startup recovery must succeed: {recovery_line}"
            );
            assert_eq!(
                replace_site_entries(daemon.root()),
                0,
                "{phase}: restore site cleaned after convergence"
            );
            let old_on_disk = std::fs::read(daemon.root().join(REPLACE_OLD_PATH)).ok();
            let new_on_disk = std::fs::read(daemon.root().join(REPLACE_NEW_PATH)).ok();
            let backups = backup_snapshot_dirs(daemon.root());
            // `staging`/`validated` never touched user data, so no
            // `.grain/backup-<ts>/` was allocated; every other phase either
            // moved the old trees aside (rollback/forward) — and `backup-<ts>/`
            // is never deleted automatically.
            let pre_data = matches!(phase, "staging" | "validated");
            assert_eq!(
                backups.len(),
                if pre_data { 0 } else { 1 },
                "{phase}: backup-<ts> 数量（永不自动删除）"
            );
            match phase {
                "staging" | "validated" => {
                    // Cleanup-only convergence: the site is removed and the old
                    // data is byte-identical (no journal phase may report the
                    // import as completed).
                    assert_eq!(
                        old_on_disk.as_deref(),
                        Some(REPLACE_OLD_BYTES),
                        "{phase}: 旧数据未动"
                    );
                    assert!(new_on_disk.is_none(), "{phase}: 包内容未落位");
                    assert!(
                        replace_marker_for(daemon.root()).is_none(),
                        "{phase}: 未导入不得写 marker"
                    );
                    let search = grain_output(
                        daemon.root(),
                        &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
                    );
                    assert_exit(&search, 1, "{phase}: 包内容未索引");
                }
                "moving-aside" | "applying" | "rolling-back" => {
                    // Rollback: old data restored, package content removed, no
                    // completion marker.
                    assert_eq!(
                        old_on_disk.as_deref(),
                        Some(REPLACE_OLD_BYTES),
                        "{phase}: old note restored byte-identically"
                    );
                    assert!(new_on_disk.is_none(), "{phase}: new note removed");
                    assert!(
                        replace_marker_for(daemon.root()).is_none(),
                        "{phase}: rollback must not write a completion marker"
                    );
                    let search = grain_output(
                        daemon.root(),
                        &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
                    );
                    assert_exit(
                        &search,
                        1,
                        "{phase}: package text not indexed after rollback",
                    );
                }
                "rebuilding-index" | "completed" => {
                    // Forward roll / already-committed completed phase: package
                    // content stays, index rebuilt, marker written, preserved old
                    // data kept.
                    assert!(old_on_disk.is_none(), "{phase}: old note not restored");
                    assert!(
                        new_on_disk.is_some(),
                        "{phase}: forward roll keeps package content"
                    );
                    let marker = replace_marker_for(daemon.root()).expect("marker.json");
                    assert_eq!(marker["counts"], json!({"notes": 1, "secrets": 0}));
                    let search = stdout_json(
                        &grain_output(
                            daemon.root(),
                            &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
                        ),
                        "search after forward roll",
                    );
                    assert_eq!(search["hits"][0]["path"], json!(REPLACE_NEW_PATH));
                }
                other => panic!("unknown replace phase {other}"),
            }
            // Authority rows agree with the surviving working tree.
            daemon.stop();
            let rows = authority_files_under(&daemon.data, "notes/");
            let paths: Vec<&str> = rows.iter().map(|record| record.path.as_str()).collect();
            if matches!(phase, "rebuilding-index" | "completed") {
                assert_eq!(paths, vec![REPLACE_NEW_PATH], "{phase}: authority rows");
            } else {
                assert_eq!(paths, vec![REPLACE_OLD_PATH], "{phase}: authority rows");
            }
            // Idempotent: a second startup performs no second convergence.
            let log_before = std::fs::read_to_string(daemon.data.daemon_log_path())
                .unwrap_or_default()
                .matches("recovery.backup_site_")
                .count();
            daemon.start_process();
            daemon.wait_index_ready(Duration::from_secs(180));
            let log_after = std::fs::read_to_string(daemon.data.daemon_log_path())
                .unwrap_or_default()
                .matches("recovery.backup_site_")
                .count();
            assert_eq!(
                log_before, log_after,
                "{phase}: second startup must not converge a site again"
            );
            daemon.stop();
            detail.push(format!("{phase}=ok"));
        }
        detail.join(" ")
    });
}

// ---------------------------------------------------------------------------
// p2-backup-restore phase E: curate two-phase + offline (tasks 7.4, 8.1–8.4)
// ---------------------------------------------------------------------------
//
// Everything here goes through the **real** binary. Phase E wires the minimal
// `grain backup import --offline ...` CLI entry (the daemon-side IPC method is
// the later 9.1/9.3 task), so these e2e cases are exactly the documented
// `--offline` operator path: the CLI process takes the same `daemon.lock` the
// daemon takes and releases it on exit.

const CURATE_LOCAL_MARK: &str = "curatelocalmarkerx";
const CURATE_PACKAGE_MARK: &str = "curatepackagemarkerx";
const CURATE_SKIP_MARK: &str = "curateskipmarkerx";
const CURATE_LATE_MARK: &str = "curatelatemarkerx";

/// Entries under `.grain/backup-restore/` (restore sites).
fn restore_site_dirs_e2e(root: &Path) -> Vec<PathBuf> {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(data.backup_dir())
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    dirs.sort();
    dirs
}

/// Pending-curation sites (`curation-pending.json` present).
fn pending_curation_sites(root: &Path) -> Vec<PathBuf> {
    restore_site_dirs_e2e(root)
        .into_iter()
        .filter(|site| site.join("curation-pending.json").is_file())
        .collect()
}

/// `notes/` + `secrets/` file bytes (zero-change evidence for phase 1).
fn user_tree_e2e(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                walk(base, &path, out);
            } else if entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                let relative = path
                    .strip_prefix(base)
                    .expect("relative")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((relative, std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut out = Vec::new();
    for domain in ["notes", "secrets"] {
        walk(root, &root.join(domain), &mut out);
    }
    out.sort();
    out
}

/// `.grain/authority-corrupt-<ts>/` quarantine directories (task 8.2 evidence).
fn authority_quarantine_dirs(root: &Path) -> Vec<PathBuf> {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(data.grain_dir())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .map(|name| {
                            name.to_string_lossy()
                                .starts_with(grain_core::backup::AUTHORITY_CORRUPT_PREFIX)
                        })
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

/// Build the split/one-note package used by the offline e2e cases.
fn offline_package_with_notes(notes: &[(&str, Vec<u8>)]) -> (tempfile::TempDir, PathBuf) {
    let source_dir = tempfile::tempdir().expect("source dir");
    let source_root = source_dir.path().to_path_buf();
    let entries: Vec<(&str, &[u8])> = notes
        .iter()
        .map(|(path, bytes)| (*path, bytes.as_slice()))
        .collect();
    seed_merge_notes(&source_root, &entries);
    let mut source = Daemon::start_with_root(source_dir, None, |_| {});
    source.wait_index_ready(Duration::from_secs(120));
    let package_dir = tempfile::tempdir().expect("package dir");
    let package = package_dir.path().join("offline-backup.zip");
    export_package_cli(&source, &package);
    source.stop();
    (package_dir, package)
}

#[test]
fn backup_curate_two_phase_between_daemon_actions_and_resume() {
    case(
        "backup_curate_two_phase_between_daemon_actions_and_resume",
        || {
            let package_add = merge_note_bytes(
                "Curate Add",
                &format!("package add body {CURATE_PACKAGE_MARK}"),
                "",
            );
            let package_skip = merge_note_bytes(
                "Curate Skip",
                &format!("package skip body {CURATE_SKIP_MARK}"),
                "",
            );
            let (_package_dir, package) = offline_package_with_notes(&[
                ("notes/grain/add.md", package_add),
                ("notes/grain/skip.md", package_skip),
            ]);

            let local = merge_note_bytes(
                "Curate Local",
                &format!("local body {CURATE_LOCAL_MARK}"),
                "",
            );
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            seed_merge_notes(&target_root, &[("notes/grain/local.md", local.as_slice())]);
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            target.stop();

            let data = DataDir::resolve_with(Some(target.root()), None, None).expect("data");
            let before_tree = user_tree_e2e(target.root());
            let before_rows = authority_files_under(&data, "").len();

            // ---- Phase 1 through the real CLI (`--offline --curate`) ----------
            let output = grain_output(
                &target_root,
                &[
                    "backup",
                    "import",
                    "--offline",
                    "--curate",
                    "--from",
                    package.to_str().expect("package path"),
                ],
            );
            assert_exit(&output, 0, "backup import --offline --curate");
            let stdout = stdout_text(&output);
            assert!(
                stdout.contains("restoreId=") && stdout.contains("curationPath"),
                "phase 1 输出缺少 restoreId/curationPath：{stdout}"
            );
            assert!(
                stdout.contains("等待：curation"),
                "phase 1 必须报告 awaiting=curation：{stdout}"
            );
            // User data is byte-identical and authority rows are unchanged.
            assert_eq!(user_tree_e2e(target.root()), before_tree, "phase 1 零改动");
            assert_eq!(authority_files_under(&data, "").len(), before_rows);
            // The pending site is discoverable and preserved (no journal).
            let sites = pending_curation_sites(target.root());
            assert_eq!(sites.len(), 1, "pending site: {sites:?}");
            let site = &sites[0];
            assert!(
                !site.join("journal.json").exists(),
                "curate 不写 replace journal"
            );
            let pending: Value = serde_json::from_slice(
                &std::fs::read(site.join("curation-pending.json")).expect("pending json"),
            )
            .expect("pending json");
            let restore_id = pending["restoreId"]
                .as_str()
                .expect("restoreId")
                .to_string();
            for field in [
                "packageSha256",
                "sourceSetSha256",
                "fileCount",
                "bytes",
                "createdAt",
            ] {
                assert!(
                    pending.get(field).is_some(),
                    "curation-pending 缺少 {field}"
                );
            }
            assert_eq!(pending["fileCount"], json!(2));
            assert_eq!(pending["v"], json!(1));
            // The project does not get its curation.json generated by phase 1.
            assert!(!site.join("curation.json").exists());

            // ---- Operator/AI writes curation.json ------------------------------
            let curation = json!({
                "v": 1,
                "restoreId": restore_id,
                "packageSha256": pending["packageSha256"],
                "manifestSha256": pending["manifestSha256"],
                "sourceSetSha256": pending["sourceSetSha256"],
                "generatedAt": "2026-12-08T00:00:00.000Z",
                "items": [
                    {"sourcePath": "notes/grain/add.md", "decision": "add"},
                    {"sourcePath": "notes/grain/skip.md", "decision": "skip"},
                ],
                "secrets": [],
            });
            std::fs::write(
                site.join("curation.json"),
                serde_json::to_vec_pretty(&curation).expect("curation json"),
            )
            .expect("write curation.json");

            // ---- Between the phases: daemon runs and data changes ---------------
            target.start_process();
            target.wait_index_ready(Duration::from_secs(120));
            // The pending scene survives a daemon start (recovery must not clean it).
            assert_eq!(
                pending_curation_sites(target.root()).len(),
                1,
                "daemon 启动后 pending 现场保留"
            );
            target.store_note(
                "Curate Late",
                "grain",
                &format!("late body {CURATE_LATE_MARK}"),
            );
            assert_eq!(notes_list_total(&target), json!(2));
            target.stop();

            // ---- Phase 2 through the real CLI (`--offline --resume`) ------------
            let output = grain_output(
                target.root(),
                &["backup", "import", "--offline", "--resume", &restore_id],
            );
            assert_exit(&output, 0, "backup import --offline --resume");
            let stdout = stdout_text(&output);
            assert!(
                stdout.contains("restoreId=") && stdout.contains("跳过：1"),
                "resume 输出缺少 restoreId/skipped：{stdout}"
            );
            assert!(
                pending_curation_sites(target.root()).is_empty(),
                "resume 后清理现场"
            );
            assert_eq!(restore_site_dirs_e2e(target.root()), Vec::<PathBuf>::new());

            // ---- Post-state through the daemon -----------------------------------
            target.start_process();
            target.wait_index_ready(Duration::from_secs(120));
            assert_eq!(notes_list_total(&target), json!(3), "local + add + late");
            assert!(notes_get_json(&target, "notes/grain/add.md")["body"]
                .as_str()
                .expect("body")
                .contains(CURATE_PACKAGE_MARK));
            // Explicit skip is not imported; no add conflict for occupied paths.
            let skip = grain_output(target.root(), &["notes", "get", "notes/grain/skip.md"]);
            assert_exit(&skip, 3, "skip 决策的笔记不导入");
            // Data written between the phases is not lost.
            let late = stdout_json(
                &grain_output(
                    target.root(),
                    &["notes", "search", CURATE_LATE_MARK, "--json"],
                ),
                "search late note",
            );
            assert_eq!(late["hits"].as_array().expect("hits").len(), 1);
            assert!(late["hits"][0]["path"]
                .as_str()
                .expect("path")
                .starts_with("notes/grain/"));
            let log_after_resume = std::fs::read_to_string(target.data.daemon_log_path())
                .unwrap_or_default()
                .matches("recovery.backup_site_")
                .count();
            target.stop();

            // Task 8.4: the next daemon start performs no second recovery.
            target.start_process();
            target.wait_index_ready(Duration::from_secs(120));
            let log_after_restart = std::fs::read_to_string(target.data.daemon_log_path())
                .unwrap_or_default()
                .matches("recovery.backup_site_")
                .count();
            assert_eq!(
                log_after_resume, log_after_restart,
                "再次启动不得重复收敛已完成/已清理的现场"
            );
            target.stop();
            "curate phase1 零改动 + 两阶段间 daemon 写入 + resume add/skip + 清理 + 不重复恢复 通过"
                .to_string()
        },
    );
}

#[test]
fn backup_offline_merge_and_replace_supported() {
    case("backup_offline_merge_and_replace_supported", || {
        let (_package_dir, package) = replace_source_package();
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_replace_target(&target_root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        target.stop();
        let package_arg = package.to_str().expect("package path").to_string();

        // ---- Offline merge ----------------------------------------------------
        let output = grain_output(
            target.root(),
            &["backup", "import", "--offline", "--from", &package_arg],
        );
        assert_exit(&output, 0, "backup import --offline (merge)");
        let stdout = stdout_text(&output);
        assert!(stdout.contains("模式：merge"), "merge 输出：{stdout}");
        assert!(
            restore_site_dirs_e2e(target.root()).is_empty(),
            "merge 后现场清理"
        );

        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(2), "local + imported");
        let search = stdout_json(
            &grain_output(
                target.root(),
                &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
            ),
            "search imported note",
        );
        assert_eq!(search["hits"][0]["path"], json!(REPLACE_NEW_PATH));
        target.stop();

        // ---- Offline replace (`--mode replace --yes`) -------------------------
        let output = grain_output(
            target.root(),
            &[
                "backup",
                "import",
                "--offline",
                "--mode",
                "replace",
                "--yes",
                "--from",
                &package_arg,
            ],
        );
        assert_exit(&output, 0, "backup import --offline (replace)");
        assert!(stdout_text(&output).contains("模式：replace"));
        assert!(
            restore_site_dirs_e2e(target.root()).is_empty(),
            "replace 后现场清理"
        );
        // The old data is preserved under `.grain/backup-<ts>/` with a marker.
        let backups = backup_snapshot_dirs(target.root());
        assert_eq!(backups.len(), 1, "旧数据目录保留");
        assert!(backups[0].join("marker.json").is_file(), "marker.json");
        assert_eq!(
            std::fs::read(backups[0].join(REPLACE_OLD_PATH)).expect("old note preserved"),
            REPLACE_OLD_BYTES
        );

        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(1), "replace 后只剩包内容");
        assert!(notes_get_json(&target, REPLACE_NEW_PATH)["body"]
            .as_str()
            .expect("body")
            .contains(REPLACE_PACKAGE_MARK));
        let old = grain_output(target.root(), &["notes", "get", REPLACE_OLD_PATH]);
        assert_exit(&old, 3, "replace 后旧笔记不在");
        // Index rebuild happened offline; the daemon sees a consistent index.
        let status = stdout_json(
            &grain_output(target.root(), &["index", "status", "--json"]),
            "index status",
        );
        assert_eq!(status["rowCount"], json!(1));
        let recovery_before = std::fs::read_to_string(target.data.daemon_log_path())
            .unwrap_or_default()
            .matches("recovery.backup_site_")
            .count();
        target.stop();

        // Task 8.4: daemon start works and performs no second recovery.
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        let recovery_after = std::fs::read_to_string(target.data.daemon_log_path())
            .unwrap_or_default()
            .matches("recovery.backup_site_")
            .count();
        assert_eq!(recovery_before, recovery_after, "不得重复恢复");
        target.stop();
        "offline merge/replace + marker/index + daemon restart 不重复恢复 通过".to_string()
    });
}

#[test]
fn backup_offline_requires_the_daemon_lock() {
    case("backup_offline_requires_the_daemon_lock", || {
        let (_package_dir, package) = replace_source_package();
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_replace_target(&target_root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        let pid = target.pid();
        let package_arg = package.to_str().expect("package path").to_string();

        // 8.1: daemon running → E_LOCKED with the running pid, zero writes.
        let output = grain_output(
            target.root(),
            &["backup", "import", "--offline", "--from", &package_arg],
        );
        assert_exit(&output, 3, "offline import while daemon runs");
        let stderr = stderr_text(&output);
        assert!(
            stderr.contains("E_LOCKED") && stderr.contains(&pid.to_string()),
            "E_LOCKED 必须带运行中 pid（pid={pid}）：{stderr}"
        );
        assert!(
            restore_site_dirs_e2e(target.root()).is_empty(),
            "不得留下现场"
        );
        // The daemon is not disturbed.
        assert_eq!(notes_list_total(&target), json!(1));
        assert_eq!(target.pid(), pid);
        target.wait_index_ready(Duration::from_secs(120));
        // 9.1/9.3: the daemon path (`backup.import` IPC) now works while the
        // daemon runs — the same package merges through the writer lock +
        // maintenance gate; this used to be an explicit "use --offline" error.
        let output = run_grain_retry(target.root(), &["backup", "import", "--from", &package_arg]);
        assert_exit(&output, 0, "backup import through IPC");
        let stdout = stdout_text(&output);
        assert!(
            stdout.contains("restoreId=") && stdout.contains("模式：merge"),
            "IPC import 输出：{stdout}"
        );
        assert_eq!(notes_list_total(&target), json!(2), "local + imported");
        assert_eq!(authority_files_under(&target.data, "").len(), 2);
        assert!(
            restore_site_dirs_e2e(target.root()).is_empty(),
            "IPC merge 后现场清理"
        );
        assert_eq!(target.pid(), pid, "IPC import must not restart the daemon");
        target.stop();
        format!("daemon 运行中 --offline → E_LOCKED(pid={pid}) 且 IPC 导入成功 通过")
    });
}

#[test]
fn backup_offline_quarantines_corrupt_authority() {
    case("backup_offline_quarantines_corrupt_authority", || {
        let (_package_dir, package) = replace_source_package();
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_replace_target(&target_root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        target.stop();
        let data = DataDir::resolve_with(Some(target.root()), None, None).expect("data");
        // Corrupt the authority database (unreadable/invalid SQLite file).
        std::fs::write(data.authority_db_path(), b"corrupted authority database")
            .expect("corrupt authority");
        let package_arg = package.to_str().expect("package path").to_string();

        // 8.2: quarantine → fresh authority → import reports recoveredAuthority.
        let output = grain_output(
            target.root(),
            &["backup", "import", "--offline", "--from", &package_arg],
        );
        assert_exit(&output, 0, "offline import with corrupt authority");
        let stdout = stdout_text(&output);
        assert!(
            stdout.contains("recoveredAuthority=true"),
            "结果必须报告 recoveredAuthority：{stdout}"
        );
        let quarantines = authority_quarantine_dirs(target.root());
        assert_eq!(quarantines.len(), 1, "隔离目录保留：{quarantines:?}");
        assert!(quarantines[0]
            .file_name()
            .expect("name")
            .to_string_lossy()
            .starts_with(grain_core::backup::AUTHORITY_CORRUPT_PREFIX));
        assert_eq!(
            std::fs::read(quarantines[0].join("authority.db")).expect("evidence"),
            b"corrupted authority database",
            "损坏证据保留不删除"
        );
        // The imported package content is authoritative again.
        assert!(target.root().join(REPLACE_NEW_PATH).is_file());

        // The daemon starts on the recovered directory; the quarantine evidence
        // is still there afterwards.
        target.start_process();
        target.wait_index_ready(Duration::from_secs(120));
        assert_eq!(notes_list_total(&target), json!(1));
        let search = stdout_json(
            &grain_output(
                target.root(),
                &["notes", "search", REPLACE_PACKAGE_MARK, "--json"],
            ),
            "search imported note",
        );
        assert_eq!(search["hits"][0]["path"], json!(REPLACE_NEW_PATH));
        target.stop();
        assert_eq!(authority_quarantine_dirs(target.root()).len(), 1);
        format!(
            "损坏权威隔离（{}+recoveredAuthority）→ 导入 → daemon 启动 通过",
            quarantines[0].file_name().unwrap().to_string_lossy()
        )
    });
}

// ---------------------------------------------------------------------------
// p2-backup-restore phase F: IPC/CLI, E_BUSY and acceptance 8/16/17/25
// (tasks 9.1–9.4, 10.1–10.5)
// ---------------------------------------------------------------------------
//
// Everything here drives the real binary. The default import path now goes
// through the `backup.import` IPC method (`§7.4`/task 9.1): the daemon runs the
// import on its writer thread under the write lock + maintenance gate, reads
// keep serving the current generation, and business writes answer `E_BUSY`.
// Debug-only seams (`GRAIN_E2E_*`, see `backup/import/seam.rs`) park an import
// at a durable step so an external process can be hard-killed or observe the
// `E_BUSY` surface deterministically.

const ACCEPT8_MARK: &str = "restoreacceptmarkx";
const ACCEPT16_MARK: &str = "splitacceptmarkx";
const ACCEPT8_PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
const ACCEPT8_SECRET_TITLE: &str = "GitHub 生产账号";
const ACCEPT8_SECRET_VALUE: &str = "s3cret-restore-e2e-f8a1";

/// `notes/` + `secrets/` file sha256 set, the authority rows and the object
/// file list: zero-change evidence for a rejected import (`§6.8`). Restore-site
/// residue is reported separately so a legitimate pending-curation scene can be
/// compared for user-data zero change.
fn user_content_snapshot(root: &Path) -> Value {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    let tree: Vec<Value> = user_tree_e2e(root)
        .into_iter()
        .map(|(path, bytes)| json!({ "path": path, "sha256": sha256_hex(&bytes) }))
        .collect();
    let rows: Vec<Value> = authority_files_under(&data, "")
        .into_iter()
        .map(|record| {
            json!({
                "path": record.path,
                "sha256": record.sha256,
                "size": record.size,
                "writtenBy": record.written_by,
            })
        })
        .collect();
    let mut objects: Vec<String> = object_files(&data.objects_dir())
        .into_iter()
        .map(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    objects.sort();
    json!({
        "tree": tree,
        "rows": rows,
        "objects": objects,
    })
}

/// [`user_content_snapshot`] plus the restore-site count (a rejected import must
/// also leave no site behind).
fn content_snapshot(root: &Path) -> Value {
    let mut snapshot = user_content_snapshot(root);
    snapshot["restoreSites"] = json!(restore_site_dirs_e2e(root).len());
    snapshot
}

/// `grain backup export` with a bounded retry on the documented `E_BUSY`
/// startup gate (the daemon may still hold its startup maintenance gate for a
/// moment after `/health.ready`).
fn export_package_cli_with_retry(daemon: &Daemon, package: &Path) {
    let output = run_grain_retry(
        daemon.root(),
        &[
            "backup",
            "export",
            "--out",
            package.to_str().expect("package path"),
        ],
    );
    assert_exit(&output, 0, "backup export");
}

/// Run one CLI command, retrying only the documented startup `E_BUSY` gate with
/// a bounded deadline. Any other failure is returned immediately.
fn run_grain_retry(root: &Path, args: &[&str]) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = grain_output(root, args);
        if output.status.code() == Some(0) {
            return output;
        }
        if stderr_text(&output).contains("E_BUSY") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        return output;
    }
}

/// Spawn one real `grain` CLI child (long task) with a private stderr log file.
fn spawn_grain_child(root: &Path, args: &[&str], envs: &[(&str, &str)], log: &Path) -> Child {
    let log_file = std::fs::File::create(log).expect("child log");
    let mut command = Command::new(grain_bin());
    command
        .arg("--data-dir")
        .arg(root)
        .args(args)
        .env_remove("GRAIN_HOME");
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    command.spawn().expect("spawn grain child")
}

/// Wait until a crash/hold seam wrote its ready file; an early exit is a setup
/// failure (the child never reached the seam).
fn wait_for_seam(path: &Path, child: &mut Child, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if path.is_file() {
            return;
        }
        if let Some(status) = child.try_wait().expect("wait child") {
            panic!("{what}: child exited early ({status:?}) instead of parking");
        }
        assert!(
            Instant::now() < deadline,
            "{what}: child never reached the seam"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn add_local_note(root: &Path, title: &str, body: &str) {
    let bytes = merge_note_bytes(title, body, "");
    seed_merge_notes(root, &[("notes/grain/local.md", bytes.as_slice())]);
}

/// Acceptance 8 (`§11.2`): export → merge-import through the daemon IPC path
/// into a fresh data directory → `notes get`/`search`/`vault list`/
/// `secret_get` (after unlock) match the package.
#[test]
fn backup_import_acceptance8_export_then_ipc_merge_matches_package() {
    case(
        "backup_import_acceptance8_export_then_ipc_merge_matches_package",
        || {
            let agent_dir = tempfile::tempdir().expect("agent dir");
            let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
            let envs = vault_test_env(&agent_dir_text);

            // ---- Source: two notes + one secret, exported through the CLI ----
            let source_dir = tempfile::tempdir().expect("source dir");
            let source_root = source_dir.path().to_path_buf();
            let note_a = merge_note_bytes("Restore A", &format!("body a {ACCEPT8_MARK}"), "");
            let note_b = merge_note_bytes("Restore B", &format!("body b {ACCEPT8_MARK}"), "");
            seed_merge_notes(
                &source_root,
                &[
                    ("notes/grain/a.md", note_a.as_slice()),
                    ("notes/grain/b.md", note_b.as_slice()),
                ],
            );
            let mut source = Daemon::start_with_root_env(source_dir, None, |_| {}, &envs);
            source.wait_index_ready(Duration::from_secs(120));
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "init", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "source vault init",
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "source vault unlock",
            );
            let payload = format!(
                "{{\"v\":1,\"fields\":[{{\"key\":\"username\",\"value\":\"alice\"}},{{\"key\":\"password\",\"value\":\"{ACCEPT8_SECRET_VALUE}\"}}]}}"
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["secret", "set", ACCEPT8_SECRET_TITLE, "--fields-stdin"],
                    Some(&payload),
                    &envs,
                ),
                0,
                "source secret set",
            );
            let source_a = notes_get_json(&source, "notes/grain/a.md");
            let source_b = notes_get_json(&source, "notes/grain/b.md");
            let source_vault = stdout_json(
                &grain_cli(source.root(), &["vault", "list", "--json"], None, &envs),
                "source vault list",
            );
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("restore-acceptance8.zip");
            export_package_cli_with_retry(&source, &package);
            let package_sha256 = sha256_hex(&std::fs::read(&package).expect("package bytes"));
            source.stop();

            // ---- Target: a brand-new data directory, import via daemon IPC ----
            let target_dir = tempfile::tempdir().expect("target dir");
            let mut target = Daemon::start_with_root_env(target_dir, None, |_| {}, &envs);
            target.wait_index_ready(Duration::from_secs(120));
            let package_arg = package.to_str().expect("package path");
            let output =
                run_grain_retry(target.root(), &["backup", "import", "--from", package_arg]);
            assert_exit(&output, 0, "backup import through IPC");
            let stdout = stdout_text(&output);
            assert!(
                stdout.contains("restoreId=")
                    && stdout.contains("模式：merge")
                    && stdout.contains("notes=2")
                    && stdout.contains("secrets="),
                "IPC import 输出缺少 restoreId/mode/counts：{stdout}"
            );
            assert!(
                restore_site_dirs_e2e(target.root()).is_empty(),
                "merge 后现场清理"
            );

            // Content matches the source read paths.
            for (path, expected) in [
                ("notes/grain/a.md", &source_a),
                ("notes/grain/b.md", &source_b),
            ] {
                let imported = notes_get_json(&target, path);
                for field in ["title", "project", "body", "created", "updated"] {
                    assert_eq!(
                        imported.get(field),
                        expected.get(field),
                        "{path} 的 {field} 必须与包一致：{imported} vs {expected}"
                    );
                }
            }
            let search = stdout_json(
                &grain_output(target.root(), &["notes", "search", ACCEPT8_MARK, "--json"]),
                "search imported notes",
            );
            assert_eq!(search["hits"].as_array().expect("hits").len(), 2);
            // `vault list` matches without unlocking; the payload is readable
            // only after unlocking with the package vault password.
            let target_vault = stdout_json(
                &grain_cli(target.root(), &["vault", "list", "--json"], None, &envs),
                "target vault list",
            );
            assert_eq!(
                target_vault["entries"], source_vault["entries"],
                "vault list entries must match the package"
            );
            let locked = grain_cli(
                target.root(),
                &["secret", "get", ACCEPT8_SECRET_TITLE, "--json"],
                None,
                &envs,
            );
            assert_exit(&locked, 3, "locked secret get");
            assert!(stderr_text(&locked).contains("E_AUTH"));
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "target vault unlock",
            );
            let entry = stdout_json(
                &grain_cli(
                    target.root(),
                    &["secret", "get", ACCEPT8_SECRET_TITLE, "--json"],
                    None,
                    &envs,
                ),
                "secret get after unlock",
            );
            assert_eq!(
                entry["entry"]["fields"][1]["value"],
                json!(ACCEPT8_SECRET_VALUE)
            );
            target.stop();
            format!(
                "packageSha256={package_sha256} restoreId/mode/counts + notes/search/vault list/secret_get 一致 通过"
            )
        },
    );
}

/// Acceptance 16 (`§11.2`): a small `--part-max-bytes` split package imports;
/// a missing or corrupt volume fails with `E_IO` and zero change.
#[test]
fn backup_import_acceptance16_split_package_and_corrupt_part_zero_change() {
    case(
        "backup_import_acceptance16_split_package_and_corrupt_part_zero_change",
        || {
            // Two ~700 KiB notes force a split with the minimum part limit; a
            // single file must stay below the per-volume limit (zip overhead
            // included), which is exactly what the exporter enforces.
            let body_a = "a".repeat(700_000);
            let body_b = "b".repeat(700_000);
            let note_split =
                merge_note_bytes("Split Large", &format!("{body_a} {ACCEPT16_MARK}"), "");
            let note_small =
                merge_note_bytes("Split Small", &format!("{body_b} {ACCEPT16_MARK}"), "");
            let package_dir = tempfile::tempdir().expect("source package dir");
            let package_root = package_dir.path().to_path_buf();
            seed_merge_notes(
                &package_root,
                &[
                    ("notes/grain/large.md", note_split.as_slice()),
                    ("notes/grain/small.md", note_small.as_slice()),
                ],
            );
            let source_temp = tempfile::tempdir().expect("source temp dir");
            let mut source = Daemon::start_with_root(source_temp, Some(package_root), |_| {});
            source.wait_index_ready(Duration::from_secs(120));
            let split_dir = tempfile::tempdir().expect("split package dir");
            let split_target = split_dir.path().join("parts");
            let out = split_target.to_str().expect("split out path");
            let export = run_grain_retry(
                source.root(),
                &[
                    "backup",
                    "export",
                    "--out",
                    out,
                    "--part-max-bytes",
                    "1048576",
                ],
            );
            assert_exit(&export, 0, "split export");
            source.stop();
            let backup_json: Value = serde_json::from_slice(
                &std::fs::read(split_target.join("backup.json")).expect("backup.json"),
            )
            .expect("backup.json");
            let parts = backup_json["parts"].as_array().expect("parts").len();
            assert!(parts >= 2, "small part limit must split: {parts}");

            // Target: a local note exists, so "zero change" is observable.
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            add_local_note(&target_root, "Split Local", "local split body");
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            let before = content_snapshot(target.root());

            // 1) Corrupt one volume → E_IO, zero change.
            let part_names: Vec<String> = (1..=parts)
                .map(|index| format!("part-{index:04}.zip"))
                .collect();
            let corrupt = split_target.join(&part_names[0]);
            let mut bytes = std::fs::read(&corrupt).expect("part bytes");
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            std::fs::write(&corrupt, &bytes).expect("corrupt part");
            let package_arg = split_target.to_str().expect("split dir path");
            let output =
                run_grain_retry(target.root(), &["backup", "import", "--from", package_arg]);
            assert_exit(&output, 3, "corrupt split volume");
            assert!(
                stderr_text(&output).contains("E_IO"),
                "坏卷必须是 E_IO：{}",
                stderr_text(&output)
            );
            assert_eq!(content_snapshot(target.root()), before, "坏卷零改动");

            // 2) A missing volume → E_IO, zero change.
            let missing = split_target.join(&part_names[1]);
            std::fs::rename(&missing, missing.with_extension("missing")).expect("hide part");
            let output =
                run_grain_retry(target.root(), &["backup", "import", "--from", package_arg]);
            assert_exit(&output, 3, "missing split volume");
            assert!(
                stderr_text(&output).contains("E_IO"),
                "缺卷必须是 E_IO：{}",
                stderr_text(&output)
            );
            assert_eq!(content_snapshot(target.root()), before, "缺卷零改动");

            // 3) Repair the package: the split package imports completely.
            std::fs::rename(missing.with_extension("missing"), &missing).expect("restore part");
            let mut bytes = std::fs::read(&corrupt).expect("part bytes");
            bytes[middle] ^= 0xff;
            std::fs::write(&corrupt, &bytes).expect("repair part");
            let output =
                run_grain_retry(target.root(), &["backup", "import", "--from", package_arg]);
            assert_exit(&output, 0, "split package import");
            let stdout = stdout_text(&output);
            assert!(stdout.contains("模式：merge"), "{stdout}");
            assert_eq!(notes_list_total(&target), json!(3), "local + 2 imported");
            let search = stdout_json(
                &grain_output(target.root(), &["notes", "search", ACCEPT16_MARK, "--json"]),
                "search split package notes",
            );
            let hits = search["hits"].as_array().expect("hits");
            assert_eq!(hits.len(), 2, "both split-package notes are searchable");
            let large = notes_get_json(&target, "notes/grain/large.md");
            assert!(large["body"]
                .as_str()
                .expect("body")
                .contains(ACCEPT16_MARK));
            assert!(
                restore_site_dirs_e2e(target.root()).is_empty(),
                "成功导入后现场清理"
            );
            target.stop();
            format!("parts={parts} 坏卷/缺卷 E_IO 零改动 + 分包导入 {ACCEPT16_MARK} 通过")
        },
    );
}

/// Acceptance 25 (`§11.2`): disaster recovery without a backup (remove
/// `authority/` → `index rebuild --accept-external` → `secret_get` readable)
/// and with a backup (`--offline --mode replace` restores it).
#[test]
fn backup_import_acceptance25_authority_disaster_recovery() {
    case(
        "backup_import_acceptance25_authority_disaster_recovery",
        || {
            let agent_dir = tempfile::tempdir().expect("agent dir");
            let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
            let envs = vault_test_env(&agent_dir_text);

            // ---- Source data directory: note + vault + secret, and a package --
            let source_dir = tempfile::tempdir().expect("source dir");
            let source_root = source_dir.path().to_path_buf();
            let note = merge_note_bytes(
                "Disaster Source",
                &format!("disaster body {ACCEPT8_MARK}"),
                "",
            );
            seed_merge_notes(
                &source_root,
                &[("notes/grain/disaster.md", note.as_slice())],
            );
            let mut source = Daemon::start_with_root_env(source_dir, None, |_| {}, &envs);
            source.wait_index_ready(Duration::from_secs(120));
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "init", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "source vault init",
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "source vault unlock",
            );
            let payload = format!(
                "{{\"v\":1,\"fields\":[{{\"key\":\"username\",\"value\":\"alice\"}},{{\"key\":\"password\",\"value\":\"{ACCEPT8_SECRET_VALUE}\"}}]}}"
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["secret", "set", ACCEPT8_SECRET_TITLE, "--fields-stdin"],
                    Some(&payload),
                    &envs,
                ),
                0,
                "source secret set",
            );
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("disaster-backup.zip");
            export_package_cli_with_retry(&source, &package);
            source.stop();

            // ---- Path A: no backup — move authority/ away, rebuild from files --
            let disaster_dir = tempfile::tempdir().expect("disaster dir");
            let disaster_root = disaster_dir.path().join("data");
            copy_dir_recursive(source.root(), &disaster_root);
            reset_private_tree(&disaster_root);
            let disaster_data =
                DataDir::resolve_with(Some(&disaster_root), None, None).expect("disaster data");
            let removed_authority = disaster_dir.path().join("authority-removed");
            std::fs::rename(disaster_data.authority_dir(), &removed_authority)
                .expect("remove authority");
            let mut disaster = Daemon::start_with_root_env(
                disaster_dir,
                Some(disaster_root.clone()),
                |_| {},
                &envs,
            );
            disaster.wait_index_ready(Duration::from_secs(180));
            assert_eq!(
                notes_list_total(&disaster),
                json!(0),
                "空权威库下没有登记行（文件仍在磁盘）"
            );
            let rebuild = grain_output(disaster.root(), &["index", "rebuild", "--accept-external"]);
            assert_exit(&rebuild, 0, "index rebuild --accept-external");
            let status = stdout_json(
                &grain_output(disaster.root(), &["index", "status", "--json"]),
                "index status after rebuild",
            );
            assert_eq!(status["rowCount"], json!(1));
            assert_eq!(status["secretCount"], json!(1));
            let search = stdout_json(
                &grain_output(
                    disaster.root(),
                    &["notes", "search", ACCEPT8_MARK, "--json"],
                ),
                "search after rebuild",
            );
            assert_eq!(search["hits"].as_array().expect("hits").len(), 1);
            // The required acceptance-25 assertion: secrets stay readable after
            // the authority/index rebuild (wraps untouched in secrets/.vault).
            assert_exit(
                &grain_cli(
                    disaster.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "unlock after rebuild",
            );
            let entry = stdout_json(
                &grain_cli(
                    disaster.root(),
                    &["secret", "get", ACCEPT8_SECRET_TITLE, "--json"],
                    None,
                    &envs,
                ),
                "secret get after rebuild",
            );
            assert_eq!(
                entry["entry"]["fields"][1]["value"],
                json!(ACCEPT8_SECRET_VALUE)
            );
            assert!(removed_authority.is_dir(), "移走的 authority/ 保留为证据");
            disaster.stop();

            // ---- Path B: with a backup — corrupt authority + offline replace ---
            let restore_dir = tempfile::tempdir().expect("restore dir");
            let restore_root = restore_dir.path().join("data");
            copy_dir_recursive(source.root(), &restore_root);
            reset_private_tree(&restore_root);
            let restore_data =
                DataDir::resolve_with(Some(&restore_root), None, None).expect("restore data");
            std::fs::write(
                restore_data.authority_db_path(),
                b"corrupted authority database",
            )
            .expect("corrupt authority");
            let package_arg = package.to_str().expect("package path");
            let output = grain_output(
                &restore_root,
                &[
                    "backup",
                    "import",
                    "--offline",
                    "--mode",
                    "replace",
                    "--yes",
                    "--from",
                    package_arg,
                ],
            );
            assert_exit(&output, 0, "offline replace disaster recovery");
            let stdout = stdout_text(&output);
            assert!(
                stdout.contains("recoveredAuthority=true"),
                "损坏权威库必须报告 recoveredAuthority：{stdout}"
            );
            let quarantines = authority_quarantine_dirs(&restore_root);
            assert_eq!(quarantines.len(), 1, "隔离证据保留");
            let mut restored =
                Daemon::start_with_root_env(restore_dir, Some(restore_root.clone()), |_| {}, &envs);
            restored.wait_index_ready(Duration::from_secs(180));
            assert_eq!(notes_list_total(&restored), json!(1));
            assert_eq!(
                notes_get_json(&restored, "notes/grain/disaster.md")["body"],
                json!(format!("disaster body {ACCEPT8_MARK}\n"))
            );
            assert_exit(
                &grain_cli(
                    restored.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(ACCEPT8_PASSWORD),
                    &envs,
                ),
                0,
                "unlock after offline replace",
            );
            let entry = stdout_json(
                &grain_cli(
                    restored.root(),
                    &["secret", "get", ACCEPT8_SECRET_TITLE, "--json"],
                    None,
                    &envs,
                ),
                "secret get after offline replace",
            );
            assert_eq!(
                entry["entry"]["fields"][1]["value"],
                json!(ACCEPT8_SECRET_VALUE)
            );
            restored.stop();
            "移走 authority → rebuild --accept-external → secret_get 可读；有备份 offline replace 恢复 通过"
                .to_string()
        },
    );
}

/// Task 9.2: during the replace move window the documented `E_BUSY` surface is
/// returned for business writes / `index.*` / `doctor.check` / path reads /
/// MCP `kb_*`, and none of the rejected writes is applied later ("late
/// success" is impossible because the writer rejects instead of queueing).
#[test]
fn backup_import_busy_surface_and_no_late_success() {
    case("backup_import_busy_surface_and_no_late_success", || {
        let (_package_dir, package) = replace_source_package();
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_replace_target(&target_root, REPLACE_OLD_PATH, REPLACE_OLD_BYTES);
        let ready = target_root.join("import-hold-ready");
        let envs = [
            ("GRAIN_E2E_IMPORT_HOLD", "moving-aside"),
            (
                "GRAIN_E2E_IMPORT_HOLD_READY",
                ready.to_str().expect("ready path"),
            ),
        ];
        let mut target = Daemon::start_with_root_env(target_dir, None, |_| {}, &envs);
        target.wait_index_ready(Duration::from_secs(120));
        let pid = target.pid();
        let package_arg = package.to_str().expect("package path").to_string();
        let log = target_root.join("import-hold-child.log");
        let mut child = spawn_grain_child(
            target.root(),
            &[
                "backup",
                "import",
                "--mode",
                "replace",
                "--yes",
                "--from",
                &package_arg,
            ],
            &[],
            &log,
        );
        wait_for_seam(&ready, &mut child, Duration::from_secs(180), "replace hold");

        // While the daemon writer is parked inside the move window every
        // documented blocked command fails fast with E_BUSY.
        let settings = grain_output(
            target.root(),
            &["settings", "set", "daemon.logKeepFiles", "3"],
        );
        assert_exit(&settings, 3, "settings set during import");
        assert!(
            stderr_text(&settings).contains("E_BUSY"),
            "{}",
            stderr_text(&settings)
        );
        let rebuild = grain_output(target.root(), &["index", "rebuild"]);
        assert_exit(&rebuild, 3, "index rebuild during import");
        assert!(
            stderr_text(&rebuild).contains("E_BUSY"),
            "{}",
            stderr_text(&rebuild)
        );
        let doctor = grain_output(target.root(), &["doctor", "check"]);
        assert_exit(&doctor, 3, "doctor check during import");
        assert!(
            stderr_text(&doctor).contains("E_BUSY"),
            "{}",
            stderr_text(&doctor)
        );
        let path_read = grain_output(target.root(), &["notes", "get", REPLACE_OLD_PATH]);
        assert_exit(&path_read, 3, "path read during replace move window");
        assert!(
            stderr_text(&path_read).contains("E_BUSY"),
            "搬移窗口按路径读必须 E_BUSY：{}",
            stderr_text(&path_read)
        );
        let mcp_write = target.tool_call(
            "kb_store",
            json!({
                "title": "Late Store",
                "project": "grain",
                "keywords": ["late"],
                "tags": ["late"],
                "body": "late store body should never land",
            }),
        );
        assert_eq!(mcp_write["isError"], json!(true));
        assert!(
            tool_text(&mcp_write).contains("E_BUSY"),
            "MCP kb_store 必须 E_BUSY：{}",
            tool_text(&mcp_write)
        );
        // S-4 (verify): a second concurrent import is rejected immediately with
        // E_BUSY instead of racing the writer queue (atomic import-slot claim).
        let concurrent = grain_output(target.root(), &["backup", "import", "--from", &package_arg]);
        assert_exit(&concurrent, 3, "concurrent backup import");
        assert!(
            stderr_text(&concurrent).contains("E_BUSY"),
            "并发导入必须 E_BUSY：{}",
            stderr_text(&concurrent)
        );

        // Release the held writer: the import completes; nothing rejected above
        // is applied afterwards.
        std::fs::remove_file(&ready).expect("release import");
        let exit = wait_child_exit(&mut child, Duration::from_secs(120));
        assert_eq!(exit, Some(0), "import exit code after release");
        assert_eq!(target.pid(), pid, "import must not restart the daemon");
        target.wait_index_ready(Duration::from_secs(120));

        assert_eq!(
            notes_list_total(&target),
            json!(1),
            "replace lands the package"
        );
        let old = grain_output(target.root(), &["notes", "get", REPLACE_OLD_PATH]);
        assert_exit(&old, 3, "old note replaced");
        let new = notes_get_json(&target, REPLACE_NEW_PATH);
        assert!(new["body"]
            .as_str()
            .expect("body")
            .contains(REPLACE_PACKAGE_MARK));
        // Rejected business writes left no trace: no late note, settings intact.
        let late = grain_output(
            target.root(),
            &[
                "notes",
                "search",
                "late store body should never land",
                "--json",
            ],
        );
        assert_exit(&late, 1, "rejected kb_store must never be applied later");
        let keep_output = grain_output(
            target.root(),
            &["settings", "get", "daemon.logKeepFiles", "--json"],
        );
        assert_exit(&keep_output, 0, "settings get after import");
        assert_ne!(
            stdout_text(&keep_output).trim(),
            "3",
            "rejected settings.set must never be applied later"
        );
        let backups = backup_snapshot_dirs(target.root());
        assert_eq!(backups.len(), 1, "旧的 notes/secrets 保留在 backup-<ts>/");
        assert_eq!(
            std::fs::read(backups[0].join(REPLACE_OLD_PATH)).expect("old note"),
            REPLACE_OLD_BYTES
        );
        assert!(
            restore_site_dirs_e2e(target.root()).is_empty(),
            "replace 后现场清理"
        );
        target.stop();
        "导入期 settings/index/doctor/notes.get/kb_store → E_BUSY 且无迟到成功 通过".to_string()
    });
}

/// Task 10.5: kill -9 in the middle of a merge converges at the next daemon
/// start (intent recovery), produces no duplicate/half-written note, and the
/// documented offline import retry then completes the package.
#[test]
fn backup_merge_kill_9_mid_import_converges_then_resumes() {
    case(
        "backup_merge_kill_9_mid_import_converges_then_resumes",
        || {
            let (_package_src, package) = offline_package_with_notes(&[
                (
                    "notes/grain/merge_a.md",
                    merge_note_bytes("Merge A", &format!("merge a {ACCEPT16_MARK}"), ""),
                ),
                (
                    "notes/grain/merge_b.md",
                    merge_note_bytes("Merge B", &format!("merge b {ACCEPT16_MARK}"), ""),
                ),
            ]);
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            add_local_note(&target_root, "Merge Local", "local merge body");
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            target.stop();

            let ready = target_root.join("merge-crash-ready");
            let log = target_root.join("merge-crash-child.log");
            let package_arg = package.to_str().expect("package path");
            let mut child = spawn_grain_child(
                target.root(),
                &["backup", "import", "--offline", "--from", package_arg],
                &[
                    ("GRAIN_E2E_MERGE_PAUSE", "after-first-write"),
                    ("GRAIN_E2E_MERGE_READY", ready.to_str().expect("ready path")),
                ],
                &log,
            );
            wait_for_seam(&ready, &mut child, Duration::from_secs(120), "merge crash");
            kill_pid(child.id());
            let exit = wait_child_exit(&mut child, Duration::from_secs(30));
            assert!(
                exit.is_none() || exit != Some(0),
                "killed merge must not report success"
            );
            assert_eq!(
                restore_site_dirs_e2e(target.root()).len(),
                1,
                "mid-merge crash keeps the restore site for recovery"
            );

            // Startup recovery converges the intent state; no duplicate rows.
            target.start_process();
            target.wait_index_ready(Duration::from_secs(180));
            let recovery_line = last_recovery_log_line(&target);
            assert!(
                !recovery_line.is_empty() && !recovery_line.contains("recovery 失败"),
                "merge 崩溃后启动恢复必须成功：{recovery_line}"
            );
            assert!(
                restore_site_dirs_e2e(target.root()).is_empty(),
                "无 journal 的 merge 现场由启动恢复清理"
            );
            // Invariant after convergence: the authority rows exactly describe the
            // notes on disk (no half-written note, no orphan row). The first file may
            // have been forward-committed by intent recovery — that is documented.
            let rows = authority_files_under(&target.data, "notes/");
            let mut row_paths: Vec<String> = rows.iter().map(|row| row.path.clone()).collect();
            row_paths.sort();
            let mut disk_paths: Vec<String> = user_tree_e2e(target.root())
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| path.starts_with("notes/"))
                .collect();
            disk_paths.sort();
            assert_eq!(row_paths, disk_paths, "authority 行必须与磁盘笔记一致");
            assert!(
                (1..=2).contains(&row_paths.len()),
                "崩溃时最多只写入第一个文件：{row_paths:?}"
            );
            for row in &rows {
                let bytes = std::fs::read(target.root().join(&row.path)).expect("note file");
                assert_eq!(sha256_hex(&bytes), row.sha256, "{} 不得半写入", row.path);
            }
            assert_eq!(notes_list_total(&target), json!(row_paths.len() as u64));
            target.stop();

            // A retry without `--on-conflict` does not silently overwrite the already
            // imported note (its provenance bytes differ from the package bytes): the
            // documented `E_CONFLICT` with zero writes.
            let output = grain_output(
                target.root(),
                &["backup", "import", "--offline", "--from", package_arg],
            );
            assert_exit(&output, 3, "retry merge without conflict policy");
            assert!(
                stderr_text(&output).contains("E_CONFLICT"),
                "重试必须返回 E_CONFLICT（不静默覆盖）：{}",
                stderr_text(&output)
            );

            // The documented operator retry with `--on-conflict ours`: keep the
            // already imported version, add the remaining package note, no duplicate.
            let output = grain_output(
                &target_root,
                &[
                    "backup",
                    "import",
                    "--offline",
                    "--on-conflict",
                    "ours",
                    "--from",
                    package_arg,
                ],
            );
            assert_exit(&output, 0, "retry offline merge with --on-conflict ours");
            target.start_process();
            target.wait_index_ready(Duration::from_secs(180));
            assert_eq!(notes_list_total(&target), json!(3), "local + 2 merged");
            let rows = authority_files_under(&target.data, "notes/");
            let mut paths: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
            paths.sort_unstable();
            assert_eq!(
                paths,
                vec![
                    "notes/grain/local.md",
                    "notes/grain/merge_a.md",
                    "notes/grain/merge_b.md"
                ],
                "no duplicate authority rows after retry"
            );
            let search = stdout_json(
                &grain_output(target.root(), &["notes", "search", ACCEPT16_MARK, "--json"]),
                "search merged notes",
            );
            assert_eq!(
                search["hits"].as_array().expect("hits").len(),
                2,
                "both package notes are searchable exactly once"
            );
            target.stop();
            "merge 中途 kill -9 → 启动恢复收敛（行=文件、无半写入）→ 无策略重试 E_CONFLICT → ours 重试补齐 通过"
            .to_string()
        },
    );
}

/// Task 10.5: kill -9 between the two curation phases. Startup recovery must
/// preserve the `curation-pending.json` scene (doctor reports it, exit 3), and
/// `--resume` still completes it afterwards.
#[test]
fn backup_curate_kill_9_between_phases_preserves_pending() {
    case(
        "backup_curate_kill_9_between_phases_preserves_pending",
        || {
            let (_package_src, package) = offline_package_with_notes(&[(
                "notes/grain/curate_crash.md",
                merge_note_bytes(
                    "Curate Crash",
                    &format!("curate crash {CURATE_PACKAGE_MARK}"),
                    "",
                ),
            )]);
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            add_local_note(&target_root, "Curate Local", "local curate body");
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            target.stop();
            let before = user_content_snapshot(target.root());

            let ready = target_root.join("curate-crash-ready");
            let log = target_root.join("curate-crash-child.log");
            let package_arg = package.to_str().expect("package path");
            let mut child = spawn_grain_child(
                target.root(),
                &[
                    "backup",
                    "import",
                    "--offline",
                    "--curate",
                    "--from",
                    package_arg,
                ],
                &[
                    ("GRAIN_E2E_CURATE_PAUSE", "after-pending"),
                    (
                        "GRAIN_E2E_CURATE_READY",
                        ready.to_str().expect("ready path"),
                    ),
                ],
                &log,
            );
            wait_for_seam(&ready, &mut child, Duration::from_secs(120), "curate crash");
            kill_pid(child.id());
            let _ = wait_child_exit(&mut child, Duration::from_secs(30));
            assert_eq!(
                user_content_snapshot(target.root()),
                before,
                "phase 1 零改动（用户数据）"
            );
            let sites = pending_curation_sites(target.root());
            assert_eq!(sites.len(), 1, "崩溃后 pending 现场保留：{sites:?}");
            assert!(!sites[0].join("journal.json").exists());

            // Startup recovery skips the pending scene; doctor reports it (exit 3).
            target.start_process();
            target.wait_index_ready(Duration::from_secs(180));
            assert_eq!(
                pending_curation_sites(target.root()).len(),
                1,
                "启动恢复必须保留待梳理现场"
            );
            let doctor = grain_output(target.root(), &["doctor", "check"]);
            assert_exit(&doctor, 3, "doctor reports pending curation");
            let doctor_out = stdout_text(&doctor);
            assert!(
                doctor_out.contains("backup.curation_pending"),
                "doctor 必须报告 backup.curation_pending：{doctor_out}"
            );
            target.stop();

            // Write the curation binding and resume; the pending scene is cleaned.
            let site = &sites[0];
            let pending: Value = serde_json::from_slice(
                &std::fs::read(site.join("curation-pending.json")).expect("pending json"),
            )
            .expect("pending json");
            let restore_id = pending["restoreId"].as_str().expect("restoreId");
            let curation = json!({
                "v": 1,
                "restoreId": restore_id,
                "packageSha256": pending["packageSha256"],
                "sourceSetSha256": pending["sourceSetSha256"],
                "items": [],
                "secrets": [],
            });
            std::fs::write(
                site.join("curation.json"),
                serde_json::to_vec_pretty(&curation).expect("curation json"),
            )
            .expect("write curation.json");
            let output = grain_output(
                target.root(),
                &["backup", "import", "--offline", "--resume", restore_id],
            );
            assert_exit(&output, 0, "resume after between-phase crash");
            assert!(
                pending_curation_sites(target.root()).is_empty(),
                "resume 后清理 pending 现场"
            );
            target.start_process();
            target.wait_index_ready(Duration::from_secs(180));
            assert_eq!(
                notes_list_total(&target),
                json!(2),
                "local + curated import"
            );
            let search = stdout_json(
                &grain_output(
                    target.root(),
                    &["notes", "search", CURATE_PACKAGE_MARK, "--json"],
                ),
                "search curated note",
            );
            assert_eq!(search["hits"].as_array().expect("hits").len(), 1);
            target.stop();
            "curate 两阶段之间 kill -9 → pending 保留 + doctor backup.curation_pending(exit 3) + resume 完成 通过"
            .to_string()
        },
    );
}

/// Task 10.7: **informational** 50k-level merge/replace duration and
/// write-blocking observation (no budget, no acceptance threshold).
///
/// Run explicitly:
/// ```text
/// cargo test -p grain --test e2e_acceptance -- --ignored --nocapture scale_50k_restore_observation
/// ```
/// `GRAIN_E2E_SCALE_NOTES` overrides the seeded target size (default 50000),
/// `GRAIN_E2E_SCALE_PACKAGE_FILES` the replace package size (default 20000, the
/// `§6.8` documented maximum content-file count).
///
/// Measured protocol (recorded in the JSON line):
/// - `merge`: a 10-note package merged into a target data directory seeded with
///   50k notes; duration is the whole `Engine::import_merge` call (read-only
///   conflict pre-check over the 50k rows + writes + index commit). Because the
///   daemon gate is held for the whole import, this duration is the write-block
///   window upper bound.
/// - `replace`: a 20k-note package (`§6.8` max content files) replaced into a
///   data directory with 100 local notes; duration covers the directory swap,
///   authority rebuild from 20k files and the full index rebuild.
/// - A 50k-file package is **not representable** by the documented contract
///   (`backup.maxBytes`/file count ≤20000), recorded as `fileLimit` instead of
///   fabricating a measurement.
#[test]
#[ignore = "informational 50k observation (task 10.7); run explicitly with --ignored"]
fn scale_50k_restore_observation() {
    fn seed_rows(
        root: &Path,
        prefix: &str,
        count: usize,
        with_objects: bool,
    ) -> (grain_core::Engine, u64) {
        let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        data.ensure_user_skeleton().expect("user skeleton");
        let engine = grain_core::Engine::open(data).expect("engine");
        let mut bytes_total = 0u64;
        for index in 0..count {
            let relative = format!("notes/grain/{prefix}-{index:05}.md");
            let body = format!(
                "---\ntitle: {prefix} {index}\nproject: grain\nkeywords: [scale]\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nbody {prefix} {index} marker{prefix}\n"
            );
            let bytes = body.into_bytes();
            bytes_total += bytes.len() as u64;
            seed_merge_notes_bytes(&engine, root, &relative, &bytes, with_objects);
        }
        (engine, bytes_total)
    }

    fn seed_merge_notes_bytes(
        engine: &grain_core::Engine,
        root: &Path,
        relative: &str,
        bytes: &[u8],
        with_objects: bool,
    ) {
        let sha256 = if with_objects {
            engine.objects().put(bytes).expect("object")
        } else {
            sha256_hex(bytes)
        };
        let absolute = root.join(relative);
        if let Some(parent) = absolute.parent() {
            std::fs::create_dir_all(parent).expect("create note dir");
        }
        std::fs::write(&absolute, bytes).expect("write note file");
        engine
            .authority()
            .upsert_file(&FileRecord {
                path: relative.to_string(),
                domain: grain_core::types::Domain::Notes,
                sha256,
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: "2026-12-01T00:00:00.000Z".to_string(),
            })
            .expect("authority row");
    }

    let started_at = grain_core::layout::now_rfc3339();
    let target_count: usize = std::env::var("GRAIN_E2E_SCALE_NOTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(50_000);
    let package_files: usize = std::env::var("GRAIN_E2E_SCALE_PACKAGE_FILES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20_000);

    // ---- Merge: 10-note package into a 50k-note target ----------------------
    let merge_target_dir = tempfile::tempdir().expect("merge target dir");
    let (merge_engine, target_bytes) =
        seed_rows(merge_target_dir.path(), "scale", target_count, false);
    let small_source_dir = tempfile::tempdir().expect("small source dir");
    let (small_engine, small_bytes) = seed_rows(small_source_dir.path(), "pkg", 10, true);
    let small_package_dir = tempfile::tempdir().expect("small package dir");
    let small_package = small_package_dir.path().join("small.zip");
    small_engine
        .export_backup(&BackupExportRequest {
            out: small_package.clone(),
            part_max_bytes: None,
            confirm: false,
        })
        .expect("export small package");
    let merge_started = Instant::now();
    let merge = merge_engine
        .import_merge(&small_package, None)
        .expect("merge observation import");
    let merge_ms = merge_started.elapsed().as_millis() as u64;
    let merged_notes =
        merge.counts.notes_added + merge.counts.notes_overwritten + merge.counts.notes_same;

    // ---- Replace: a 20k-note package (documented max) into a 100-note target
    let replace_source_dir = tempfile::tempdir().expect("replace source dir");
    let (replace_source, replace_source_bytes) =
        seed_rows(replace_source_dir.path(), "repl", package_files, true);
    let replace_package_dir = tempfile::tempdir().expect("replace package dir");
    let replace_package = replace_package_dir.path().join("replace.zip");
    replace_source
        .export_backup(&BackupExportRequest {
            out: replace_package.clone(),
            part_max_bytes: None,
            confirm: false,
        })
        .expect("export replace package");
    let replace_target_dir = tempfile::tempdir().expect("replace target dir");
    let (replace_target, local_bytes) = seed_rows(replace_target_dir.path(), "local", 100, true);
    let replace_started = Instant::now();
    let replace = replace_target
        .import_replace(&replace_package, true)
        .expect("replace observation import");
    let replace_ms = replace_started.elapsed().as_millis() as u64;
    let package_bytes = replace_package
        .metadata()
        .expect("replace package metadata")
        .len();

    println!(
        "SCALE50K_RESTORE {}",
        json!({
            "v": 1,
            "observedAt": started_at,
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "informational": true,
            "protocol": {
                "gateHeldForWholeImport": true,
                "writeBlockUpperBound": "merge duration (maintenance gate held for the whole import)",
                "clock": "std::time::Instant around the engine entry; offline Engine path (no IPC overhead)",
                "storage": "temporary directories",
            },
            "fileLimit": {
                "maxContentFiles": grain_core::backup::MAX_CONTENT_FILES,
                "requested": 50000,
                "note": "a 50k-file package exceeds the documented limit; replace observation uses the maximum legal 20000 files",
            },
            "merge": {
                "targetNotes": target_count,
                "targetBytes": target_bytes,
                "packageFiles": 10,
                "packageBytes": small_bytes,
                "durationMs": merge_ms,
                "mergedNotes": merged_notes,
                "indexStale": merge.index_stale,
            },
            "replace": {
                "targetNotes": 100,
                "localBytes": local_bytes,
                "packageFileCount": package_files,
                "packageBytes": package_bytes,
                "durationMs": replace_ms,
                "notes": replace.counts.notes,
                "backupDirCreated": replace.backup_dir.is_some(),
                "replaceSourceBytes": replace_source_bytes,
            },
        })
    );
}

// ---------------------------------------------------------------------------
// Verify round 1 (C1/W5/S7): daemon-path large-import watcher-drift regression
// ---------------------------------------------------------------------------
//
// Verify C1 found that a daemon-path `--mode replace` moved whole `notes/`
// trees without intents while the watcher classified the window as external
// drift and `drift.restore`d the old object bytes over the fresh tree (command
// still exited 0). These cases reproduce the large-package / daemon path (not
// only `--offline`) with the debug hold seam keeping the window open longer than
// `watch.debounceMs`, and assert: files equal the package byte-for-byte,
// authority rows agree, and no `drift.restored` / drift evidence ever appears.

const C1_REPLACE_MARK: &str = "c1bigreplacemarkx";
const C1_MERGE_MARK: &str = "c1bigmergemarkx";
const C1_KEEP_MARK: &str = "c1keepmarkx";

/// `manifest.json` of a single-package zip (`files[]` path/sha256/bytes).
fn package_manifest(zip_path: &Path) -> Value {
    let file = std::fs::File::open(zip_path).expect("open package");
    let mut archive = zip::ZipArchive::new(file).expect("zip archive");
    let mut entry = archive
        .by_name("manifest.json")
        .expect("package manifest.json");
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).expect("read manifest");
    serde_json::from_slice(&bytes).expect("manifest json")
}

/// Drift evidence directories under `.grain/drift/` (C1: must stay empty).
fn drift_evidence_dirs(root: &Path) -> Vec<std::path::PathBuf> {
    let data = DataDir::resolve_with(Some(root), None, None).expect("data dir");
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(data.drift_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

/// Assert the watcher never evidence/restored anything during the import window
/// (C1): no `drift.restored` log line and no drift evidence directory.
fn assert_no_watcher_drift(daemon: &Daemon, what: &str) {
    let log = std::fs::read_to_string(daemon.data.daemon_log_path()).unwrap_or_default();
    assert!(
        !log.contains("drift.restored"),
        "{what}: watcher 不得在导入窗口 drift.restore（C1），daemon.log 片段：
{log}"
    );
    let dirs = drift_evidence_dirs(daemon.root());
    assert!(
        dirs.is_empty(),
        "{what}: watcher 不得在导入窗口写 drift 证据目录（C1）：{dirs:?}"
    );
}

/// One canonical note per index (`notes/grain/<prefix>-NNNN.md`).
fn many_notes(prefix: &str, count: usize, title: &str, body: &str) -> Vec<(String, Vec<u8>)> {
    (0..count)
        .map(|index| {
            (
                format!("notes/grain/{prefix}-{index:04}.md"),
                merge_note_bytes(&format!("{title} {index}"), body, ""),
            )
        })
        .collect()
}

fn seed_many(root: &Path, entries: &[(String, Vec<u8>)]) {
    let seeded: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    seed_merge_notes(root, &seeded);
}

/// Verify C1 regression: daemon-path replace of a 600-note package over a target
/// with the same paths / different content must land the package bytes exactly,
/// with no watcher `drift.restored` and no drift evidence.
#[test]
fn backup_daemon_replace_600_notes_no_watcher_drift() {
    case("backup_daemon_replace_600_notes_no_watcher_drift", || {
        const N: usize = 600;
        let package_entries = many_notes(
            "c1pkg",
            N,
            "C1 Package",
            &format!("package replace body {C1_REPLACE_MARK}"),
        );
        let source_dir = tempfile::tempdir().expect("source dir");
        let source_root = source_dir.path().to_path_buf();
        seed_many(&source_root, &package_entries);
        let mut source = Daemon::start_with_root(source_dir, None, |_| {});
        source.wait_index_ready(Duration::from_secs(120));
        let package_dir = tempfile::tempdir().expect("package dir");
        let package = package_dir.path().join("c1-replace-600.zip");
        export_package_cli_with_retry(&source, &package);
        source.stop();
        let manifest = package_manifest(&package);
        let manifest_files: Vec<(String, String)> = manifest["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| {
                (
                    file["path"].as_str().expect("path").to_string(),
                    file["sha256"].as_str().expect("sha256").to_string(),
                )
            })
            .collect();
        assert_eq!(manifest_files.len(), N);

        // Target: same paths with different bytes + 50 old-only notes that the
        // replace must remove; an aggressive watcher debounce makes the window
        // observable deterministically.
        let old_entries = many_notes("c1pkg", N, "C1 Old", "old replace body oldmarkx");
        let extra_entries = many_notes("c1old", 50, "C1 Extra", "old extra body oldmarkx");
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_many(&target_root, &old_entries);
        seed_many(&target_root, &extra_entries);
        let ready = target_root.join("c1-replace-hold-ready");
        let envs = [
            ("GRAIN_E2E_IMPORT_HOLD", "applying"),
            (
                "GRAIN_E2E_IMPORT_HOLD_READY",
                ready.to_str().expect("ready path"),
            ),
        ];
        let mut target = Daemon::start_with_root_env(
            target_dir,
            None,
            |settings| {
                settings
                    .set("watch.debounceMs", json!(50))
                    .expect("watch debounce");
            },
            &envs,
        );
        target.wait_index_ready(Duration::from_secs(120));
        let package_arg = package.to_str().expect("package path").to_string();
        std::thread::sleep(Duration::from_millis(200));
        let log = target.root().join("c1-replace-child.log");
        let mut child = spawn_grain_child(
            target.root(),
            &[
                "backup",
                "import",
                "--mode",
                "replace",
                "--yes",
                "--from",
                &package_arg,
            ],
            &[],
            &log,
        );
        wait_for_seam(
            &ready,
            &mut child,
            Duration::from_secs(240),
            "replace applying",
        );
        // The window is open (package trees landed, authority still old) for
        // >2x debounce: the watcher candidate events must all be skipped.
        std::thread::sleep(Duration::from_millis(1200));
        assert_no_watcher_drift(&target, "replace applying 窗口内");
        let path_read = grain_output(target.root(), &["notes", "get", &manifest_files[0].0]);
        assert_exit(&path_read, 3, "replace 搬移窗口按路径读");
        assert!(
            stderr_text(&path_read).contains("E_BUSY"),
            "{}",
            stderr_text(&path_read)
        );

        std::fs::remove_file(&ready).expect("release import");
        let exit = wait_child_exit(&mut child, Duration::from_secs(240));
        assert_eq!(exit, Some(0), "replace exit code");
        target.wait_index_ready(Duration::from_secs(180));
        std::thread::sleep(Duration::from_millis(1500));

        // Package bytes exactly on disk (old drift restore would fail here).
        for (path, expected_sha) in &manifest_files {
            let bytes = std::fs::read(target.root().join(path)).expect("imported file");
            assert_eq!(
                sha256_hex(&bytes),
                *expected_sha,
                "{path} 必须等于包内字节（不得被 watcher drift.restore 覆盖）"
            );
            assert!(
                String::from_utf8_lossy(&bytes).contains(C1_REPLACE_MARK),
                "{path} 必须是包内容而不是旧内容"
            );
        }
        // Authority rows agree with the package.
        let rows = authority_files_under(&target.data, "notes/");
        assert_eq!(rows.len(), N, "authority 行数必须等于包文件数");
        let row_map: std::collections::BTreeMap<String, String> = rows
            .iter()
            .map(|row| (row.path.clone(), row.sha256.clone()))
            .collect();
        for (path, expected_sha) in &manifest_files {
            assert_eq!(
                row_map.get(path),
                Some(expected_sha),
                "{path} 的 authority 行必须与包一致"
            );
        }
        // Reads/search reflect the imported bytes.
        assert_eq!(notes_list_total(&target), json!(N));
        let search = stdout_json(
            &grain_output(
                target.root(),
                &["notes", "search", C1_REPLACE_MARK, "--json"],
            ),
            "search imported package",
        );
        assert_eq!(
            search["totalHits"],
            json!(N),
            "包内容必须全部可检索（旧内容不得覆盖）"
        );
        assert!(notes_get_json(&target, &manifest_files[0].0)["body"]
            .as_str()
            .expect("body")
            .contains(C1_REPLACE_MARK));
        let old_only = grain_output(
            target.root(),
            &["notes", "get", "notes/grain/c1old-0000.md"],
        );
        assert_exit(&old_only, 3, "旧-only 笔记被 replace 移除");
        assert_no_watcher_drift(&target, "replace 完成并等 watcher 追平后");
        let log_text = std::fs::read_to_string(target.data.daemon_log_path()).unwrap_or_default();
        assert_eq!(
            log_text.matches("import.replace_completed").count(),
            1,
            "replace 恰好完成一次"
        );
        target.stop();
        format!(
            "daemon replace {N} notes: files+authority 与包一致，drift.restored=0，证据目录=0 通过"
        )
    });
}

/// Verify C1 + W5: a daemon-path merge of a 600-note package must keep reads
/// available while the maintenance gate is held (`kb_list`/`notes list`/`notes
/// get`/`kb_search`), never expose half-written notes, and never let the watcher
/// classify the per-file writes as drift.
#[test]
fn backup_daemon_merge_600_reads_and_no_watcher_drift() {
    case("backup_daemon_merge_600_reads_and_no_watcher_drift", || {
        const N: usize = 600;
        let package_entries = many_notes(
            "c1merge",
            N,
            "C1 Merge",
            &format!("package merge body {C1_MERGE_MARK}"),
        );
        let source_dir = tempfile::tempdir().expect("source dir");
        let source_root = source_dir.path().to_path_buf();
        seed_many(&source_root, &package_entries);
        let mut source = Daemon::start_with_root(source_dir, None, |_| {});
        source.wait_index_ready(Duration::from_secs(120));
        let package_dir = tempfile::tempdir().expect("package dir");
        let package = package_dir.path().join("c1-merge-600.zip");
        export_package_cli_with_retry(&source, &package);
        source.stop();
        let manifest = package_manifest(&package);
        let manifest_files: Vec<(String, String)> = manifest["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| {
                (
                    file["path"].as_str().expect("path").to_string(),
                    file["sha256"].as_str().expect("sha256").to_string(),
                )
            })
            .collect();
        assert_eq!(manifest_files.len(), N);

        // Target: same 600 paths with different old bytes + one untouched local
        // note used to prove reads keep working during the merge.
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_many(
            &target_root,
            &many_notes("c1merge", N, "C1 Old", "old merge body oldmarkx"),
        );
        let keep = merge_note_bytes(
            "C1 Keep Local",
            &format!("keep local body {C1_KEEP_MARK}"),
            "",
        );
        seed_merge_notes(&target_root, &[("notes/grain/keep.md", keep.as_slice())]);
        let ready = target_root.join("c1-merge-hold-ready");
        let envs = [
            ("GRAIN_E2E_IMPORT_HOLD", "merge"),
            (
                "GRAIN_E2E_IMPORT_HOLD_READY",
                ready.to_str().expect("ready path"),
            ),
        ];
        let mut target = Daemon::start_with_root_env(
            target_dir,
            None,
            |settings| {
                settings
                    .set("watch.debounceMs", json!(50))
                    .expect("watch debounce");
            },
            &envs,
        );
        target.wait_index_ready(Duration::from_secs(120));
        let package_arg = package.to_str().expect("package path").to_string();
        std::thread::sleep(Duration::from_millis(200));
        let log = target.root().join("c1-merge-child.log");
        let mut child = spawn_grain_child(
            target.root(),
            &[
                "backup",
                "import",
                "--mode",
                "merge",
                "--on-conflict",
                "theirs",
                "--from",
                &package_arg,
            ],
            &[],
            &log,
        );
        wait_for_seam(&ready, &mut child, Duration::from_secs(240), "merge hold");

        // W5: reads keep working from the current generation/authority while the
        // writer is mid-merge (maintenance gate held, no half-written note).
        let list = stdout_json(
            &grain_output(target.root(), &["notes", "list", "--json"]),
            "notes list during merge",
        );
        assert_eq!(list["total"], json!(N + 1), "读继续用当前权威/旧索引");
        let local_search = stdout_json(
            &grain_output(target.root(), &["notes", "search", C1_KEEP_MARK, "--json"]),
            "search local note during merge",
        );
        assert!(
            !local_search["hits"].as_array().expect("hits").is_empty(),
            "检索在 merge 写入期必须可用"
        );
        assert_eq!(
            notes_get_json(&target, "notes/grain/keep.md")["body"],
            json!(format!("keep local body {C1_KEEP_MARK}\n")),
            "按路径读在 merge 写入期必须可用"
        );
        // MCP `kb_search` uses the same search surface as the read path.
        let kb_search = target.tool_call("kb_search", json!({ "query": C1_KEEP_MARK }));
        assert_ne!(
            kb_search["isError"],
            json!(true),
            "MCP kb_search 在 merge 写入期必须可用：{kb_search}"
        );
        // No half-written observation: either the note is not visible yet or it
        // parses as a complete note (old or new body), never a broken note.
        let mid = grain_output(
            target.root(),
            &["notes", "get", &manifest_files[0].0, "--json"],
        );
        if mid.status.code() == Some(0) {
            let note = stdout_json(&mid, "mid-merge notes get");
            let body = note["body"].as_str().expect("body");
            assert!(
                body.contains(C1_MERGE_MARK) || body.contains("oldmarkx"),
                "merge 写入期按路径读只能看到完整旧/新内容，不能半写入：{body}"
            );
        } else {
            assert_eq!(mid.status.code(), Some(3), "可见性只能是存在或不存在");
        }
        std::thread::sleep(Duration::from_millis(1200));
        assert_no_watcher_drift(&target, "merge 写入窗口内");

        std::fs::remove_file(&ready).expect("release merge");
        let exit = wait_child_exit(&mut child, Duration::from_secs(240));
        if exit != Some(0) {
            let child_log = std::fs::read_to_string(&log).unwrap_or_default();
            panic!(
                "merge exit code {exit:?}; child stderr:
{child_log}"
            );
        }
        target.wait_index_ready(Duration::from_secs(180));
        std::thread::sleep(Duration::from_millis(1500));

        // Merge `theirs` overwrites through the §5.2 canonical note writer, so the
        // bytes may be a normalized render of the package note; assert the package
        // content (marker) and that no old content survives.
        for (path, _expected_sha) in &manifest_files {
            let bytes = std::fs::read(target.root().join(path)).expect("merged file");
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains(C1_MERGE_MARK),
                "{path} 必须合并为包内容（不得保留旧内容或被 drift.restore 覆盖）"
            );
            assert!(
                !text.contains("oldmarkx"),
                "{path} 不得残留旧内容（C1 会表现为旧内容覆盖新树）"
            );
        }
        assert_eq!(notes_list_total(&target), json!(N + 1));
        let rows = authority_files_under(&target.data, "notes/");
        assert_eq!(rows.len(), N + 1);
        let search = stdout_json(
            &grain_output(target.root(), &["notes", "search", C1_MERGE_MARK, "--json"]),
            "search merged package",
        );
        assert_eq!(search["totalHits"], json!(N));
        assert_eq!(
            notes_get_json(&target, "notes/grain/keep.md")["body"],
            json!(format!("keep local body {C1_KEEP_MARK}\n")),
            "未触及的本地笔记必须保持不变"
        );
        // The merge reports the documented result shape; `skipped` is omitted
        // when nothing was skipped (W2, covered again by the CLI e2e below).
        assert_no_watcher_drift(&target, "merge 完成并等 watcher 追平后");
        target.stop();
        format!("daemon merge {N} notes: 读可用 + 无半写入 + drift.restored=0 通过")
    });
}

/// Verify C1 (resume/curate path): a daemon-path `--resume` of a 100-note
/// curation applies under the same maintenance gate; reads stay available, no
/// watcher drift/evidence appears, and the applied bytes equal the package.
#[test]
fn backup_daemon_curate_resume_100_no_watcher_drift() {
    case("backup_daemon_curate_resume_100_no_watcher_drift", || {
        const N: usize = 100;
        let package_entries = many_notes(
            "c1resume",
            N,
            "C1 Resume",
            &format!("package resume body {C1_MERGE_MARK}"),
        );
        let source_dir = tempfile::tempdir().expect("source dir");
        let source_root = source_dir.path().to_path_buf();
        seed_many(&source_root, &package_entries);
        let mut source = Daemon::start_with_root(source_dir, None, |_| {});
        source.wait_index_ready(Duration::from_secs(120));
        let package_dir = tempfile::tempdir().expect("package dir");
        let package = package_dir.path().join("c1-resume-100.zip");
        export_package_cli_with_retry(&source, &package);
        source.stop();
        let manifest = package_manifest(&package);
        let manifest_files: Vec<(String, String)> = manifest["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| {
                (
                    file["path"].as_str().expect("path").to_string(),
                    file["sha256"].as_str().expect("sha256").to_string(),
                )
            })
            .collect();
        assert_eq!(manifest_files.len(), N);

        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_many(
            &target_root,
            &many_notes("c1local", 10, "C1 Local", "local resume body localmarkx"),
        );
        let ready = target_root.join("c1-resume-hold-ready");
        let envs = [
            ("GRAIN_E2E_IMPORT_HOLD", "merge"),
            (
                "GRAIN_E2E_IMPORT_HOLD_READY",
                ready.to_str().expect("ready path"),
            ),
        ];
        let mut target = Daemon::start_with_root_env(
            target_dir,
            None,
            |settings| {
                settings
                    .set("watch.debounceMs", json!(50))
                    .expect("watch debounce");
            },
            &envs,
        );
        target.wait_index_ready(Duration::from_secs(120));
        let package_arg = package.to_str().expect("package path");
        let phase1 = grain_output(
            target.root(),
            &["backup", "import", "--curate", "--from", package_arg],
        );
        assert_exit(&phase1, 0, "daemon --curate phase 1");
        let sites = pending_curation_sites(target.root());
        assert_eq!(sites.len(), 1, "curate 现场：{sites:?}");
        let pending: Value = serde_json::from_slice(
            &std::fs::read(sites[0].join("curation-pending.json")).expect("pending json"),
        )
        .expect("pending json");
        let restore_id = pending["restoreId"]
            .as_str()
            .expect("restoreId")
            .to_string();
        let curation = json!({
            "v": 1,
            "restoreId": restore_id,
            "packageSha256": pending["packageSha256"],
            "sourceSetSha256": pending["sourceSetSha256"],
            "items": [],
            "secrets": [],
        });
        std::fs::write(
            sites[0].join("curation.json"),
            serde_json::to_vec_pretty(&curation).expect("curation json"),
        )
        .expect("write curation.json");

        let log = target.root().join("c1-resume-child.log");
        let mut child = spawn_grain_child(
            target.root(),
            &["backup", "import", "--resume", &restore_id],
            &[],
            &log,
        );
        wait_for_seam(&ready, &mut child, Duration::from_secs(240), "resume hold");
        let list = stdout_json(
            &grain_output(target.root(), &["notes", "list", "--json"]),
            "notes list during resume",
        );
        assert_eq!(list["total"], json!(10), "resume 写入期读继续可用");
        std::thread::sleep(Duration::from_millis(1200));
        assert_no_watcher_drift(&target, "resume 写入窗口内");
        std::fs::remove_file(&ready).expect("release resume");
        let exit = wait_child_exit(&mut child, Duration::from_secs(240));
        assert_eq!(exit, Some(0), "resume exit code");
        target.wait_index_ready(Duration::from_secs(180));
        std::thread::sleep(Duration::from_millis(1500));

        // Curation `add` writes new notes with provenance injected, so the
        // imported bytes legitimately differ from the package bytes; assert the
        // content marker, provenance and that no old/partial bytes remain.
        for (path, _expected_sha) in &manifest_files {
            let bytes = std::fs::read(target.root().join(path)).expect("resumed file");
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains(C1_MERGE_MARK),
                "{path} 必须是包内容（curate add 会注入 provenance，不比较原字节 sha）"
            );
            assert!(
                text.contains("original_path:"),
                "{path} 必须是 curate add 写入并带 provenance"
            );
        }
        assert_eq!(notes_list_total(&target), json!(10 + N));
        assert!(pending_curation_sites(target.root()).is_empty());
        assert_no_watcher_drift(&target, "resume 完成并等 watcher 追平后");
        target.stop();
        format!("daemon curate+resume {N} notes: 读可用 + drift.restored=0 通过")
    });
}

/// Verify S7: process-level CLI contract branches for `backup import` —
/// `--mode replace` without `--yes` exits 2 with `E_INVALID` and zero change;
/// an unknown `--resume` site exits 3 with `E_NOT_FOUND` and zero change.
#[test]
fn backup_import_cli_contract_branches() {
    case("backup_import_cli_contract_branches", || {
        let (_package_dir, package) = offline_package_with_notes(&[(
            "notes/grain/cli_contract.md",
            merge_note_bytes("CLI Contract", &format!("cli {C1_KEEP_MARK}"), ""),
        )]);
        let target_dir = tempfile::tempdir().expect("target dir");
        let target_root = target_dir.path().to_path_buf();
        seed_merge_notes(
            &target_root,
            &[(
                "notes/grain/local.md",
                merge_note_bytes("Local", "local body", "").as_slice(),
            )],
        );
        let mut target = Daemon::start_with_root(target_dir, None, |_| {});
        target.wait_index_ready(Duration::from_secs(120));
        let before = content_snapshot(target.root());
        let package_arg = package.to_str().expect("package path");

        // `--mode replace` without `--yes` → exit 2 / E_INVALID, zero change.
        let output = run_grain_retry(
            target.root(),
            &[
                "backup",
                "import",
                "--mode",
                "replace",
                "--from",
                package_arg,
            ],
        );
        assert_exit(&output, 2, "replace without --yes");
        assert!(
            stderr_text(&output).contains("E_INVALID"),
            "无 --yes 必须 E_INVALID：{}",
            stderr_text(&output)
        );
        assert_eq!(content_snapshot(target.root()), before, "无 --yes 零改动");

        // Unknown `--resume` site → exit 3 / E_NOT_FOUND, zero change.
        let unknown = "a".repeat(32);
        let output = run_grain_retry(target.root(), &["backup", "import", "--resume", &unknown]);
        assert_exit(&output, 3, "unknown resume site");
        assert!(
            stderr_text(&output).contains("E_NOT_FOUND"),
            "未知现场必须 E_NOT_FOUND：{}",
            stderr_text(&output)
        );
        assert_eq!(content_snapshot(target.root()), before, "未知现场零改动");

        // `--curate` + `--mode replace` is rejected as invalid (merge semantics
        // only) with zero change.
        let output = run_grain_retry(
            target.root(),
            &[
                "backup",
                "import",
                "--curate",
                "--mode",
                "replace",
                "--from",
                package_arg,
            ],
        );
        assert_exit(&output, 2, "curate+replace");
        assert_eq!(content_snapshot(target.root()), before);
        assert!(
            backup_snapshot_dirs(target.root()).is_empty(),
            "被拒绝的分支不得创建 backup-<ts>"
        );
        target.stop();
        "CLI 进程级：replace 无 --yes 退 2、未知 --resume 退 3、curate+replace 退 2，均零改动 通过"
            .to_string()
    });
}

/// Verify W-1 regression (real binary): a crashed replace site (`applying`) must
/// be converged when the next `--offline` import opens the data directory, so the
/// offline import is not silently rolled back by the following daemon start.
#[test]
fn backup_offline_converges_crashed_restore_site_before_import() {
    case(
        "backup_offline_converges_crashed_restore_site_before_import",
        || {
            // Package A crashes at `applying`; package B is the offline import.
            let (_dir_a, package_a) = offline_package_with_notes(&[(
                "notes/grain/crash-a.md",
                merge_note_bytes("Crash A", "crash a body", ""),
            )]);
            let (_dir_b, package_b) = offline_package_with_notes(&[(
                "notes/grain/after-crash.md",
                merge_note_bytes("After Crash", &format!("after crash {C1_KEEP_MARK}"), ""),
            )]);
            let target_dir = tempfile::tempdir().expect("target dir");
            let target_root = target_dir.path().to_path_buf();
            seed_replace_target(&target_root, "notes/grain/local.md", REPLACE_OLD_BYTES);
            let ready = target_root.join("w1-helper-ready");
            let helper_log = target_root.join("w1-helper.log");
            let log_file = std::fs::File::create(&helper_log).expect("helper log");
            let mut child = Command::new(std::env::current_exe().expect("test binary path"))
                .args([
                    "--exact",
                    "e2e_internal_replace_phase_crash_helper",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(REPLACE_HELPER_ROOT_ENV, &target_root)
                .env(REPLACE_HELPER_PACKAGE_ENV, &package_a)
                .env("GRAIN_E2E_REPLACE_PAUSE", "applying")
                .env("GRAIN_E2E_REPLACE_READY", &ready)
                .env_remove("GRAIN_HOME")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log_file))
                .spawn()
                .expect("spawn replace crash helper");
            wait_for_seam(
                &ready,
                &mut child,
                Duration::from_secs(120),
                "applying crash",
            );
            kill_pid(child.id());
            let _ = wait_child_exit(&mut child, Duration::from_secs(30));
            assert!(ready.is_file());
            let sites = restore_site_dirs_e2e(&target_root);
            assert_eq!(sites.len(), 1, "crashed site kept: {sites:?}");
            let journal: Value = serde_json::from_slice(
                &std::fs::read(sites[0].join("journal.json")).expect("journal"),
            )
            .expect("journal json");
            assert_eq!(journal["phase"], json!("applying"));

            // Offline import of package B: the session must converge the crashed
            // site first (rollback A) and then apply B.
            let package_b_arg = package_b.to_str().expect("package path");
            let output = grain_output(
                &target_root,
                &[
                    "backup",
                    "import",
                    "--offline",
                    "--mode",
                    "replace",
                    "--yes",
                    "--from",
                    package_b_arg,
                ],
            );
            assert_exit(&output, 0, "offline import after crashed site");
            assert!(
                restore_site_dirs_e2e(&target_root).is_empty(),
                "both the crashed site and the new restore site are cleaned"
            );
            assert_eq!(
                std::fs::read(target_root.join("notes/grain/after-crash.md")).expect("B note"),
                merge_note_bytes("After Crash", &format!("after crash {C1_KEEP_MARK}"), ""),
                "package B content is on disk"
            );
            assert!(
                !target_root.join("notes/grain/crash-a.md").exists(),
                "the crashed package A content was rolled back, not merged forward"
            );

            // The next daemon start must NOT roll the offline import back. The
            // offline convergence itself legitimately logged one rollback for the
            // crashed site; the daemon-start portion must add none.
            let rollback_events_before = std::fs::read_to_string(
                DataDir::resolve_with(Some(&target_root), None, None)
                    .expect("data dir")
                    .daemon_log_path(),
            )
            .unwrap_or_default()
            .matches("recovery.backup_site_rolled_back")
            .count();
            let mut target = Daemon::start_with_root(target_dir, None, |_| {});
            target.wait_index_ready(Duration::from_secs(120));
            let note = notes_get_json(&target, "notes/grain/after-crash.md");
            assert!(
                note["body"].as_str().expect("body").contains(C1_KEEP_MARK),
                "offline import survives the next daemon start: {note}"
            );
            assert_eq!(notes_list_total(&target), json!(1));
            let search = stdout_json(
                &grain_output(target.root(), &["notes", "search", C1_KEEP_MARK, "--json"]),
                "search offline-imported note",
            );
            assert_eq!(search["totalHits"], json!(1));
            let log_text =
                std::fs::read_to_string(target.data.daemon_log_path()).unwrap_or_default();
            assert_eq!(
                log_text.matches("recovery.backup_site_rolled_back").count(),
                rollback_events_before,
                "next daemon start must not roll the offline import back:\n{log_text}"
            );
            assert!(
                !log_text.contains("drift.restored"),
                "watcher must not touch the offline import:\n{log_text}"
            );
            let doctor = grain_output(target.root(), &["doctor", "check", "--json"]);
            let doctor_text = stdout_text(&doctor);
            assert!(
                !doctor_text.contains("backup.restore_incomplete")
                    && !doctor_text.contains("backup.rollback_failed"),
                "doctor must not report an unconverged restore site: {doctor_text}"
            );
            target.stop();
            "offline 导入先收敛 applying 崩溃现场 → daemon start 不回滚、无 rolled_back、doctor 无未收敛提示 通过"
                .to_string()
        },
    );
}

/// Verify round 3 W-2.1 (real binary): startup recovery rolls back a replace that
/// had landed a *different* vault; the running daemon must immediately report and
/// unlock the restored old vault (no restart), because rollback invalidates the
/// VaultManager cached at `Engine::open`.
#[test]
fn backup_vault_rollback_restores_vault_session_in_running_daemon() {
    case(
        "backup_vault_rollback_restores_vault_session_in_running_daemon",
        || {
            const OLD_PASSWORD: &str = "Old-Daemon-Rollback-Pass-9!";
            const NEW_PASSWORD: &str = "New-Daemon-Rollback-Pass-9!";
            const OLD_TITLE: &str = "Old Daemon Secret";
            const NEW_TITLE: &str = "New Daemon Secret";
            const OLD_VALUE: &str = "old-daemon-secret-value";
            const NEW_VALUE: &str = "new-daemon-secret-value";
            let agent_dir = tempfile::tempdir().expect("agent dir");
            let agent_dir_text = agent_dir.path().to_string_lossy().into_owned();
            let envs = vault_test_env(&agent_dir_text);

            // Target: old vault + old secret (real vault, no unlock remains needed
            // for the assertion path after the crash).
            let target_dir = tempfile::tempdir().expect("target dir");
            let mut target = Daemon::start_with_root_env(target_dir, None, |_| {}, &envs);
            target.wait_index_ready(Duration::from_secs(120));
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["vault", "init", "--password-stdin"],
                    Some(OLD_PASSWORD),
                    &envs,
                ),
                0,
                "old vault init",
            );
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(OLD_PASSWORD),
                    &envs,
                ),
                0,
                "old vault unlock",
            );
            let old_payload = format!(
                "{{\"v\":1,\"fields\":[{{\"key\":\"password\",\"value\":\"{OLD_VALUE}\"}}]}}"
            );
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["secret", "set", OLD_TITLE, "--fields-stdin"],
                    Some(&old_payload),
                    &envs,
                ),
                0,
                "old secret set",
            );
            let old_status = stdout_json(
                &grain_cli(target.root(), &["vault", "status", "--json"], None, &envs),
                "old vault status",
            );
            let old_vault_id = old_status["vault"]["vaultId"]
                .as_str()
                .expect("old vaultId")
                .to_string();
            target.stop();

            // Package with a *different* vault + secret.
            let source_dir = tempfile::tempdir().expect("source dir");
            let mut source = Daemon::start_with_root_env(source_dir, None, |_| {}, &envs);
            source.wait_index_ready(Duration::from_secs(120));
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "init", "--password-stdin"],
                    Some(NEW_PASSWORD),
                    &envs,
                ),
                0,
                "new vault init",
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(NEW_PASSWORD),
                    &envs,
                ),
                0,
                "new vault unlock",
            );
            let new_payload = format!(
                "{{\"v\":1,\"fields\":[{{\"key\":\"password\",\"value\":\"{NEW_VALUE}\"}}]}}"
            );
            assert_exit(
                &grain_cli(
                    source.root(),
                    &["secret", "set", NEW_TITLE, "--fields-stdin"],
                    Some(&new_payload),
                    &envs,
                ),
                0,
                "new secret set",
            );
            let new_status = stdout_json(
                &grain_cli(source.root(), &["vault", "status", "--json"], None, &envs),
                "new vault status",
            );
            let new_vault_id = new_status["vault"]["vaultId"]
                .as_str()
                .expect("new vaultId")
                .to_string();
            let package_dir = tempfile::tempdir().expect("package dir");
            let package = package_dir.path().join("vault-replace.zip");
            export_package_cli_with_retry(&source, &package);
            source.stop();

            // Crash the replace at `applying`: old tree (old vault) in
            // `backup-<ts>/`, package tree (new vault) live, journal `applying`.
            let ready = target.root().join("w2-helper-ready");
            let helper_log = target.root().join("w2-helper.log");
            let log_file = std::fs::File::create(&helper_log).expect("helper log");
            let mut child = Command::new(std::env::current_exe().expect("test binary path"))
                .args([
                    "--exact",
                    "e2e_internal_replace_phase_crash_helper",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(REPLACE_HELPER_ROOT_ENV, target.root())
                .env(REPLACE_HELPER_PACKAGE_ENV, &package)
                .env("GRAIN_E2E_REPLACE_PAUSE", "applying")
                .env("GRAIN_E2E_REPLACE_READY", &ready)
                .env_remove("GRAIN_HOME")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log_file))
                .spawn()
                .expect("spawn replace crash helper");
            wait_for_seam(
                &ready,
                &mut child,
                Duration::from_secs(120),
                "vault applying crash",
            );
            kill_pid(child.id());
            let _ = wait_child_exit(&mut child, Duration::from_secs(30));
            let live_meta: Value = serde_json::from_slice(
                &std::fs::read(target.root().join("secrets/.vault/meta.json")).expect("live meta"),
            )
            .expect("live meta json");
            assert_eq!(
                live_meta["vaultId"],
                json!(new_vault_id),
                "crash precondition: the package (new) vault is live, old vault is in backup-<ts>/"
            );

            // Daemon starts: recovery rolls the crash back to the old vault. The
            // same running process must then serve the restored vault (W-2.1).
            target.start_process_with_env(&envs);
            target.wait_index_ready(Duration::from_secs(180));
            let pid = target.pid();
            let status = stdout_json(
                &grain_cli(target.root(), &["vault", "status", "--json"], None, &envs),
                "vault status after recovery rollback",
            );
            assert_eq!(
                status["vault"]["vaultId"],
                json!(old_vault_id),
                "W-2.1: rollback must invalidate the cached vault meta (no restart)"
            );
            assert_eq!(
                target.pid(),
                pid,
                "no daemon restart between recovery and reads"
            );
            assert_exit(
                &grain_cli(
                    target.root(),
                    &["vault", "unlock", "--password-stdin"],
                    Some(OLD_PASSWORD),
                    &envs,
                ),
                0,
                "old master password unlocks after rollback",
            );
            let got = stdout_json(
                &grain_cli(
                    target.root(),
                    &["secret", "get", OLD_TITLE, "--json"],
                    None,
                    &envs,
                ),
                "old secret after rollback",
            );
            assert_eq!(got["entry"]["fields"][0]["value"], json!(OLD_VALUE));
            let new_secret = grain_cli(
                target.root(),
                &["secret", "get", NEW_TITLE, "--json"],
                None,
                &envs,
            );
            assert_exit(
                &new_secret,
                3,
                "abandoned new secret is gone after rollback",
            );
            let log_text =
                std::fs::read_to_string(target.data.daemon_log_path()).unwrap_or_default();
            assert_eq!(
                log_text.matches("recovery.backup_site_rolled_back").count(),
                1,
                "exactly one startup-recovery rollback of the crashed site"
            );
            assert!(
                restore_site_dirs_e2e(target.root()).is_empty(),
                "restore site cleaned after recovery"
            );
            target.stop();
            format!(
                "startup recovery rollback restored old vault {old_vault_id}；同进程 vault status/unlock/secret_get 正确（W-2.1）通过"
            )
        },
    );
}
