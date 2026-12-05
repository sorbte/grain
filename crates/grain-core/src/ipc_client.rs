//! Synchronous local IPC client used by the CLI (`docs/architecture.md` §7.4).
//!
//! Linux uses an `AF_UNIX` socket under `.grain/`; Windows has no stable
//! `AF_UNIX` in std, so the documented fallback is loopback TCP plus a bearer
//! token read from `.grain/token`. The TCP fallback additionally publishes its
//! bound endpoint in `.grain/ipc.json` (internal runtime record, not part of the
//! user data contract). The token is sent once as the first JSON-RPC line
//! (`ipc.authenticate`) and never appears in argv/logs.
//!
//! The client is synchronous on purpose: the CLI is a short-lived process and
//! does not need an async runtime.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Settings;
use crate::constants::{
    DAEMON_JSON_NAME, IPC_LINE_MAX_BYTES, SHUTDOWN_BUDGET_SECONDS, TOKEN_FILE_NAME,
};
use crate::error::{ErrorCode, GrainError, Result};
use crate::layout::DataDir;
use crate::protocol::{JsonRpcRequest, JsonRpcResponse};
use crate::types::{DaemonRecord, Health};

/// Name of the internal TCP-IPC endpoint record (`.grain/ipc.json`).
pub const IPC_RECORD_NAME: &str = "ipc.json";

/// Client connect timeout for the loopback TCP fallback.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Write timeout (covers one 8 MiB body / 32 MiB line). There is deliberately
/// **no global read timeout**: `long tasks such as rebuild/import have no global
/// request timeout; the client decides` (`docs/architecture.md` §7.4). A timeout
/// here would make the CLI abandon a rebuild that the daemon then still
/// completes (observed with a 50k `--accept-external` run).
const WRITE_TIMEOUT: Duration = Duration::from_secs(300);

/// Bound endpoint of the loopback TCP IPC fallback, stored in `.grain/ipc.json`.
///
/// The Windows (and `ipc.mode=http`) transport is a plain TCP listener on
/// `127.0.0.1`; the first line of the connection authenticates with the bearer
/// token from `.grain/token` (`docs/architecture.md` §7.4/§8.4). This is an
/// internal runtime record: `daemon.json` stays the documented public cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpcRecord {
    pub v: u32,
    /// Transport discriminator; currently always `"tcp"`.
    pub mode: String,
    pub host: String,
    pub port: u16,
    pub pid: u32,
}

/// Path of the internal TCP IPC endpoint record.
pub fn ipc_record_path(data_dir: &DataDir) -> PathBuf {
    data_dir.grain_dir().join(IPC_RECORD_NAME)
}

/// Read the internal TCP IPC endpoint record (best-effort; `None` when absent).
pub fn read_ipc_record(data_dir: &DataDir) -> Result<Option<IpcRecord>> {
    let path = ipc_record_path(data_dir);
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<IpcRecord>(&bytes) {
            Ok(record) if record.v == 1 => Ok(Some(record)),
            Ok(record) => Err(GrainError::unsupported(format!(
                "IPC 运行时记录版本 {} 不受支持：{}",
                record.v,
                path.display()
            ))),
            Err(error) => Err(GrainError::io_reason(
                "ipc_record_corrupt",
                format!("IPC 运行时记录损坏 {}: {error}", path.display()),
            )),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(GrainError::io_reason(
            "ipc_record_read",
            format!("读取 IPC 运行时记录失败 {}: {error}", path.display()),
        )),
    }
}

/// Object-safe stream abstraction over Unix sockets / TCP.
pub trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

/// Connected IPC client.
pub struct IpcClient {
    reader: BufReader<Box<dyn ReadWrite>>,
    writer: Box<dyn ReadWrite>,
    next_id: u64,
    transport: &'static str,
}

impl std::fmt::Debug for IpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcClient")
            .field("transport", &self.transport)
            .finish()
    }
}

