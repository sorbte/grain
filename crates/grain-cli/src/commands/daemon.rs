//! `grain daemon` lifecycle (`docs/architecture.md` §4.6/§7.1).
//!
//! `start`/`ensure`/`restart` spawn `<current exe> --data-dir <root> daemon start
//! --foreground` detached (Windows `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`,
//! Linux `setsid`), redirect its stdout/stderr to `.grain/daemon.stdio.log`, then
//! poll `/health` until ready within `daemon.startTimeoutSeconds`.
//!
//! §4.6 says the background child's stdout/stderr are redirected to
//! `.grain/daemon.log`. Implementation refinement: the server's own `Logger`
//! owns `.grain/daemon.log` and rotates it at runtime, and a long-lived append
//! handle from the CLI can block that rotation on Windows. The CLI therefore
//! redirects startup-time stdio to `.grain/daemon.stdio.log` (append, private
//! permissions) and leaves `daemon.log` exclusively to the server. `daemon logs`
//! and start-failure errors read both files, so startup errors stay visible.
//!
//! `status`, `stop`, `restart`, `logs` and `set-port` are the documented control
//! commands that may run locally; everything else goes through the daemon IPC.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use grain_core::config::Settings;
use grain_core::error::{GrainError, Result};
use grain_core::ipc_client;
use grain_core::layout::DataDir;
use grain_core::types::{Health, HealthState};

use crate::output;
use crate::DaemonSub;

/// Startup-time child stdout/stderr file (the server `Logger` owns `daemon.log`).
pub(crate) const DAEMON_STDIO_LOG_NAME: &str = "daemon.stdio.log";
/// `daemon logs` shows the most recent lines across rotated files.
const LOG_TAIL_LINES: usize = 200;
/// Only the tail of each log file is read, keeping `daemon logs` cheap.
const TAIL_READ_BYTES: u64 = 256 * 1024;
/// Graceful shutdown budget (§4.3) plus scheduling margin.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(100);
const FOLLOW_POLL: Duration = Duration::from_millis(250);
/// Repair hints shown by `daemon status` while the daemon is degraded
/// (`docs/architecture.md` §4.3 step 11: `grain daemon restart` / `grain index
/// rebuild`; both are P0 CLI commands).
const DEGRADED_REPAIR_HINT: &str =
    "grain daemon restart（重启时自动执行 recovery）；索引未就绪时再运行 grain index rebuild";

#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

pub(crate) fn run(data_dir: &DataDir, sub: &DaemonSub) -> Result<i32> {
    match sub {
        DaemonSub::Start { foreground } => {
            if *foreground {
                return Err(GrainError::unsupported(
                    "daemon start --foreground 由 grain 二进制直接执行；CLI 分发层不处理",
                ));
            }
            start(data_dir)
        }
        DaemonSub::Ensure => ensure(data_dir),
        DaemonSub::Status => status(data_dir),
        DaemonSub::Stop => stop_cmd(data_dir),
        DaemonSub::Restart => restart(data_dir),
        DaemonSub::Logs { follow } => logs(data_dir, *follow),
        DaemonSub::SetPort { port } => set_port(data_dir, *port),
    }
}

// ---------------------------------------------------------------------------
// start / ensure / restart

fn start(data_dir: &DataDir) -> Result<i32> {
    if ipc_client::is_running(data_dir) {
        let _ = wait_ready(data_dir, None)?;
        output::print_line(&format!("daemon 已在运行（{}）", daemon_url(data_dir)));
        return Ok(0);
    }
    eprintln!("正在启动 daemon…");
    start_and_wait(data_dir)?;
    print_started(data_dir);
    Ok(0)
}

fn ensure(data_dir: &DataDir) -> Result<i32> {
    if ipc_client::is_running(data_dir) {
        let _ = wait_ready(data_dir, None)?;
        output::print_line(&format!(
            "daemon 已运行且已就绪（{}）",
            daemon_url(data_dir)
        ));
        return Ok(0);
    }
    eprintln!("daemon 未运行，正在启动…");
    start_and_wait(data_dir)?;
    print_started(data_dir);
    Ok(0)
}

fn restart(data_dir: &DataDir) -> Result<i32> {
    stop_impl(data_dir, false)?;
    eprintln!("正在启动 daemon…");
    start_and_wait(data_dir)?;
    output::print_line(&format!("daemon 已重启（{}）", daemon_url(data_dir)));
    Ok(0)
}

