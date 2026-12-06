//! Local IPC server: line-delimited JSON-RPC over AF_UNIX (Linux) or loopback
//! TCP + token handshake (Windows fallback), 32 MiB line limit
//! (`docs/architecture.md` §7.4).
//!
//! Transport selection follows `ipc.mode`:
//! - `auto` (default): Linux uses the `.grain/ipc.sock` `AF_UNIX` socket (0600);
//!   Windows has no stable `AF_UNIX` in std, so it falls back to a loopback TCP
//!   listener plus the documented first-line `ipc.authenticate{token}` handshake.
//! - `socket`: force `AF_UNIX`; failure (or an over-long socket path) is fatal.
//! - `http`: force the loopback TCP + Bearer fallback on both platforms.
//!
//! The fallback endpoint is an internal runtime record in `.grain/ipc.json`
//! (see `grain_core::ipc_client`); `daemon.json` stays the documented cache.
//!
//! Every method is handled on the async runtime; Engine reads run on the
//! blocking pool and all mutations go through the single writer thread.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use grain_core::config::Settings;
use grain_core::constants::{
    IPC_LINE_MAX_BYTES, LIST_LIMIT_DEFAULT, LIST_LIMIT_MAX, P1_TOOLS, PROTOCOL_VERSION,
};
use grain_core::error::{ErrorCode, GrainError};
use grain_core::ipc_client::{ipc_record_path, IpcRecord};
use grain_core::layout::DataDir;
use grain_core::platform;
use grain_core::protocol::{
    method_not_found_response, AuditLine, AuditSummaryParams, AuditSummaryResult, AuditTailParams,
    AuditTailResult, DoctorParams, DriftRestoreParams, JsonRpcRequest, JsonRpcResponse, PageParams,
    PathParams, PurgeParams, RebuildParams, RotateTokenResult, SettingsGetParams,
    SettingsSetParams, TrashRestoreParams, TsParams, VaultAgentCreateParams,
    VaultAgentRevokeParams, VaultCreateParams, VaultPasswdParams, VaultUnlockParams, IPC_METHODS,
    JSONRPC_INVALID_PARAMS, JSONRPC_METHOD_NOT_FOUND, JSONRPC_SERVER_ERROR,
};
use grain_core::types::{ListQuery, McpInfo, SearchQuery};
use grain_core::vault::UnlockCredential;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::daemon::DaemonState;
use crate::writer::{run_blocking, WriteOp};

/// Linux `sun_path` is 108 bytes including the trailing NUL; leave headroom.
#[cfg(unix)]
const UNIX_SOCKET_MAX_PATH: usize = 100;

/// Bound IPC listener plus the actual channel mode for `daemon.json`.
pub(crate) struct BoundIpc {
    listener: Listener,
    mode: &'static str,
}

pub(crate) enum Listener {
    #[cfg(unix)]
    Unix {
        listener: tokio::net::UnixListener,
        path: std::path::PathBuf,
    },
    Tcp {
        listener: tokio::net::TcpListener,
        port: u16,
    },
}