impl IpcClient {
    /// Connect to a running daemon; returns `E_NOT_FOUND` when no IPC surface is
    /// available (the CLI then decides whether to start the daemon).
    ///
    /// Resolution order:
    /// 1. `AF_UNIX` socket `.grain/ipc.sock` (Linux, `ipc.mode=auto|socket`).
    /// 2. Loopback TCP endpoint from `.grain/ipc.json`, authenticating with
    ///    `.grain/token` (Windows, or `ipc.mode=http`).
    pub fn connect(data_dir: &DataDir) -> Result<Self> {
        #[cfg(unix)]
        if let Some(client) = Self::try_unix(data_dir)? {
            return Ok(client);
        }

        let Some(record) = read_ipc_record(data_dir)? else {
            return Err(no_daemon_error(data_dir));
        };
        let address = resolve_loopback(&record.host, record.port)?;
        let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|error| {
            GrainError::io_reason(
                "ipc_connect",
                format!(
                    "连接本机 IPC 失败 {}:{}：{error}（daemon 可能已停止）",
                    record.host, record.port
                ),
            )
        })?;
        stream.set_nodelay(true).ok();
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
        let mut client = Self {
            reader: BufReader::new(Box::new(stream.try_clone().map_err(|error| {
                GrainError::io_reason("ipc_clone", format!("复制 TCP 句柄失败: {error}"))
            })?)),
            writer: Box::new(stream),
            next_id: 0,
            transport: "http",
        };
        client.authenticate(data_dir)?;
        Ok(client)
    }

    #[cfg(unix)]
    fn try_unix(data_dir: &DataDir) -> Result<Option<Self>> {
        let socket_path = data_dir.ipc_socket_path();
        if !socket_path.exists() {
            return Ok(None);
        }
        match std::os::unix::net::UnixStream::connect(&socket_path) {
            Ok(stream) => {
                stream.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
                let clone = stream.try_clone().map_err(|error| {
                    GrainError::io_reason(
                        "ipc_clone",
                        format!(
                            "复制 Unix socket 句柄失败 {}: {error}",
                            socket_path.display()
                        ),
                    )
                })?;
                Ok(Some(Self {
                    reader: BufReader::new(Box::new(stream)),
                    writer: Box::new(clone),
                    next_id: 0,
                    transport: "socket",
                }))
            }
            // Stale socket file after a crash: fall back to the TCP record.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(GrainError::io_reason(
                "ipc_connect",
                format!("连接本机 IPC 失败 {}: {error}", socket_path.display()),
            )),
        }
    }

    /// Bearer handshake required by the loopback TCP fallback (first line).
    fn authenticate(&mut self, data_dir: &DataDir) -> Result<()> {
        let token = read_token(data_dir)?;
        let params = Some(serde_json::json!({ "token": token }));
        self.write_request("ipc.authenticate", params)?;
        let response = self.read_response()?;
        if response.error.is_some() {
            return Err(response.to_grain_error());
        }
        Ok(())
    }

    pub fn transport(&self) -> &'static str {
        self.transport
    }

    /// Kept for API stability: read/write timeouts are set when the stream is
    /// opened. Long tasks are bounded server-side, not by trimming this default.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<()> {
        let _ = timeout;
        Ok(())
    }

    /// Send one JSON-RPC request and return `result` (or the mapped `E_*` error).
    pub fn call_raw(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.write_request(method, params)?;
        let response = self.read_response()?;
        if response.error.is_some() {
            return Err(response.to_grain_error());
        }
        response
            .result
            .ok_or_else(|| GrainError::io_reason("ipc_result", "IPC 响应缺少 result"))
    }

    /// Typed convenience wrapper.
    pub fn call<T: DeserializeOwned>(&mut self, method: &str, params: Option<Value>) -> Result<T> {
        let value = self.call_raw(method, params)?;
        serde_json::from_value(value).map_err(|error| {
            GrainError::io_reason("ipc_decode", format!("IPC 响应格式非法: {error}"))
        })
    }

    fn write_request(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        self.next_id += 1;
        let request = JsonRpcRequest::new(Some(Value::from(self.next_id)), method, params);
        let mut bytes = serde_json::to_vec(&request).map_err(|error| {
            GrainError::io_reason("ipc_encode", format!("序列化 IPC 请求失败: {error}"))
        })?;
        if bytes.len() > IPC_LINE_MAX_BYTES {
            return Err(GrainError::invalid(format!(
                "IPC 请求超过 {IPC_LINE_MAX_BYTES} 字节上限"
            )));
        }
        bytes.push(b'\n');
        self.writer
            .write_all(&bytes)
            .and_then(|_| self.writer.flush())
            .map_err(|error| {
                GrainError::io_reason(
                    "ipc_write",
                    format!("写入本机 IPC 失败（daemon 可能已停止）：{error}"),
                )
            })
    }

    fn read_response(&mut self) -> Result<JsonRpcResponse> {
        let mut line = String::new();
        let mut total = 0usize;
        loop {
            let consumed = self.reader.read_line(&mut line).map_err(|error| {
                GrainError::io_reason(
                    "ipc_read",
                    format!("读取本机 IPC 响应失败（daemon 可能已停止）：{error}"),
                )
            })?;
            if consumed == 0 {
                return Err(GrainError::io_reason(
                    "ipc_eof",
                    "本机 IPC 连接已关闭，未收到响应（daemon 可能已停止）",
                ));
            }
            total += consumed;
            if total > IPC_LINE_MAX_BYTES {
                return Err(GrainError::io_reason(
                    "ipc_line_too_long",
                    format!("IPC 响应行超过 {IPC_LINE_MAX_BYTES} 字节上限"),
                ));
            }
            if line.ends_with('\n') || line.ends_with('\r') {
                break;
            }
        }
        let text = line.trim_end_matches(['\r', '\n']);
        serde_json::from_str::<JsonRpcResponse>(text).map_err(|error| {
            GrainError::invalid(format!("IPC 响应格式非法：{error}")).with_reason("ipc_parse")
        })
    }
}

