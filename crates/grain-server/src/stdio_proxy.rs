//! `grain mcp stdio`: NDJSON proxy that connects to the daemon `/mcp` endpoint
//! and mirrors the P0 tool list; stdout carries only protocol frames, EOF exits 0
//! (`docs/architecture.md` §6.14).
//!
//! §6.14 step 1: the proxy ensures the daemon first. When no daemon answers it
//! spawns the documented background starter (`<current exe> --data-dir <root>
//! daemon start`) with its stdin/stdout/stderr fully redirected away from the
//! proxy's stdio, waits for readiness within `daemon.startTimeoutSeconds`, and
//! fails with an actionable `E_IO`/`E_LOCKED` (exit 3) if the daemon cannot be
//! started. Detaching the daemon itself stays the CLI's job: the proxy only
//! spawns that starter and reaps it, so no child outlives the handshake.
//!
//! The proxy is a pure client of the daemon: it never owns data and never writes
//! diagnostics to stdout. The stdio handler advertises only 2026-07-28 so legacy
//! `initialize` clients are rejected here too (§8.4).

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use grain_core::config::Settings;
use grain_core::error::GrainError;
use grain_core::ipc_client;
use grain_core::layout::DataDir;
use grain_core::types::Health;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData as McpError, Peer, RoleClient, RoleServer,
    ServerHandler,
};
use serde_json::{json, Value};

/// Timeout for establishing the daemon MCP connection at proxy startup.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Readiness/starter polling interval while the daemon starts.
const STARTUP_POLL: Duration = Duration::from_millis(50);
/// Upper bound on reaping the starter after readiness (it exits right away).
const STARTER_REAP_TIMEOUT: Duration = Duration::from_secs(10);
/// Lines of the startup log appended to actionable startup errors.
const STARTUP_LOG_TAIL_LINES: usize = 5;
/// Startup-time child stdout/stderr log written by `grain daemon start`
/// (mirrors the CLI's `daemon.stdio.log`: the server `Logger` owns `daemon.log`,
/// so startup diagnostics only land in this file, §4.6).
const DAEMON_STDIO_LOG_NAME: &str = "daemon.stdio.log";

/// Result alias that keeps the stable Grain error contract.
type GrainResult<T> = std::result::Result<T, GrainError>;

/// Run the stdio proxy; returns the process exit code (EOF => 0).
pub fn run(data_dir: Option<PathBuf>) -> i32 {
    match run_inner(data_dir) {
        Ok(()) => 0,
        Err(error) => {
            // stderr only: stdout is reserved for JSON-RPC frames.
            eprintln!("{error}");
            error.exit_code()
        }
    }
}

fn run_inner(data_dir: Option<PathBuf>) -> GrainResult<()> {
    let data = DataDir::resolve(data_dir.as_deref())?;
    // §6.14 step 1: ensure the daemon before opening the /mcp client. When it is
    // already up this only waits for readiness (startup recovery window).
    let health = ensure_daemon(&data)?;
    let record = ipc_client::read_daemon_record(&data)?.ok_or_else(|| {
        GrainError::io_reason(
            "daemon_record",
            "daemon.json 不可读（daemon 可能正在退出）；请重试",
        )
    })?;
    let token = ipc_client::read_token(&data)?;
    let url = format!("http://127.0.0.1:{}/mcp", record.port);
    eprintln!(
        "grain mcp stdio: daemon 已就绪（v{}，{}），连接 /mcp",
        health.version, health.protocol_version
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| {
            GrainError::io_reason("runtime", format!("创建 tokio runtime 失败: {error}"))
        })?;
    runtime.block_on(run_async(url, token, data.clone()))
}

// ---------------------------------------------------------------------------
// Daemon ensure (§6.14 step 1)
// ---------------------------------------------------------------------------

/// Ensure a ready daemon exists for `data` before the proxy connects.
fn ensure_daemon(data: &DataDir) -> GrainResult<Health> {
    if ipc_client::is_running(data) {
        // Common case: never spawn a second daemon (the single-instance lock is
        // the authority); waiting also covers a daemon still finishing startup
        // recovery before it reports `ready`.
        return ipc_client::wait_until_ready(data);
    }
    start_daemon(data)
}