fn print_started(data_dir: &DataDir) {
    output::print_line(&format!("daemon 已就绪（{}）", daemon_url(data_dir)));
    if let Ok(Some(record)) = ipc_client::read_daemon_record(data_dir) {
        if let Some(pid) = record.pid {
            output::print_line(&format!("pid: {pid}"));
        }
        output::print_line(&format!("port: {}", record.port));
    }
}

/// Start a detached daemon if needed and wait for readiness.
///
/// Used by read/write commands through [`crate::commands::connect`]: read-only
/// commands may start the daemon and create `.grain/` runtime directories, but
/// never the `notes/`/`secrets/` skeleton (§4.6).
pub(crate) fn stage_daemon(data_dir: &DataDir) -> Result<()> {
    eprintln!("daemon 未运行，正在启动（首次启动/恢复可能需要一些时间）…");
    start_and_wait(data_dir)?;
    Ok(())
}

fn start_and_wait(data_dir: &DataDir) -> Result<Health> {
    let mut child = spawn_background(data_dir)?;
    // Keep the child handle while polling: a startup that dies immediately (port
    // in use, lock, permissions) must return an actionable error right away
    // instead of waiting for the full `daemon.startTimeoutSeconds` budget
    // (design D8 low-risk fix).
    let result = wait_ready(data_dir, Some(&mut child));
    // The daemon is detached: on success (or on timeout) the handle is simply
    // dropped. On early exit the child has already been reaped by `try_wait`.
    drop(child);
    result
}

fn wait_ready(data_dir: &DataDir, child: Option<&mut std::process::Child>) -> Result<Health> {
    let result = match child {
        Some(child) => ipc_client::wait_until_ready_abortable(data_dir, child),
        None => ipc_client::wait_until_ready(data_dir),
    };
    result.map_err(|error| {
        let detail = if error.reason() == Some(ipc_client::DAEMON_CHILD_EXITED_REASON) {
            // The child exited before readiness: name the concrete cause/log tail
            // instead of claiming a timeout.
            startup_child_exit_message(data_dir, &error.message)
        } else {
            let budget = start_timeout_secs(data_dir);
            startup_failure_message(data_dir, budget, &error.message)
        };
        GrainError::io_reason("daemon_start_failed", detail)
    })
}

/// Actionable message for a daemon child that exited before readiness.
///
/// The detached child reports the concrete startup error (bind/lock/permission)
/// on its own stderr, which the CLI redirects to `daemon.stdio.log`; the log tail
/// is appended so the failure is diagnosable without another command.
fn startup_child_exit_message(data_dir: &DataDir, detail: &str) -> String {
    let mut message = format!(
        "daemon 在就绪前退出：{detail}；可运行 `grain daemon logs` 查看日志（{}）",
        data_dir.daemon_log_path().display()
    );
    append_log_tail(&mut message, data_dir);
    message
}

/// Actionable startup-failure message. The detached child cannot report its own
/// failure to this process, so the reason (port in use, lock, permissions, ...)
/// is taken from the daemon log tail (§4.6 "启动失败").
fn startup_failure_message(data_dir: &DataDir, budget: u64, detail: &str) -> String {
    let mut message = format!(
        "daemon 未能在 {budget} 秒内就绪：{detail}；可运行 `grain daemon logs` 查看日志（{}）",
        data_dir.daemon_log_path().display()
    );
    append_log_tail(&mut message, data_dir);
    message
}

fn append_log_tail(message: &mut String, data_dir: &DataDir) {
    let tail = tail_log_lines(data_dir, 5).unwrap_or_default();
    if !tail.is_empty() {
        message.push_str("\n最近 daemon 日志：");
        for line in tail {
            message.push_str("\n  ");
            message.push_str(&line);
        }
    }
}

fn start_timeout_secs(data_dir: &DataDir) -> u64 {
    Settings::load(&data_dir.settings_path())
        .map(|settings| settings.daemon_start_timeout_secs())
        .unwrap_or(grain_core::constants::DAEMON_START_TIMEOUT_SECONDS)
}