fn no_daemon_error(data_dir: &DataDir) -> GrainError {
    GrainError::not_found(format!(
        "未找到运行中的 Grain daemon（数据目录 {}）；请先运行 grain daemon start",
        data_dir.display()
    ))
    .with_reason("daemon_not_running")
}

fn resolve_loopback(host: &str, port: u16) -> Result<SocketAddr> {
    let host = match host {
        "" | "localhost" | "127.0.0.1" => "127.0.0.1",
        other => other,
    };
    (host, port)
        .to_socket_addrs()
        .map_err(|error| {
            GrainError::io_reason(
                "ipc_endpoint",
                format!("解析本机 IPC 端点失败 {host}:{port}: {error}"),
            )
        })?
        .next()
        .ok_or_else(|| {
            GrainError::io_reason("ipc_endpoint", format!("本机 IPC 端点不可用 {host}:{port}"))
        })
}

/// Read the bearer token from `.grain/token` (trimmed).
pub fn read_token(data_dir: &DataDir) -> Result<String> {
    let path = data_dir.token_path();
    let text = std::fs::read_to_string(&path).map_err(|error| {
        GrainError::io_reason(
            "token_read",
            format!("读取 token 失败 {}: {error}", path.display()),
        )
    })?;
    let token = text.trim().to_string();
    if token.is_empty() {
        return Err(GrainError::io_reason(
            "token_empty",
            format!("token 文件为空：{}；请重启 daemon", path.display()),
        ));
    }
    Ok(token)
}

/// Read `daemon.json` (best-effort runtime record; `None` when absent/invalid).
pub fn read_daemon_record(data_dir: &DataDir) -> Result<Option<DaemonRecord>> {
    let path = data_dir.grain_dir().join(DAEMON_JSON_NAME);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(GrainError::io_reason(
                "daemon_json_read",
                format!("读取 daemon.json 失败 {}: {error}", path.display()),
            ))
        }
    };
    match serde_json::from_slice::<DaemonRecord>(&bytes) {
        Ok(record) => Ok(Some(record)),
        // daemon.json is a best-effort cache, never the authority (§4.4/§5.11).
        Err(_) => Ok(None),
    }
}

/// Fetch `GET /health` over loopback from the running daemon.
pub fn http_health(data_dir: &DataDir) -> Result<Option<Health>> {
    let Some(record) = read_daemon_record(data_dir)? else {
        return Ok(None);
    };
    if record.port == 0 {
        return Ok(None);
    }
    let address = resolve_loopback(&record.host, record.port)?;
    let mut stream = match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::AddrNotAvailable
            ) =>
        {
            return Ok(None)
        }
        Err(error) => {
            return Err(GrainError::io_reason(
                "health_connect",
                format!("连接 /health 失败 {address}: {error}"),
            ))
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        record.port
    );
    stream.write_all(request.as_bytes()).map_err(|error| {
        GrainError::io_reason("health_write", format!("请求 /health 失败: {error}"))
    })?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).map_err(|error| {
        GrainError::io_reason("health_read", format!("读取 /health 失败: {error}"))
    })?;
    let Some(split) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Err(GrainError::io_reason(
            "health_parse",
            "/health 响应缺少 HTTP 头结束标记",
        ));
    };
    let head = String::from_utf8_lossy(&response[..split]);
    let body = &response[split + 4..];
    let status_ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .is_some_and(|code| code == "200");
    if !status_ok {
        return Err(GrainError::io_reason(
            "health_status",
            format!("/health 返回非 200：{}", head.lines().next().unwrap_or("")),
        ));
    }
    let health = serde_json::from_slice::<Health>(body).map_err(|error| {
        GrainError::io_reason("health_decode", format!("/health 响应格式非法: {error}"))
    })?;
    Ok(Some(health))
}