/// Start the daemon through the documented background CLI path, then wait for
/// readiness within `daemon.startTimeoutSeconds`.
fn start_daemon(data: &DataDir) -> GrainResult<Health> {
    if !data.root().is_dir() {
        return Err(GrainError::io_reason(
            "data_dir_missing",
            format!(
                "数据目录不存在：{}；stdio 代理需要已存在的数据目录（Grain 不自动创建数据根目录）。请先创建该目录，或改用 --data-dir 指向已有目录。",
                data.display()
            ),
        ));
    }
    eprintln!("grain mcp stdio: daemon 未运行，正在启动（首次启动/恢复可能需要一些时间）…");
    let mut starter = spawn_daemon_starter(data)?;
    wait_for_started_daemon(data, &mut starter)
}

/// Spawn the documented background starter (`grain --data-dir <root> daemon
/// start`) for `data`.
///
/// The starter's stdio is fully redirected: its stdout must never mix with the
/// JSON-RPC frames on our stdout, its stdin must never compete with the MCP
/// client's frames, and its stderr diagnostics are read back from
/// `.grain/daemon.stdio.log`. Detaching the actual daemon stays in the CLI.
fn spawn_daemon_starter(data: &DataDir) -> GrainResult<Child> {
    let exe = std::env::current_exe().map_err(|error| {
        GrainError::io_reason(
            "daemon_exe",
            format!("无法定位 grain 可执行文件：{error}；无法自动启动 daemon"),
        )
    })?;
    let mut command = daemon_start_command(&exe, data.root());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_hidden(&mut command);
    // Windows inherits every inheritable handle into a spawned process. Without
    // this guard the starter -- and the detached daemon it spawns -- would keep
    // an MCP host's stdout/stderr pipe handles open, so the host could never
    // observe EOF when this proxy exits. Same mitigation the CLI applies to
    // `grain daemon start` (§4.6); no other spawn runs concurrently here.
    #[cfg(windows)]
    let inherit_guard = windows_handle::InheritGuard::suppress();
    let spawned = command.spawn();
    #[cfg(windows)]
    drop(inherit_guard);
    spawned.map_err(|error| {
        GrainError::io_reason(
            "daemon_spawn",
            format!(
                "无法启动 daemon 启动进程（{}）：{error}；请检查可执行文件权限与防病毒软件，或手动执行 grain --data-dir {} daemon start",
                exe.display(),
                data.display()
            ),
        )
    })
}

/// The documented background starter command line; background detaching is the
/// CLI's job, so `--foreground` must never be passed here.
fn daemon_start_command(exe: &Path, root: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .arg("--data-dir")
        .arg(root)
        .arg("daemon")
        .arg("start");
    grain_core::platform::configure_spawned_daemon(&mut command);
    command
}

/// Avoid a console window flash when an MCP host starts the proxy without a
/// console (the starter itself is console-less and exits after the handshake).
#[cfg(windows)]
fn configure_hidden(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_hidden(command: &mut Command) {
    let _ = command;
}

/// Wait for the freshly spawned starter's daemon to report ready.
///
/// The starter exits non-zero when its own readiness wait fails, which lets the
/// proxy fail fast with an actionable error instead of blocking the full
/// budget; a clean exit means the CLI already observed `ready`.
fn wait_for_started_daemon(data: &DataDir, starter: &mut Child) -> GrainResult<Health> {
    let timeout = startup_timeout(data)?;
    let deadline = Instant::now() + timeout;
    loop {
        match ipc_client::http_health(data) {
            Ok(Some(health)) if health.ready => {
                reap_starter(starter);
                return Ok(health);
            }
            _ => {}
        }
        match starter.try_wait() {
            Ok(Some(status)) if status.success() => {
                // The CLI reports success only after its own readiness wait; a
                // transient record read here must not fake a start failure, so
                // fall back to the canonical readiness wait.
                return ipc_client::wait_until_ready(data);
            }
            Ok(Some(status)) => {
                return Err(daemon_start_failure(
                    data,
                    StartFailureCause::Exited(status.code()),
                ))
            }
            Ok(None) => {}
            Err(error) => {
                let _ = starter.kill();
                let _ = starter.wait();
                return Err(GrainError::io_reason(
                    "daemon_starter_wait",
                    format!(
                        "无法等待 daemon 启动进程：{error}；请手动执行 grain --data-dir {} daemon start 后重试",
                        data.display()
                    ),
                ));
            }
        }
        if Instant::now() >= deadline {
            let _ = starter.kill();
            let _ = starter.wait();
            return Err(daemon_start_failure(
                data,
                StartFailureCause::TimedOut(timeout),
            ));
        }
        std::thread::sleep(STARTUP_POLL);
    }
}

/// Reap the starter after readiness; kill it only if it somehow hangs.
fn reap_starter(starter: &mut Child) {
    let deadline = Instant::now() + STARTER_REAP_TIMEOUT;
    loop {
        match starter.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(STARTUP_POLL),
            _ => {
                let _ = starter.kill();
                let _ = starter.wait();
                return;
            }
        }
    }
}