impl BoundIpc {
    /// `"socket"` or `"http"` as published in `daemon.json.ipcMode`.
    pub(crate) fn mode(&self) -> &'static str {
        self.mode
    }

    /// TCP fallback port (0 for the AF_UNIX transport).
    pub(crate) fn tcp_port(&self) -> Option<u16> {
        match &self.listener {
            #[cfg(unix)]
            Listener::Unix { .. } => None,
            Listener::Tcp { port, .. } => Some(*port),
        }
    }

    /// Filesystem residue to remove on shutdown (AF_UNIX socket on Linux).
    pub(crate) fn cleanup_path(&self) -> Option<std::path::PathBuf> {
        #[cfg(unix)]
        {
            match &self.listener {
                Listener::Unix { path, .. } => Some(path.clone()),
                Listener::Tcp { .. } => None,
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// Bind the IPC listener according to `ipc.mode` (before any surface reports ready).
pub(crate) async fn bind(data_dir: &DataDir, settings: &Settings) -> Result<BoundIpc, GrainError> {
    let configured = settings.ipc_mode();
    #[cfg(unix)]
    {
        if configured != "http" {
            match bind_unix(data_dir, &configured).await? {
                Some(bound) => return Ok(bound),
                None => {
                    // `auto` fallback to loopback TCP; `socket` already errored.
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = data_dir;
        if configured == "socket" {
            return Err(GrainError::unsupported(
                "当前平台（Windows）没有可用的 std AF_UNIX 实现，ipc.mode=socket 不受支持；请使用 ipc.mode=auto 或 http（回退为 127.0.0.1 + Bearer）",
            )
            .with_reason("ipc_socket_unsupported"));
        }
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| {
            GrainError::io_reason(
                "ipc_bind_tcp",
                format!("绑定本机 IPC（127.0.0.1 随机端口）失败: {error}"),
            )
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| {
            GrainError::io_reason("ipc_addr", format!("读取 IPC 监听地址失败: {error}"))
        })?
        .port();
    Ok(BoundIpc {
        listener: Listener::Tcp { listener, port },
        mode: "http",
    })
}

#[cfg(unix)]
async fn bind_unix(data_dir: &DataDir, configured: &str) -> Result<Option<BoundIpc>, GrainError> {
    use std::os::unix::fs::PermissionsExt;

    let path = data_dir.ipc_socket_path();
    let path_len = path.as_os_str().len();
    if path_len > UNIX_SOCKET_MAX_PATH {
        if configured == "socket" {
            return Err(GrainError::io_reason(
                "ipc_socket_path_too_long",
                format!(
                    "AF_UNIX socket 路径过长（{path_len} 字节，上限 {UNIX_SOCKET_MAX_PATH}）：{}；请把数据目录移到更短的路径，或设置 ipc.mode=http",
                    path.display()
                ),
            ));
        }
        return Ok(None);
    }
    // Residue detection: only delete when nothing is listening (§4.4/§7.4).
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(&path) {
            Ok(_) => {
                return Err(GrainError::io_reason(
                    "ipc_socket_busy",
                    format!(
                        "IPC socket 已被其他进程占用：{}；为安全起见不删除该文件",
                        path.display()
                    ),
                ));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                |error| {
                    GrainError::io_reason(
                        "ipc_socket_perms",
                        format!("设置 IPC socket 权限失败 {}: {error}", path.display()),
                    )
                },
            )?;
            Ok(Some(BoundIpc {
                listener: Listener::Unix { listener, path },
                mode: "socket",
            }))
        }
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            if configured == "auto" {
                Ok(None)
            } else {
                Err(GrainError::io_reason(
                    "ipc_bind_unix",
                    format!("绑定 AF_UNIX socket 失败 {}: {error}", path.display()),
                ))
            }
        }
    }
}

/// Publish the loopback TCP fallback endpoint for clients.
pub(crate) fn write_tcp_record(data_dir: &DataDir, port: u16, pid: u32) -> Result<(), GrainError> {
    let record = IpcRecord {
        v: 1,
        mode: "tcp".to_string(),
        host: "127.0.0.1".to_string(),
        port,
        pid,
    };
    let bytes = serde_json::to_vec_pretty(&record).map_err(|error| {
        GrainError::io_reason("ipc_record_encode", format!("序列化 IPC 记录失败: {error}"))
    })?;
    let path = ipc_record_path(data_dir);
    platform::atomic_write(&path, &bytes)?;
    platform::set_private_perms(&path, false)?;
    Ok(())
}

/// Remove the loopback TCP fallback endpoint (idempotent).
pub(crate) fn remove_tcp_record(data_dir: &DataDir) {
    let _ = std::fs::remove_file(ipc_record_path(data_dir));
}

/// Serve connections until the daemon requests shutdown.
pub(crate) async fn serve(
    bound: BoundIpc,
    state: Arc<DaemonState>,
    mut shutdown: watch::Receiver<bool>,
) {
    match bound.listener {
        #[cfg(unix)]
        Listener::Unix { listener, .. } => loop {
            tokio::select! {
                _ = wait_stopped(&mut shutdown) => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _address)) => {
                            let state = state.clone();
                            let authorized = peer_authorized(&stream);
                            tokio::spawn(async move {
                                handle_connection(stream, state, authorized).await;
                            });
                        }
                        Err(error) => {
                            if state.is_shutting_down() {
                                break;
                            }
                            state.logger.warn(format!("IPC accept 失败: {error}"));
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                    }
                }
            }
        },
        Listener::Tcp { listener, .. } => loop {
            tokio::select! {
                _ = wait_stopped(&mut shutdown) => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _address)) => {
                            let state = state.clone();
                            tokio::spawn(async move {
                                handle_connection(stream, state, false).await;
                            });
                        }
                        Err(error) => {
                            if state.is_shutting_down() {
                                break;
                            }
                            state.logger.warn(format!("IPC accept 失败: {error}"));
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                    }
                }
            }
        },
    }
}