/// Spawn the detached background daemon process (§4.6).
///
/// Returns the child handle so `daemon start/ensure` can detect an immediate
/// startup failure (`try_wait`) instead of polling the full start budget.
fn spawn_background(data_dir: &DataDir) -> Result<std::process::Child> {
    if !data_dir.root().is_dir() {
        // §4.6: `daemon start/ensure` creates the data directory root (and then
        // only `.grain/`, never the `notes/`/`secrets/` user skeleton).
        fs::create_dir_all(data_dir.root()).map_err(|error| {
            GrainError::io_reason(
                "data_dir_create",
                format!("无法创建数据目录 {}：{error}", data_dir.display()),
            )
        })?;
    }
    // `.grain/` is created here so the startup log can be opened before the
    // daemon starts. It is created with the same restricted permissions the
    // daemon requires, so the daemon's startup verification passes and the
    // sensitive runtime directory is never left with inherited wide ACEs.
    let grain_dir = data_dir.grain_dir();
    grain_core::platform::ensure_private_dir(&grain_dir)?;

    // Startup-time child stdio goes to `daemon.stdio.log`, not `daemon.log`: the
    // server's `Logger` owns/rotates `daemon.log`, and an append handle held by
    // this (or the child) process would make rotation fail on Windows. Start-up
    // errors are still surfaced by start-failure messages and `daemon logs`,
    // which read both files (§4.6 implementation refinement).
    let log_path = data_dir.grain_dir().join(DAEMON_STDIO_LOG_NAME);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| {
            GrainError::io_reason(
                "daemon_stdio_log_open",
                format!("无法打开 daemon 启动日志 {}：{error}", log_path.display()),
            )
        })?;
    // Startup stdio may contain actionable diagnostics (port/lock/permission);
    // keep it private like the other runtime files.
    grain_core::platform::set_private_perms(&log_path, false)?;
    let stdout = log.try_clone().map_err(|error| {
        GrainError::io_reason(
            "daemon_stdio_log_open",
            format!("无法复制日志句柄：{error}"),
        )
    })?;
    let stderr = log.try_clone().map_err(|error| {
        GrainError::io_reason(
            "daemon_stdio_log_open",
            format!("无法复制日志句柄：{error}"),
        )
    })?;

    let exe = std::env::current_exe().map_err(|error| {
        GrainError::io_reason("daemon_exe", format!("无法定位 grain 可执行文件：{error}"))
    })?;
    let mut command = background_command(&exe, data_dir.root());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    configure_detached(&mut command)?;

    // Windows inherits every inheritable handle into the spawned process, so the
    // detached daemon would otherwise keep a caller-provided stdout/stderr pipe
    // open (`Command::output()` then blocks until the daemon exits). Clear the
    // inherit flag on our std handles just for this spawn.
    #[cfg(windows)]
    let inherit_guard = windows_handle::InheritGuard::suppress();
    let spawned = command.spawn();
    #[cfg(windows)]
    drop(inherit_guard);

    let child = spawned.map_err(|error| {
        GrainError::io_reason(
            "daemon_spawn",
            format!(
                "无法启动 daemon 子进程（{}）：{error}；请检查可执行文件权限与防病毒软件",
                exe.display()
            ),
        )
    })?;
    // The child is detached (new process group/session): dropping the handle
    // does not terminate it; the caller keeps it briefly to detect an early
    // startup failure and then drops it.
    Ok(child)
}

/// The exact command line the CLI uses to start the daemon in the background.
fn background_command(exe: &Path, root: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .arg("--data-dir")
        .arg(root)
        .arg("daemon")
        .arg("start")
        .arg("--foreground");
    grain_core::platform::configure_spawned_daemon(&mut command);
    command
}

#[cfg(windows)]
fn configure_detached(command: &mut Command) -> Result<()> {
    use std::os::windows::process::CommandExt;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    Ok(())
}

#[cfg(unix)]
fn configure_detached(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // SAFETY: `pre_exec` runs in the forked child before `exec`; the closure only
    // calls `setsid(2)`, which is async-signal-safe, and touches no Rust state.
    // It detaches the daemon from the controlling terminal as required by §4.6.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn configure_detached(command: &mut Command) -> Result<()> {
    let _ = command;
    Ok(())
}