/// Readiness budget from `daemon.startTimeoutSeconds` (§6.14 step 1).
fn startup_timeout(data: &DataDir) -> GrainResult<Duration> {
    let settings = Settings::load(&data.settings_path())?;
    Ok(Duration::from_secs(
        settings.daemon_start_timeout_secs().max(1),
    ))
}

/// Why the background starter did not bring the daemon up.
enum StartFailureCause {
    /// The starter process exited before readiness (exit code when available).
    Exited(Option<i32>),
    /// The `daemon.startTimeoutSeconds` budget expired.
    TimedOut(Duration),
}

/// Actionable error for a failed daemon start (`E_LOCKED` for lock conflicts,
/// otherwise `E_IO`; both exit 3).
///
/// The starter's stderr is discarded (stdout/stdin discipline), so the reason is
/// recovered from the startup log tail written by `grain daemon start` (§4.6
/// "启动失败").
fn daemon_start_failure(data: &DataDir, cause: StartFailureCause) -> GrainError {
    let tail = startup_log_tail(data);
    let locked = tail.iter().any(|line| {
        line.contains("E_LOCKED") || line.contains("已有 Grain 在运行") || line.contains("单实例锁")
    });
    let hint = match cause {
        StartFailureCause::Exited(Some(code)) => {
            format!("grain daemon start 在就绪前退出（退出码 {code}）")
        }
        StartFailureCause::Exited(None) => "grain daemon start 在就绪前退出".to_string(),
        StartFailureCause::TimedOut(budget) => {
            format!("daemon 未在 {} 秒内就绪", budget.as_secs())
        }
    };
    let mut message = format!(
        "stdio 代理无法启动 daemon：{hint}；请运行 `grain daemon logs` 查看日志，或手动执行 `grain --data-dir {} daemon start` 排查",
        data.display()
    );
    if !tail.is_empty() {
        message.push_str("\n最近 daemon 启动日志：");
        for line in tail {
            message.push_str("\n  ");
            message.push_str(&line);
        }
    }
    if locked {
        GrainError::locked(None, message)
    } else {
        GrainError::io_reason("daemon_start_failed", message)
    }
}

/// Last few lines of the CLI's startup stdio log (best-effort, never fatal).
fn startup_log_tail(data: &DataDir) -> Vec<String> {
    let path = data.grain_dir().join(DAEMON_STDIO_LOG_NAME);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let start = text.lines().count().saturating_sub(STARTUP_LOG_TAIL_LINES);
    text.lines().skip(start).map(str::to_string).collect()
}