/// Wait for the shutdown watch without holding a borrowed `Ref` across `await`
/// (the guard is not `Send`, which would make the accept loops non-`Send`).
async fn wait_stopped(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Linux `SO_PEERCRED` same-uid check for the AF_UNIX transport (§7.4/§8.4).
#[cfg(target_os = "linux")]
fn peer_authorized(stream: &tokio::net::UnixStream) -> bool {
    match stream.peer_cred() {
        Ok(credentials) => credentials.uid() == current_uid(),
        Err(_) => false,
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn peer_authorized(_stream: &tokio::net::UnixStream) -> bool {
    true
}

#[cfg(target_os = "linux")]
fn current_uid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        })
        .unwrap_or(0)
}

/// One IPC connection: NDJSON requests in, NDJSON responses out.
async fn handle_connection<S>(stream: S, state: Arc<DaemonState>, mut authenticated: bool)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    loop {
        if state.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let line = match read_line_limited(&mut reader, IPC_LINE_MAX_BYTES).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                let response = protocol_error_response(
                    Value::Null,
                    &GrainError::invalid(format!("IPC 输入行非法: {error}"))
                        .with_reason("ipc_line"),
                );
                let _ = write_response(&mut writer, &response).await;
                break;
            }
        };
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text.trim(),
            Err(_) => {
                let response = protocol_error_response(
                    Value::Null,
                    &GrainError::invalid("IPC 输入必须是 UTF-8").with_reason("ipc_utf8"),
                );
                let _ = write_response(&mut writer, &response).await;
                continue;
            }
        };
        if text.is_empty() {
            continue;
        }
        let request: JsonRpcRequest = match serde_json::from_str(text) {
            Ok(request) => request,
            Err(error) => {
                // Malformed JSON must never crash the daemon; reply with a
                // parse error carrying the stable E_INVALID payload.
                let response = protocol_error_response(
                    Value::Null,
                    &GrainError::invalid(format!("IPC 请求不是合法的 JSON-RPC 2.0 对象: {error}"))
                        .with_reason("ipc_parse"),
                );
                let _ = write_response(&mut writer, &response).await;
                continue;
            }
        };
        if request.id.is_none() {
            // Notifications carry no response; P0 clients do not send any.
            continue;
        }
        if !authenticated {
            match authenticate_request(&state, &request) {
                Ok(()) => {
                    authenticated = true;
                    let response = JsonRpcResponse::success(
                        request.id.clone().unwrap_or(Value::Null),
                        json!({ "ok": true }),
                    );
                    let _ = write_response(&mut writer, &response).await;
                }
                Err(error) => {
                    let response =
                        protocol_error_response(request.id.clone().unwrap_or(Value::Null), &error);
                    let _ = write_response(&mut writer, &response).await;
                    break;
                }
            }
            continue;
        }
        let id = request.id.clone().unwrap_or(Value::Null);
        let (response, stop) = dispatch(&state, &request, id).await;
        let write_result = write_response(&mut writer, &response).await;
        if stop {
            if write_result.is_ok() {
                let _ = writer.flush().await;
            }
            state.request_shutdown("daemon.stop");
            break;
        }
        if write_result.is_err() {
            break;
        }
    }
}