#[cfg(windows)]
mod windows_handle {
    //! Minimal Win32 bindings used only so the detached daemon cannot inherit the
    //! CLI's stdout/stderr pipe handles.
    //!
    //! `std::process::Command` has no API to disable handle inheritance on
    //! Windows, and `grain-cli` intentionally has no Windows-API dependency; the
    //! two calls below (`GetStdHandle`/`SetHandleInformation`) are the documented
    //! minimum for a correct detached spawn. Without this, `grain daemon start`
    //! invoked from an automation host that captures stdout (`Command::output()`)
    //! blocks the caller until the daemon exits, because the daemon holds the
    //! inherited pipe write end open.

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

    /// Clears `HANDLE_FLAG_INHERIT` on this process's standard handles until
    /// dropped.
    pub(super) struct InheritGuard {
        handles: Vec<Handle>,
    }

    impl InheritGuard {
        pub(super) fn suppress() -> Self {
            let mut handles = Vec::new();
            for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: `GetStdHandle` only reads the process std-handle table;
                // `SetHandleInformation` with HANDLE_FLAG_INHERIT is a flag change
                // on a handle owned by this process. Console handles that cannot
                // be made non-inheritable return 0 and are skipped.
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
                // previous inherit flag.
                unsafe {
                    SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                }
            }
        }
    }
}

/// Loopback MCP URL for the data directory (record port, else configured port).
pub(crate) fn daemon_url(data_dir: &DataDir) -> String {
    let port = ipc_client::read_daemon_record(data_dir)
        .ok()
        .flatten()
        .map(|record| record.port)
        .unwrap_or_else(|| super::configured_port(data_dir));
    format!("http://127.0.0.1:{port}/mcp")
}

// ---------------------------------------------------------------------------
// status / stop

fn status(data_dir: &DataDir) -> Result<i32> {
    // `daemon status` reports "not running" and exits 0; a transient /health
    // probe failure (no daemon listening) must not turn into a runtime error.
    let health = match ipc_client::http_health(data_dir) {
        Ok(health) => health,
        Err(error) => {
            if error.code == grain_core::error::ErrorCode::NotFound {
                None
            } else {
                eprintln!(
                    "警告：读取 daemon /health 失败（{}）；按未运行处理",
                    error.message
                );
                None
            }
        }
    };
    // `daemon.json` is a best-effort runtime record, not a lock (§5.11).
    let record = ipc_client::read_daemon_record(data_dir).ok().flatten();
    match health {
        None => {
            output::print_line("daemon 未运行");
            if let Some(record) = record {
                eprintln!(
                    "注意：发现陈旧的 daemon.json（pid={:?} port={}）；若进程已退出可用 `grain daemon start` 重新启动",
                    record.pid, record.port
                );
            }
            Ok(0)
        }
        Some(health) => {
            output::print_line("daemon 运行中");
            if let Some(record) = &record {
                if let Some(pid) = record.pid {
                    output::print_line(&format!("pid: {pid}"));
                }
                output::print_line(&format!("host: {}", record.host));
                output::print_line(&format!("port: {}", record.port));
                if let Some(started_at) = &record.started_at {
                    output::print_line(&format!("startedAt: {started_at}"));
                }
            }
            output::print_line(&format!("version: {}", health.version));
            output::print_line(&format!("protocolVersion: {}", health.protocol_version));
            output::print_line(&format!("state: {}", health.state.as_str()));
            output::print_line(&format!("ready: {}", health.ready));
            output::print_line(&format!("indexReady: {}", health.index_ready));
            if health.state == HealthState::Degraded {
                // `docs/architecture.md` §4.3 step 11 / §7.3: a degraded daemon
                // must surface an actionable repair command on the status surface
                // as well as in `doctor` (startup reconciliation watchdog).
                output::print_line(&format!("修复建议：{DEGRADED_REPAIR_HINT}"));
            }
            Ok(0)
        }
    }
}

fn stop_cmd(data_dir: &DataDir) -> Result<i32> {
    stop_impl(data_dir, true)?;
    Ok(0)
}