/// Minimal Win32 bindings used only to stop the daemon starter from inheriting
/// this process's std handles on Windows (`std` exposes no way to restrict
/// inherited handles). Mirrors `grain-cli`'s guard for `grain daemon start`.
#[cfg(windows)]
mod windows_handle {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // (DWORD)-10
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // (DWORD)-12
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    #[allow(non_snake_case)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> Handle;
        fn SetHandleInformation(object: Handle, mask: u32, flags: u32) -> i32;
    }

    /// Clears `HANDLE_FLAG_INHERIT` on this process's std handles until dropped.
    pub(super) struct InheritGuard {
        handles: Vec<Handle>,
    }

    impl InheritGuard {
        pub(super) fn suppress() -> Self {
            let mut handles = Vec::new();
            for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: `GetStdHandle` only reads this process's std-handle
                // table; `SetHandleInformation` changes the inherit flag of a
                // handle owned by this process. Console handles that cannot be
                // made non-inheritable return 0 and are skipped.
                unsafe {
                    let handle = GetStdHandle(std_handle);
                    if handle.is_null() || handle as isize == -1 {
                        continue;
                    }
                    if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) != 0 {
                        handles.push(handle);
                    }
                }
            }
            Self { handles }
        }
    }

    impl Drop for InheritGuard {
        fn drop(&mut self) {
            for handle in &self.handles {
                // SAFETY: these handles came from `GetStdHandle` in `suppress`
                // and are still owned by this process; the call restores the
                // previous inheritable flag.
                unsafe {
                    SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                }
            }
        }
    }
}

async fn run_async(url: String, token: String, data: DataDir) -> GrainResult<()> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
    );
    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        ().serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        ),
    )
    .await
    .map_err(|_| {
        GrainError::io_reason(
            "mcp_connect_timeout",
            "连接 daemon /mcp 超时；请检查 daemon 状态",
        )
    })?
    .map_err(|error| {
        GrainError::io_reason("mcp_connect", format!("连接 daemon /mcp 失败: {error}"))
    })?;

    // Snapshot the daemon tool surface (stateless protocol: no list_changed).
    let tools = connected.list_all_tools().await.map_err(|error| {
        GrainError::io_reason("mcp_tools", format!("读取 daemon 工具列表失败: {error}"))
    })?;
    eprintln!(
        "grain mcp stdio: 已镜像 {} 个工具：{}",
        tools.len(),
        tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let secret_tools: Vec<String> = tools
        .iter()
        .map(|tool| tool.name.to_string())
        .filter(|name| grain_core::constants::SECRET_TOOLS.contains(&name.as_str()))
        .collect();
    let handler = StdioProxy {
        peer: connected.peer().clone(),
        tools,
        data,
        secret_tools,
    };

    let running = rmcp::serve_server(handler, rmcp::transport::stdio())
        .await
        .map_err(|error| {
            GrainError::io_reason("stdio_serve", format!("启动 stdio MCP 服务失败: {error}"))
        })?;
    // EOF on stdin is the graceful shutdown signal (Windows has no SIGTERM).
    let _ = running.waiting().await;
    // Close the daemon connection; no child processes are left behind.
    let _ = connected.cancel().await;
    eprintln!("grain mcp stdio: stdin 已关闭，代理退出");
    Ok(())
}

/// stdio MCP server that mirrors the daemon tool list and forwards calls.
#[derive(Clone)]
struct StdioProxy {
    peer: Peer<RoleClient>,
    tools: Vec<Tool>,
    data: DataDir,
    /// Secret tools are executed locally over IPC (channel `mcp`): the stdio
    /// transport has no request headers, so the HTTP agent-key gate does not
    /// apply and only the human unlock session authorizes them (`§8.4`).
    secret_tools: Vec<String>,
}

impl ServerHandler for StdioProxy {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "grain-stdio-proxy",
                grain_core::version(),
            ))
            .with_instructions(
                "Grain 本地知识库 stdio 代理：工具列表与 daemon /mcp 一致，调用原样转发。",
            )
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        // The proxy narrows the advertised set just like the daemon does.
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|tool| tool.name == name).cloned()
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.secret_tools.iter().any(|name| name == &request.name) {
            return self.call_secret_tool(request).await;
        }
        // Forward content/structuredContent/isError unchanged.
        let result: CallToolResult = self.peer.call_tool(request).await.map_err(|error| {
            McpError::internal_error(format!("转发 tools/call 到 daemon 失败: {error}"), None)
        })?;
        Ok(result.into())
    }
}

/// One successful local tool outcome (text + optional structured content).
struct ToolSuccess {
    text: String,
    structured: Option<Value>,
}