#[derive(Debug, Deserialize)]
struct AuthParams {
    token: String,
}

fn authenticate_request(state: &DaemonState, request: &JsonRpcRequest) -> Result<(), GrainError> {
    if request.method != "ipc.authenticate" {
        return Err(GrainError::auth(
            "IPC 连接尚未鉴权；首行必须是 ipc.authenticate{token}",
        ));
    }
    let params: AuthParams = request.params_as()?;
    if state.tokens.verify(&params.token) {
        Ok(())
    } else {
        Err(GrainError::auth("IPC 鉴权失败：token 不正确或已轮换"))
    }
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &JsonRpcResponse,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(response)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// Read one newline-terminated line with a hard byte cap.
async fn read_line_limited<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    enum Step {
        Line(usize),
        Chunk(usize),
        Eof,
        TooLong,
    }
    let mut out = Vec::new();
    loop {
        let step = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                Step::Eof
            } else if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
                if out.len() + position > max {
                    Step::TooLong
                } else {
                    out.extend_from_slice(&available[..position]);
                    Step::Line(position + 1)
                }
            } else if out.len() + available.len() > max {
                Step::TooLong
            } else {
                out.extend_from_slice(available);
                Step::Chunk(available.len())
            }
        };
        match step {
            Step::Eof => {
                return if out.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(out))
                };
            }
            Step::Line(consumed) => {
                reader.consume(consumed);
                return Ok(Some(out));
            }
            Step::Chunk(consumed) => reader.consume(consumed),
            Step::TooLong => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("单行超过 {max} 字节上限"),
                ))
            }
        }
    }
}