/// Graceful, idempotent stop (§7.1: `stop` is idempotent).
fn stop_impl(data_dir: &DataDir, announce: bool) -> Result<()> {
    if !ipc_client::is_running(data_dir) {
        if announce {
            output::print_line("daemon 未运行（无需停止）");
        }
        return Ok(());
    }
    if announce {
        eprintln!("正在停止 daemon…");
    }
    ipc_client::stop_daemon(data_dir)?;
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !ipc_client::is_running(data_dir) {
            if announce {
                output::print_line("daemon 已停止");
            }
            return Ok(());
        }
        std::thread::sleep(STOP_POLL);
    }
    Err(GrainError::io_reason(
        "daemon_stop_timeout",
        format!(
            "daemon 停止超时（>{:?}）；可稍后用 `grain daemon status` 确认，或查看 `grain daemon logs`",
            STOP_TIMEOUT
        ),
    ))
}

// ---------------------------------------------------------------------------
// logs

fn logs(data_dir: &DataDir, follow: bool) -> Result<i32> {
    let files = collect_log_files(data_dir);
    if files.is_empty() {
        output::print_line("暂无日志：daemon 尚未启动或日志已被清理");
    } else {
        eprintln!(
            "日志目录 {}（daemon.log 轮转 {} 份）",
            data_dir.grain_dir().display(),
            rotated_log_count(data_dir)
        );
        for line in tail_log_lines(data_dir, LOG_TAIL_LINES)? {
            output::print_stdout(&line);
            output::print_stdout("\n");
        }
    }
    if follow {
        follow_logs(data_dir)?;
    }
    Ok(0)
}

/// Number of rotated `daemon.log.<n>` files (excludes the startup stdio log).
fn rotated_log_count(data_dir: &DataDir) -> usize {
    match fs::read_dir(data_dir.grain_dir()) {
        Ok(entries) => entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.strip_prefix("daemon.log.")
                    .map(|suffix| suffix.parse::<u32>().is_ok())
                    .unwrap_or(false)
            })
            .count(),
        Err(_) => 0,
    }
}

/// Log files oldest-first: rotated `daemon.log.<n>`, the current `daemon.log`,
/// then the startup stdio log (`daemon.stdio.log`).
///
/// Rotation naming is `daemon.log.<n>` with a larger `n` meaning older.
fn collect_log_files(data_dir: &DataDir) -> Vec<PathBuf> {
    let current = data_dir.daemon_log_path();
    let stdio = data_dir.grain_dir().join(DAEMON_STDIO_LOG_NAME);
    let mut rotated: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(data_dir.grain_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(suffix) = name.strip_prefix("daemon.log.") {
                if let Ok(index) = suffix.parse::<u32>() {
                    rotated.push((index, entry.path()));
                }
            }
        }
    }
    // A larger rotation index is older, so read it first.
    rotated.sort_by_key(|(index, _)| std::cmp::Reverse(*index));
    let mut files: Vec<PathBuf> = rotated.into_iter().map(|(_, path)| path).collect();
    if current.is_file() {
        files.push(current);
    }
    if stdio.is_file() {
        files.push(stdio);
    }
    files
}

/// Last `max_lines` lines across rotated files, the current server log and the
/// startup stdio log.
fn tail_log_lines(data_dir: &DataDir, max_lines: usize) -> Result<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();
    for path in collect_log_files(data_dir) {
        for line in read_tail(&path, TAIL_READ_BYTES)?.lines() {
            lines.push(line.to_string());
        }
    }
    if lines.len() > max_lines {
        lines.drain(0..lines.len() - max_lines);
    }
    Ok(lines)
}

fn read_tail(path: &Path, max_bytes: u64) -> Result<String> {
    let mut file = File::open(path).map_err(|error| {
        GrainError::io_reason(
            "log_read",
            format!("读取日志失败 {}：{error}", path.display()),
        )
    })?;
    let len = file
        .metadata()
        .map_err(|error| GrainError::io_reason("log_read", error.to_string()))?
        .len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .map_err(|error| GrainError::io_reason("log_read", error.to_string()))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| GrainError::io_reason("log_read", error.to_string()))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 {
        // Drop the partial first line.
        Ok(match text.find('\n') {
            Some(position) => text[position + 1..].to_string(),
            None => String::new(),
        })
    } else {
        Ok(text)
    }
}

/// Simple tail polling for `daemon logs --follow`.
fn follow_logs(data_dir: &DataDir) -> Result<()> {
    eprintln!("跟踪日志中（Ctrl-C 退出）…");
    let path = data_dir.daemon_log_path();
    let mut offset = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    loop {
        std::thread::sleep(FOLLOW_POLL);
        let len = match fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(_) => continue,
        };
        if len < offset {
            // Log rotation or truncation: restart from the beginning.
            offset = 0;
        }
        if len == offset {
            continue;
        }
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            offset = 0;
            continue;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            continue;
        }
        offset += bytes.len() as u64;
        output::print_stdout(&String::from_utf8_lossy(&bytes));
    }
}