impl StdioProxy {
    /// Execute a `secret_*` tool over the local IPC surface.
    ///
    /// The daemon-side single writer, audit fail-closed ordering and AAD
    /// decryption are reused as-is; reads pass `channel="mcp"` so the audit
    /// record is attributed to the stdio MCP client (`§8.4`, design D7/D8).
    async fn call_secret_tool(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        let arguments = request.arguments.unwrap_or_default();
        let data = self.data.clone();
        let outcome =
            tokio::task::spawn_blocking(move || secret_tool_via_ipc(&data, &name, arguments))
                .await
                .map_err(|error| {
                    McpError::internal_error(format!("secret 工具执行失败: {error}"), None)
                })?;
        let result = match outcome {
            Ok(success) => {
                let mut result = CallToolResult::success(vec![ContentBlock::text(success.text)]);
                result.structured_content = success.structured;
                result
            }
            Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                "错误 [{}]: {}",
                error.code.as_str(),
                error.message
            ))]),
        };
        Ok(result.into())
    }
}

/// IPC method used by each stdio secret tool.
fn secret_ipc_method(name: &str) -> Option<&'static str> {
    match name {
        "secret_list" => Some("vault.list"),
        "secret_get" => Some("vault.get"),
        "secret_set" => Some("vault.set"),
        "secret_delete" => Some("vault.delete"),
        "secret_resolve" => Some("vault.resolve"),
        _ => None,
    }
}

fn invalid_field(field: &str, message: impl Into<String>) -> GrainError {
    GrainError::invalid_field(field, message)
}

fn require_string(arguments: &JsonObject, field: &str) -> Result<String, GrainError> {
    match arguments.get(field) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(Value::Null) | None => Err(invalid_field(field, format!("缺少必填字段 {field}"))),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

fn optional_string(arguments: &JsonObject, field: &str) -> Result<Option<String>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

fn optional_usize(arguments: &JsonObject, field: &str) -> Result<Option<usize>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|number| Some(number as usize))
            .ok_or_else(|| invalid_field(field, format!("{field} 必须是整数"))),
    }
}

fn string_array(arguments: &JsonObject, field: &str) -> Result<Vec<String>, GrainError> {
    let Some(Value::Array(items)) = arguments.get(field) else {
        return Err(invalid_field(field, format!("{field} 必须是字符串数组")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(
            item.as_str()
                .ok_or_else(|| invalid_field(field, format!("{field} 的元素必须是字符串")))?
                .to_string(),
        );
    }
    Ok(out)
}

/// Run one secret tool synchronously over IPC (called on the blocking pool).
fn secret_tool_via_ipc(
    data: &DataDir,
    name: &str,
    arguments: JsonObject,
) -> Result<ToolSuccess, GrainError> {
    let Some(method) = secret_ipc_method(name) else {
        return Err(GrainError::unsupported(format!("未知 secret 工具：{name}")));
    };
    let params = build_secret_params(name, &arguments)?;
    let mut client = grain_core::ipc_client::IpcClient::connect(data)?;
    let value = client.call_raw(method, Some(params))?;
    shape_secret_result(name, value)
}

fn build_secret_params(name: &str, arguments: &JsonObject) -> Result<Value, GrainError> {
    match name {
        "secret_list" => {
            for key in arguments.keys() {
                if key != "limit" && key != "offset" {
                    return Err(invalid_field(key, format!("未知参数：{key}")));
                }
            }
            Ok(json!({
                "limit": optional_usize(arguments, "limit")?,
                "offset": optional_usize(arguments, "offset")?,
            }))
        }
        "secret_get" => {
            for key in arguments.keys() {
                if key != "title" && key != "field" {
                    return Err(invalid_field(key, format!("未知参数：{key}")));
                }
            }
            Ok(json!({
                "title": require_string(arguments, "title")?,
                "field": optional_string(arguments, "field")?,
                "channel": "mcp",
            }))
        }
        "secret_set" => {
            for key in arguments.keys() {
                if key != "title" && key != "fields" {
                    return Err(invalid_field(key, format!("未知参数：{key}")));
                }
            }
            let title = require_string(arguments, "title")?;
            let Some(Value::Array(items)) = arguments.get("fields") else {
                return Err(invalid_field("fields", "fields 必须是有序数组"));
            };
            let mut fields = Vec::with_capacity(items.len());
            for item in items {
                let Some(object) = item.as_object() else {
                    return Err(invalid_field(
                        "fields",
                        "fields 的元素必须是 {key,value} 对象",
                    ));
                };
                let key = object
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_field("fields", "fields[].key 必须是字符串"))?;
                let value = object
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_field("fields", "fields[].value 必须是字符串"))?;
                fields.push(json!({"key": key, "value": value}));
            }
            Ok(json!({"title": title, "fields": fields}))
        }
        "secret_delete" => {
            for key in arguments.keys() {
                if key != "title" {
                    return Err(invalid_field(key, format!("未知参数：{key}")));
                }
            }
            Ok(json!({"title": require_string(arguments, "title")?}))
        }
        "secret_resolve" => {
            for key in arguments.keys() {
                if key != "refs" {
                    return Err(invalid_field(key, format!("未知参数：{key}")));
                }
            }
            Ok(json!({
                "refs": string_array(arguments, "refs")?,
                "channel": "mcp",
            }))
        }
        other => Err(GrainError::unsupported(format!(
            "未知 secret 工具：{other}"
        ))),
    }
}