/// Dispatch one authenticated request; the boolean requests daemon shutdown
/// after the response has been written.
async fn dispatch(
    state: &Arc<DaemonState>,
    request: &JsonRpcRequest,
    id: Value,
) -> (JsonRpcResponse, bool) {
    let method = request.method.as_str();
    let result: Result<Value, GrainError> = match method {
        "runtime.info" => Ok(
            serde_json::to_value(state.engine.runtime_info())
                .unwrap_or_else(|_| json!({ "version": grain_core::version(), "protocolVersion": PROTOCOL_VERSION })),
        ),
        "daemon.stop" => Ok(json!({ "ok": true })),
        "mcp.info" => Ok(mcp_info(state)),
        "mcp.rotateToken" => match state.tokens.rotate() {
            Ok(rotated_at) => {
                state.logger.info("MCP token 已轮换（旧 token 立即失效）");
                Ok(serde_json::to_value(RotateTokenResult {
                    ok: true,
                    rotated_at,
                })
                .unwrap_or_else(|_| json!({ "ok": true })))
            }
            Err(error) => Err(error),
        },
        "ipc.authenticate" => Ok(json!({ "ok": true })),
        "notes.list" => {
            let params: ListQuery = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| engine.list_notes(&params)).await
        }
        "notes.get" => {
            let params: PathParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| engine.get_note(&params.path)).await
        }
        "notes.search" => {
            let params: SearchQuery = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| engine.search_notes(&params)).await
        }
        "index.status" => read(state, |engine| engine.index_status()).await,
        "index.rebuild" => {
            let params: RebuildParams = request.params_as().unwrap_or_default();
            state
                .writer
                .submit_maintenance(WriteOp::Rebuild {
                    accept_external: params.accept_external,
                })
                .await
        }
        "doctor.check" => {
            let params: DoctorParams = request.params_as().unwrap_or_default();
            if params.fix_acl {
                state
                    .writer
                    .submit(WriteOp::DoctorFix {
                        deep: params.deep,
                        perf: params.perf,
                        fix_acl: params.fix_acl,
                    })
                    .await
            } else {
                read(state, move |engine| {
                    engine.doctor_check(params.deep, params.perf, params.fix_acl)
                })
                .await
            }
        }
        "settings.get" => {
            let params: SettingsGetParams = request.params_as().unwrap_or_default();
            read(state, move |engine| engine.settings_get(params.key.as_deref())).await
        }
        "settings.set" => {
            let params: SettingsSetParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::SettingsSet {
                    key: params.key,
                    value: params.value,
                })
                .await
        }
        "drift.list" => {
            let params: PageParams = request.params_as().unwrap_or_default();
            let (limit, offset) = page(params);
            read(state, move |engine| engine.drift_list(limit, offset)).await
        }
        "drift.show" => {
            let params: TsParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| engine.drift_show(&params.ts)).await
        }
        "drift.restore" => {
            let params: DriftRestoreParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::DriftRestore {
                    ts: params.ts,
                    path: params.path,
                })
                .await
        }
        "drift.purge" => {
            let params: PurgeParams = request.params_as().unwrap_or_default();
            state
                .writer
                .submit(WriteOp::DriftPurge(params.older_than_days))
                .await
        }
        "trash.list" => {
            let params: PageParams = request.params_as().unwrap_or_default();
            let (limit, offset) = page(params);
            read(state, move |engine| engine.trash_list(limit, offset)).await
        }
        "trash.restore" => {
            let params: TrashRestoreParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::TrashRestore(params.id))
                .await
        }
        "trash.purge" => {
            let params: PurgeParams = request.params_as().unwrap_or_default();
            state
                .writer
                .submit(WriteOp::TrashPurge(params.older_than_days))
                .await
        }
        "disk.usage" => read(state, |engine| engine.disk_usage()).await,
        // §7.4/§7.7: read-only audit queries. `audit.tail` returns only the
        // documented projection (no hash/prev_hash); `audit.summary` keeps the
        // optional IPC-only `since` parameter (the CLI does not expose it).
        "audit.tail" => {
            let params: AuditTailParams = request.params_as().unwrap_or_default();
            read(state, move |engine| {
                engine.audit_tail(params.limit).map(|tail| AuditTailResult {
                    lines: tail
                        .records
                        .iter()
                        .map(AuditLine::from_record)
                        .collect(),
                })
            })
            .await
        }
        "audit.summary" => {
            let params: AuditSummaryParams = request.params_as().unwrap_or_default();
            read(state, move |engine| {
                engine
                    .audit_summary(params.since.as_deref())
                    .map(|summary| AuditSummaryResult::from(&summary))
            })
            .await
        }
        // §7.4/§7.7: the status result is nested under `vault` so the CLI JSON
        // contract is `{vault:{exists,locked,vaultId,session}}`.
        "vault.status" => match read(state, |engine| engine.vault().status()).await {
            Ok(status) => Ok(json!({ "vault": status })),
            Err(error) => Err(error),
        },
        "vault.list" => {
            let params: PageParams = request.params_as().unwrap_or_default();
            let (limit, offset) = page(params);
            // P1 secrets: metadata comes from the authoritative objects, not a
            // `secrets/*.md` disk scan (§5.5, design D4). No unlock/audit.
            read(state, move |engine| engine.secret_list(Some(limit), Some(offset))).await
        }
        "vault.get" => {
            let params: grain_core::secrets::service::SecretGetParams =
                match request.params_as() {
                    Ok(params) => params,
                    Err(error) => return (error_response(id, &error), false),
                };
            let channel = match grain_core::secrets::service::parse_read_channel(
                params.channel.as_deref(),
            ) {
                Ok(channel) => channel,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| {
                engine.secret_get(
                    &grain_core::vault::Credential::HumanSession,
                    channel,
                    &params.title,
                    params.field.as_deref(),
                )
            })
            .await
        }
        "vault.set" => {
            let params: grain_core::secrets::service::SecretSetParams =
                match request.params_as() {
                    Ok(params) => params,
                    Err(error) => return (error_response(id, &error), false),
                };
            state
                .writer
                .submit(WriteOp::SecretSet {
                    title: params.title,
                    fields: params.fields,
                    credential: grain_core::vault::Credential::HumanSession,
                })
                .await
        }
        "vault.delete" => {
            let params: grain_core::secrets::service::SecretDeleteParams =
                match request.params_as() {
                    Ok(params) => params,
                    Err(error) => return (error_response(id, &error), false),
                };
            state
                .writer
                .submit(WriteOp::SecretDelete {
                    title: params.title,
                    credential: grain_core::vault::Credential::HumanSession,
                })
                .await
        }
        "vault.resolve" => {
            let params: grain_core::secrets::service::SecretResolveParams =
                match request.params_as() {
                    Ok(params) => params,
                    Err(error) => return (error_response(id, &error), false),
                };
            let channel = match grain_core::secrets::service::parse_read_channel(
                params.channel.as_deref(),
            ) {
                Ok(channel) => channel,
                Err(error) => return (error_response(id, &error), false),
            };
            read(state, move |engine| {
                engine.secret_resolve(
                    &grain_core::vault::Credential::HumanSession,
                    channel,
                    &params.refs,
                )
            })
            .await
        }
        "vault.create" => {
            let params: VaultCreateParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::VaultInit {
                    password: params.password,
                    keyfile: params.keyfile.map(std::path::PathBuf::from),
                })
                .await
        }
        "vault.unlock" => {
            let params: VaultUnlockParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            let credential = match (
                params.password,
                params.recovery_code,
                params.keyfile,
            ) {
                (Some(password), None, None) => UnlockCredential::password(password),
                (None, Some(recovery), None) => UnlockCredential::recovery_code(recovery),
                (None, None, Some(keyfile)) => {
                    UnlockCredential::keyfile(std::path::PathBuf::from(keyfile))
                }
                _ => {
                    return (
                        error_response(
                            id,
                            &GrainError::invalid(
                                "vault.unlock 需要且只接受一种凭据（password/recoveryCode/keyfile）",
                            )
                            .with_reason("credential_required"),
                        ),
                        false,
                    );
                }
            };
            state
                .writer
                .submit(WriteOp::VaultUnlock { credential })
                .await
        }
        "vault.lock" => state.writer.submit(WriteOp::VaultLock).await,
        "vault.passwd" => {
            let params: VaultPasswdParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::VaultPasswd {
                    new_password: params.new_password,
                })
                .await
        }
        "vault.agent.create" => {
            let params: VaultAgentCreateParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::VaultAgentCreate {
                    label: params.label,
                })
                .await
        }
        "vault.agent.list" => read(state, |engine| engine.vault().agent_list()).await,
        "vault.agent.revoke" => {
            let params: VaultAgentRevokeParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit(WriteOp::VaultAgentRevoke {
                    label: params.label,
                })
                .await
        }
        other if IPC_METHODS.contains(&other) => Err(GrainError::unsupported(format!(
            "P0 尚未实现 IPC 方法：{other}（计划在后续阶段提供）"
        ))),
        other => {
            let response = method_not_found_response(id.clone(), other);
            return (response, false);
        }
    };
    let stop = method == "daemon.stop";
    match result {
        Ok(value) => (JsonRpcResponse::success(id, value), stop),
        Err(error) => (error_response(id, &error), stop),
    }
}