// ---------------------------------------------------------------------------
// set-port

fn set_port(data_dir: &DataDir, port: u16) -> Result<i32> {
    // Port 0 is rejected by the settings validation as E_INVALID (exit 2)
    // before any filesystem or daemon probe happens.
    grain_core::config::validate_value("daemon.port", &serde_json::json!(port))?;
    let path = data_dir.settings_path();
    let mut settings = Settings::load(&path)?;
    settings.set("daemon.port", serde_json::json!(port))?;
    if ipc_client::is_running(data_dir) {
        return Err(GrainError::busy(format!(
            "daemon 正在运行，端口修改不会生效；请先执行 `grain daemon stop` 再 `grain daemon set-port {port}`"
        )));
    }
    if !data_dir.root().is_dir() {
        return Err(GrainError::io_reason(
            "data_dir_missing",
            format!("数据目录不存在：{}", data_dir.display()),
        ));
    }
    settings.save(&path)?;
    output::print_line(&format!(
        "已设置 daemon.port = {port}（daemon 未运行，下次启动生效）"
    ));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn data_dir(path: &Path) -> DataDir {
        DataDir::resolve_with(Some(path), None, None).unwrap()
    }

    #[test]
    fn background_command_uses_same_data_dir_and_foreground() {
        let command = background_command(Path::new("grain.exe"), Path::new("C:\\数据\\grain"));
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--data-dir",
                "C:\\数据\\grain",
                "daemon",
                "start",
                "--foreground"
            ]
        );
        assert_eq!(command.get_program(), "grain.exe");
    }

    #[test]
    fn log_tail_reads_last_lines_and_rotation() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();

        fs::write(data.daemon_log_path(), "a\nb\nc\n").unwrap();
        assert_eq!(tail_log_lines(&data, 2).unwrap(), vec!["b", "c"]);

        // A larger rotation index is older.
        fs::write(data.grain_dir().join("daemon.log.1"), "old\n").unwrap();
        fs::write(data.daemon_log_path(), "new\n").unwrap();
        assert_eq!(
            tail_log_lines(&data, 200).unwrap(),
            vec!["old".to_string(), "new".to_string()]
        );

        fs::write(data.grain_dir().join("daemon.log.2"), "older\n").unwrap();
        assert_eq!(
            tail_log_lines(&data, 200).unwrap(),
            vec!["older".to_string(), "old".to_string(), "new".to_string()]
        );
        assert_eq!(
            tail_log_lines(&data, 2).unwrap(),
            vec!["old".to_string(), "new".to_string()]
        );
    }

    #[test]
    fn log_tail_handles_non_ascii_and_missing_files() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        assert!(tail_log_lines(&data, 10).unwrap().is_empty());

        fs::create_dir_all(data.grain_dir()).unwrap();
        fs::write(data.daemon_log_path(), "启动完成：知识库\n第二行\n").unwrap();
        assert_eq!(
            tail_log_lines(&data, 10).unwrap(),
            vec!["启动完成：知识库".to_string(), "第二行".to_string()]
        );
    }

    #[test]
    fn log_tail_drops_partial_first_line_when_seeked() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();
        let mut content = String::new();
        // More than TAIL_READ_BYTES so the reader starts in the middle of a line.
        for index in 0..40_000 {
            content.push_str(&format!("line-{index}\n"));
        }
        assert!(content.len() as u64 > TAIL_READ_BYTES);
        fs::write(data.daemon_log_path(), content).unwrap();
        let lines = tail_log_lines(&data, 3).unwrap();
        assert_eq!(
            lines,
            vec![
                "line-39997".to_string(),
                "line-39998".to_string(),
                "line-39999".to_string()
            ]
        );
        for line in &lines {
            assert!(line.starts_with("line-"), "partial line leaked: {line}");
        }
    }

    #[test]
    fn log_file_collection_ignores_unrelated_files() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();
        fs::write(data.daemon_log_path(), "current\n").unwrap();
        fs::write(data.grain_dir().join("daemon.log.1"), "rotated\n").unwrap();
        fs::write(data.grain_dir().join(DAEMON_STDIO_LOG_NAME), "stdio\n").unwrap();
        fs::write(data.grain_dir().join("daemon.json"), "{}").unwrap();
        fs::write(data.grain_dir().join("notes.txt"), "ignored").unwrap();
        let files = collect_log_files(&data);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].file_name().unwrap(), "daemon.log.1");
        assert_eq!(files[1].file_name().unwrap(), "daemon.log");
        assert_eq!(files[2].file_name().unwrap(), DAEMON_STDIO_LOG_NAME);
        assert_eq!(rotated_log_count(&data), 1);
    }

    #[test]
    fn startup_stdio_log_is_included_in_daemon_logs() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();
        fs::write(data.daemon_log_path(), "server line\n").unwrap();
        fs::write(
            data.grain_dir().join(DAEMON_STDIO_LOG_NAME),
            "stderr: 端口被占用\n",
        )
        .unwrap();
        let lines = tail_log_lines(&data, 10).unwrap();
        assert_eq!(
            lines,
            vec!["server line".to_string(), "stderr: 端口被占用".to_string()]
        );
    }

    #[test]
    fn start_timeout_uses_settings_default() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        assert_eq!(start_timeout_secs(&data), 120);
        fs::create_dir_all(data.grain_dir()).unwrap();
        fs::write(
            data.settings_path(),
            br#"{"v":1,"values":{"daemon.startTimeoutSeconds":30}}"#,
        )
        .unwrap();
        assert_eq!(start_timeout_secs(&data), 30);
    }

    #[test]
    fn degraded_repair_hint_names_existing_p0_commands() {
        assert!(DEGRADED_REPAIR_HINT.contains("grain daemon restart"));
        assert!(DEGRADED_REPAIR_HINT.contains("grain index rebuild"));
    }

    #[test]
    fn startup_failure_message_includes_log_tail_and_hint() {
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();
        // The server logger owns daemon.log; the child's stderr (the actionable
        // bind failure) lands in the startup stdio log, and both are read.
        fs::write(data.daemon_log_path(), "INFO daemon 启动中\n").unwrap();
        fs::write(
            data.grain_dir().join(DAEMON_STDIO_LOG_NAME),
            "错误 [E_IO]: 无法监听 HTTP 127.0.0.1:47821：端口被占用\n",
        )
        .unwrap();
        let message = startup_failure_message(&data, 15, "等待 daemon 就绪超时");
        assert!(message.contains("15 秒"));
        assert!(message.contains("等待 daemon 就绪超时"));
        assert!(message.contains("端口被占用"), "message={message}");
        assert!(message.contains("grain daemon logs"));
    }

    #[test]
    fn wait_ready_aborts_immediately_when_child_exited_before_ready() {
        // Design D8: a daemon child that dies during startup must not make
        // `daemon start/ensure` poll the whole `startTimeoutSeconds` budget. A
        // deliberately nonsensical start timeout proves the wait does not depend
        // on it for this failure mode.
        let dir = tempdir().unwrap();
        let data = data_dir(dir.path());
        fs::create_dir_all(data.grain_dir()).unwrap();
        fs::write(
            data.settings_path(),
            br#"{"v":1,"values":{"daemon.startTimeoutSeconds":600}}"#,
        )
        .unwrap();
        fs::write(
            data.grain_dir().join(DAEMON_STDIO_LOG_NAME),
            "错误 [E_IO]: 无法监听 HTTP 127.0.0.1:47821：端口被占用\n",
        )
        .unwrap();
        // The cargo test binary exits immediately when asked for its help text,
        // which is a deterministic "child died during startup" stand-in.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn immediate-exit child");

        let started = Instant::now();
        let error = wait_ready(&data, Some(&mut child)).expect_err("child exit must fail start");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "子进程退出后必须立即返回（实际 {elapsed:?}）"
        );
        assert_eq!(error.code, grain_core::error::ErrorCode::Io);
        assert_eq!(error.reason(), Some("daemon_start_failed"));
        assert!(
            error.message.contains("在就绪前退出"),
            "message={}",
            error.message
        );
        assert!(
            error.message.contains("端口被占用"),
            "log tail must be appended: {}",
            error.message
        );
        assert!(error.message.contains("grain daemon logs"));
    }
}