fn shape_secret_result(name: &str, value: Value) -> Result<ToolSuccess, GrainError> {
    let decode_error = |error: serde_json::Error| {
        GrainError::io_reason("mcp_decode", format!("secret 工具结果格式非法: {error}"))
    };
    Ok(match name {
        "secret_list" => {
            let result: grain_core::vault::VaultList =
                serde_json::from_value(value).map_err(decode_error)?;
            let mut text = format!(
                "共 {} 个密码条目（本页 {} 个，仅明文元数据，无需解锁）：\n",
                result.total,
                result.entries.len()
            );
            for entry in &result.entries {
                text.push_str(&format!("{}  {}\n", entry.path, entry.title));
            }
            ToolSuccess {
                text,
                structured: Some(serde_json::to_value(&result).map_err(decode_error)?),
            }
        }
        "secret_get" => {
            let result: grain_core::secrets::service::SecretGetResult =
                serde_json::from_value(value).map_err(decode_error)?;
            let mut text = String::new();
            for field in &result.entry.fields {
                text.push_str(&format!("{}\t{}\n", field.key, field.value));
            }
            ToolSuccess {
                text,
                structured: Some(serde_json::to_value(&result).map_err(decode_error)?),
            }
        }
        "secret_set" => {
            let result: grain_core::secrets::service::SecretSetOutcome =
                serde_json::from_value(value).map_err(decode_error)?;
            ToolSuccess {
                text: format!("{}: {}", result.action, result.path),
                structured: Some(serde_json::to_value(&result).map_err(decode_error)?),
            }
        }
        "secret_delete" => {
            let result: grain_core::secrets::service::SecretDeleteOutcome =
                serde_json::from_value(value).map_err(decode_error)?;
            ToolSuccess {
                text: format!("已删除 {}（回收站 {}）", result.path, result.trash_id),
                structured: Some(serde_json::to_value(&result).map_err(decode_error)?),
            }
        }
        "secret_resolve" => {
            let result: grain_core::secrets::service::SecretResolveOutcome =
                serde_json::from_value(value).map_err(decode_error)?;
            let mut text = format!(
                "解析完成：成功 {} 条，未解析 {} 条\n",
                result.resolved.len(),
                result.unresolved.len()
            );
            for resolved in &result.resolved {
                text.push_str(&format!("+ {}\n", resolved.reference));
                for field in &resolved.fields {
                    text.push_str(&format!("  {}\t{}\n", field.key, field.value));
                }
            }
            for unresolved in &result.unresolved {
                text.push_str(&format!(
                    "- {}（{}）\n",
                    unresolved.reference, unresolved.reason
                ));
            }
            ToolSuccess {
                text,
                structured: Some(serde_json::to_value(&result).map_err(decode_error)?),
            }
        }
        other => {
            return Err(GrainError::unsupported(format!(
                "未知 secret 工具：{other}"
            )));
        }
    })
}

/// The only protocol revision the proxy advertises (used by tests).
#[cfg(test)]
pub(crate) const ADVERTISED_PROTOCOL_VERSION: &str = grain_core::constants::PROTOCOL_VERSION;

#[cfg(test)]
mod tests {
    use super::*;
    use grain_core::constants::PROTOCOL_VERSION;
    use grain_core::error::ErrorCode;