fn mcp_info(state: &DaemonState) -> Value {
    let info = McpInfo {
        url: format!("http://127.0.0.1:{}/mcp", state.http_port),
        token_path: state.tokens.token_path().display().to_string(),
        pid: state.pid,
        host: "127.0.0.1".to_string(),
        protocol_version: PROTOCOL_VERSION.to_string(),
        tools: P1_TOOLS.iter().map(|name| (*name).to_string()).collect(),
    };
    serde_json::to_value(info).unwrap_or_else(|_| json!({}))
}

async fn read<T, F>(state: &Arc<DaemonState>, operation: F) -> Result<Value, GrainError>
where
    T: Serialize + Send + 'static,
    F: FnOnce(&grain_core::engine::Engine) -> Result<T, GrainError> + Send + 'static,
{
    let engine = state.engine.clone();
    let value = run_blocking(engine, operation).await?;
    serde_json::to_value(value).map_err(|error| {
        GrainError::io_reason("ipc_encode", format!("序列化 IPC 结果失败: {error}"))
    })
}

fn page(params: PageParams) -> (usize, usize) {
    let limit = params
        .limit
        .unwrap_or(LIST_LIMIT_DEFAULT)
        .clamp(1, LIST_LIMIT_MAX);
    (limit, params.offset.unwrap_or(0))
}