/// Poll `/health` until `ready` or the timeout expires (actionable `E_IO`).
pub fn wait_until_ready(data_dir: &DataDir) -> Result<Health> {
    wait_for_ready(data_dir, None)
}

/// Reason carried by the error when the spawned daemon child exits before it
/// becomes ready (the CLI maps it to `daemon_start_failed`).
pub const DAEMON_CHILD_EXITED_REASON: &str = "daemon_child_exited";

/// Abortable variant of [`wait_until_ready`] for `daemon start/ensure`.
///
/// A detached daemon that fails during startup (port in use, lock, permission,
/// invalid settings, ACL) exits its process without a way to report back. The
/// CLI keeps the child handle and calls this variant so the failure is surfaced
/// immediately as an actionable `E_IO` instead of polling for the whole
/// `daemon.startTimeoutSeconds` budget (design D8).
///
/// Poll cadence (50 ms) and timeout semantics are identical to
/// [`wait_until_ready`]; a healthy but slow start still waits for the full
/// budget.
pub fn wait_until_ready_abortable(
    data_dir: &DataDir,
    child: &mut std::process::Child,
) -> Result<Health> {
    wait_for_ready(data_dir, Some(child))
}

fn wait_for_ready(
    data_dir: &DataDir,
    mut child: Option<&mut std::process::Child>,
) -> Result<Health> {
    let settings = Settings::load(&data_dir.settings_path())?;
    let timeout = Duration::from_secs(settings.daemon_start_timeout_secs().max(1));
    let deadline = Instant::now() + timeout;
    let mut last: Option<Health> = None;
    let mut child_exit = move || -> Option<std::process::ExitStatus> {
        child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
    };
    loop {
        if let Some(status) = child_exit() {
            let code = status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string());
            return Err(GrainError::io_reason(
                DAEMON_CHILD_EXITED_REASON,
                format!(
                    "daemon 子进程在就绪前退出（退出码 {code}）；常见原因：端口被占用、数据目录锁/权限、设置非法"
                ),
            ));
        }
        match http_health(data_dir) {
            Ok(Some(health)) => {
                if health.ready {
                    return Ok(health);
                }
                last = Some(health);
            }
            Ok(None) => {}
            // Transient read errors while the daemon is binding are not fatal.
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            let state = last
                .as_ref()
                .map(|health| health.state.as_str())
                .unwrap_or("未响应");
            return Err(GrainError::io_reason(
                "daemon_start_timeout",
                format!(
                    "等待 daemon 就绪超时（{} 秒，最后状态：{}）；请运行 grain daemon logs 查看日志，或调大 daemon.startTimeoutSeconds",
                    timeout.as_secs(),
                    state
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `true` when a live daemon answers IPC/health for this data directory.
pub fn is_running(data_dir: &DataDir) -> bool {
    if let Ok(Some(_health)) = http_health(data_dir) {
        return true;
    }
    IpcClient::connect(data_dir).is_ok()
}

/// Ask a running daemon to stop gracefully (idempotent; `Ok(())` when stopped).
pub fn stop_daemon(data_dir: &DataDir) -> Result<()> {
    let mut client = match IpcClient::connect(data_dir) {
        Ok(client) => client,
        Err(error) => {
            if error.code == ErrorCode::NotFound {
                return Ok(());
            }
            return Err(error);
        }
    };
    // `daemon.stop` replies before the daemon begins its shutdown sequence.
    let _ = client.call_raw("daemon.stop", None)?;
    let deadline = Instant::now() + Duration::from_secs(SHUTDOWN_BUDGET_SECONDS + 5);
    while Instant::now() < deadline {
        let health_gone = matches!(http_health(data_dir), Ok(None));
        let ipc_gone = IpcClient::connect(data_dir).is_err();
        if health_gone && ipc_gone {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(GrainError::io_reason(
        "daemon_stop_timeout",
        format!(
            "daemon 未在 {} 秒内停止；请查看 grain daemon logs，或手动终止进程",
            SHUTDOWN_BUDGET_SECONDS + 5
        ),
    ))
}

/// Path of the token file (used by `mcp info`; never prints the token value).
pub fn token_path(data_dir: &DataDir) -> PathBuf {
    data_dir.grain_dir().join(TOKEN_FILE_NAME)
}

/// Path of the `daemon.json` runtime record.
pub fn daemon_json_path(data_dir: &DataDir) -> PathBuf {
    data_dir.grain_dir().join(DAEMON_JSON_NAME)
}

/// Path of the AF_UNIX IPC socket (Linux).
pub fn ipc_socket_path(data_dir: &DataDir) -> PathBuf {
    data_dir.grain_dir().join("ipc.sock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data
    }

    #[test]
    fn absent_daemon_record_means_not_running() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        assert_eq!(read_daemon_record(&data).unwrap(), None);
        assert_eq!(http_health(&data).unwrap(), None);
        assert!(!is_running(&data));
        let error = IpcClient::connect(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[test]
    fn daemon_record_round_trips_camel_case_fields() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let record = DaemonRecord {
            pid: Some(1234),
            host: "127.0.0.1".into(),
            port: 47821,
            protocol_version: "2026-07-28".into(),
            state: crate::types::HealthState::Ready,
            ipc_mode: Some("socket".into()),
            started_at: Some("2026-12-05T00:00:00.000Z".into()),
        };
        std::fs::write(
            data.daemon_json_path(),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
        let loaded = read_daemon_record(&data).unwrap().unwrap();
        assert_eq!(loaded.pid, Some(1234));
        assert_eq!(loaded.port, 47821);
        assert_eq!(loaded.ipc_mode.as_deref(), Some("socket"));
        assert_eq!(loaded.state, crate::types::HealthState::Ready);
        let raw: Value =
            serde_json::from_slice(&std::fs::read(data.daemon_json_path()).unwrap()).unwrap();
        assert_eq!(raw["protocolVersion"], "2026-07-28");
        assert_eq!(raw["ipcMode"], "socket");
    }

    #[test]
    fn ipc_record_round_trips_and_rejects_future_version() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let record = IpcRecord {
            v: 1,
            mode: "tcp".into(),
            host: "127.0.0.1".into(),
            port: 50000,
            pid: 42,
        };
        let path = ipc_record_path(&data);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(read_ipc_record(&data).unwrap(), Some(record));

        std::fs::write(
            &path,
            br#"{"v":2,"mode":"tcp","host":"127.0.0.1","port":1,"pid":1}"#,
        )
        .unwrap();
        let error = read_ipc_record(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn token_is_trimmed() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        std::fs::write(data.token_path(), "deadbeef\n").unwrap();
        assert_eq!(read_token(&data).unwrap(), "deadbeef");
        std::fs::write(data.token_path(), "  \n").unwrap();
        assert!(read_token(&data).is_err());
    }

    #[test]
    fn wait_until_ready_reports_actionable_timeout() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        // Force a short timeout through the real settings file (temporary data dir).
        let mut settings = Settings::new();
        settings
            .set("daemon.startTimeoutSeconds", serde_json::json!(1))
            .unwrap();
        settings.save(&data.settings_path()).unwrap();
        let started = Instant::now();
        let error = wait_until_ready(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("daemon_start_timeout"));
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert!(error.message.contains("daemon logs"));
    }

    #[test]
    fn stop_is_idempotent_when_not_running() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        stop_daemon(&data).unwrap();
    }

    #[test]
    fn ipc_socket_path_is_under_grain_dir() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        assert!(ipc_socket_path(&data).starts_with(data.grain_dir()));
        assert!(daemon_json_path(&data).ends_with(DAEMON_JSON_NAME));
        assert!(ipc_record_path(&data).starts_with(data.grain_dir()));
        assert!(token_path(&data).ends_with(TOKEN_FILE_NAME));
    }
}