    #[test]
    fn proxy_advertises_only_the_stateless_revision() {
        assert_eq!(ADVERTISED_PROTOCOL_VERSION, "2026-07-28");
        assert_eq!(ProtocolVersion::V_2026_07_28.as_str(), PROTOCOL_VERSION);
    }

    #[test]
    fn stdout_is_not_used_for_diagnostics() {
        // Guard against future refactors: the proxy must never print to stdout.
        // (`eprintln!` is fine; only a bare `println!` call is forbidden.)
        let source = include_str!("stdio_proxy.rs");
        let forbidden = concat!("print", "ln!(");
        let offending = source.lines().find(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with(forbidden)
        });
        assert!(
            offending.is_none(),
            "stdio proxy must not write to stdout outside JSON-RPC frames: {offending:?}"
        );
    }

    fn temp_data_dir() -> (tempfile::TempDir, DataDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        (dir, data)
    }

    #[test]
    fn daemon_start_command_matches_documented_cli_path() {
        let exe = Path::new("grain");
        let root = Path::new("data-root");
        let command = daemon_start_command(exe, root);
        assert_eq!(command.get_program(), exe.as_os_str());
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--data-dir", "data-root", "daemon", "start"]);
        // Background detaching is the CLI's job; a foreground daemon would never
        // return and must never be spawned by the proxy (§4.6/§6.14 step 1).
        assert!(!args.iter().any(|arg| arg == "--foreground"));
    }

    #[test]
    fn startup_timeout_uses_daemon_start_budget() {
        let (_dir, data) = temp_data_dir();
        // Missing settings mean the documented default (120 s), not zero/panic.
        assert_eq!(
            startup_timeout(&data).expect("timeout"),
            Duration::from_secs(grain_core::constants::DAEMON_START_TIMEOUT_SECONDS)
        );
        let mut settings = Settings::new();
        settings
            .set("daemon.startTimeoutSeconds", serde_json::json!(7))
            .expect("valid timeout");
        settings.save(&data.settings_path()).expect("save settings");
        assert_eq!(
            startup_timeout(&data).expect("timeout"),
            Duration::from_secs(7)
        );
    }

    fn write_startup_log(data: &DataDir, text: &str) {
        std::fs::create_dir_all(data.grain_dir()).expect("grain dir");
        std::fs::write(data.grain_dir().join(DAEMON_STDIO_LOG_NAME), text).expect("startup log");
    }

    #[test]
    fn locked_startup_failure_maps_to_e_locked_with_exit_code_3() {
        let (_dir, data) = temp_data_dir();
        write_startup_log(
            &data,
            "2026-12-05T00:00:00Z ERROR pid=1 错误 [E_LOCKED]: 该数据目录已有 Grain 在运行（pid 4242）\n",
        );
        let error = daemon_start_failure(&data, StartFailureCause::Exited(Some(3)));
        assert_eq!(error.code, ErrorCode::Locked);
        assert_eq!(error.exit_code(), 3);
        assert!(error.message.contains("daemon logs"), "{}", error.message);
        assert!(error.message.contains("E_LOCKED"), "{}", error.message);
    }

    #[test]
    fn generic_startup_failure_is_actionable_io_with_exit_code_3() {
        let (_dir, data) = temp_data_dir();
        write_startup_log(
            &data,
            "2026-12-05T00:00:00Z ERROR pid=1 错误 [E_IO]: 无法监听 HTTP 127.0.0.1:47821：端口被占用\n",
        );
        let error =
            daemon_start_failure(&data, StartFailureCause::TimedOut(Duration::from_secs(5)));
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("daemon_start_failed"));
        assert_eq!(error.exit_code(), 3);
        assert!(error.message.contains("5 秒"), "{}", error.message);
        assert!(error.message.contains("daemon start"), "{}", error.message);
        assert!(error.message.contains("E_IO"), "{}", error.message);
    }

    #[test]
    fn missing_data_dir_fails_fast_with_exit_code_3() {
        // A nonexistent data root cannot host a daemon; the proxy must fail
        // actionably (exit 3) instead of spawning a starter or hanging.
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("missing-data-root");
        assert_eq!(run(Some(missing)), 3);
    }
}