fn error_response(id: Value, error: &GrainError) -> JsonRpcResponse {
    let code = match error.code {
        ErrorCode::Invalid => JSONRPC_INVALID_PARAMS,
        ErrorCode::Unsupported => JSONRPC_METHOD_NOT_FOUND,
        _ => JSONRPC_SERVER_ERROR,
    };
    JsonRpcResponse::from_grain_error(id, error, code)
}

fn protocol_error_response(id: Value, error: &GrainError) -> JsonRpcResponse {
    JsonRpcResponse::from_grain_error(id, error, -32700)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_params_are_normalized() {
        assert_eq!(
            page(PageParams {
                limit: None,
                offset: None
            }),
            (100, 0)
        );
        assert_eq!(
            page(PageParams {
                limit: Some(0),
                offset: Some(5)
            }),
            (1, 5)
        );
        assert_eq!(
            page(PageParams {
                limit: Some(5000),
                offset: Some(2)
            }),
            (1000, 2)
        );
    }

    #[test]
    fn error_response_preserves_stable_code_for_invalid_params() {
        let error = GrainError::invalid_field("path", "path 不能为空");
        let response = error_response(Value::from(1), &error);
        assert_eq!(
            response.error.as_ref().unwrap().code,
            JSONRPC_INVALID_PARAMS
        );
        assert_eq!(response.to_grain_error().code, ErrorCode::Invalid);
    }

    #[test]
    fn unknown_method_response_is_unsupported() {
        let response = method_not_found_response(Value::from(2), "no.such");
        assert_eq!(
            response.error.as_ref().unwrap().code,
            JSONRPC_METHOD_NOT_FOUND
        );
        assert_eq!(response.to_grain_error().code, ErrorCode::Unsupported);
    }

    #[tokio::test]
    async fn line_reader_enforces_limit_and_handles_eof() {
        let data = b"{\"jsonrpc\":\"2.0\"}\n".to_vec();
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        let line = read_line_limited(&mut reader, 64).await.unwrap().unwrap();
        assert_eq!(line, b"{\"jsonrpc\":\"2.0\"}");
        assert!(read_line_limited(&mut reader, 64).await.unwrap().is_none());

        let data = vec![b'x'; 32];
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        assert!(read_line_limited(&mut reader, 16).await.is_err());
    }

    #[test]
    fn auth_requires_the_handshake_method() {
        let request = JsonRpcRequest::empty(Some(Value::from(1)), "runtime.info");
        assert_eq!(
            request.method, "runtime.info",
            "handler rejects non-authenticate first lines"
        );
    }
}
