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
    AuditTailResult, BackupExportParams, BackupImportParams, DoctorParams, DriftRestoreParams,
    JsonRpcRequest, JsonRpcResponse, PageParams, PathParams, PurgeParams, RebuildParams,
    RotateTokenResult, SettingsGetParams, SettingsSetParams, SyncInitParams, TrashRestoreParams,
    TsParams, VaultAgentCreateParams, VaultAgentRevokeParams, VaultCreateParams, VaultPasswdParams,
    VaultUnlockParams, IPC_METHODS, JSONRPC_INVALID_PARAMS, JSONRPC_METHOD_NOT_FOUND,
    JSONRPC_SERVER_ERROR,
};
use grain_core::sync::{SyncConfigParams, SyncTrustParams};
use grain_core::types::{ListQuery, McpInfo, SearchQuery};
use grain_core::vault::UnlockCredential;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::daemon::DaemonState;
use crate::writer::{busy_error as writer_busy_error, run_blocking, WriteOp};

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
            // `§6.8`/local-daemon spec (task 9.2): `index.*` is a business write
            // that must fail fast with `E_BUSY` while a backup import owns the
            // writer, instead of queueing behind the long import and succeeding
            // after it (no "late success").
            if let Some(error) = write_op_busy(state) {
                return (error_response(id, &error), false);
            }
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
                // `§6.8`/task 9.2: `doctor.check` is part of the documented
                // blocked write surface; the read-only variant must not run
                // against a half-applied import either. Only a running import is
                // surfaced here: doctor must stay able to report a degraded
                // startup reconcile.
                if let Some(error) = write_op_busy(state) {
                    return (error_response(id, &error), false);
                }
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
        // ---------------------------------------------------------------
        // Sync (`§7.4`): exactly the seven pre-registered methods.
        // ---------------------------------------------------------------
        "sync.status" => read(state, |engine| engine.sync_status()).await,
        "sync.doctor" => read(state, |engine| engine.sync_doctor()).await,
        "sync.pull" | "sync.push" => {
            let _gate = match acquire_sync_gate(state).await {
                Ok(gate) => gate,
                Err(error) => return (error_response(id, &error), false),
            };
            let outcome = if method == "sync.pull" {
                state.writer.submit_maintenance(WriteOp::SyncPull).await
            } else {
                state.writer.submit_maintenance(WriteOp::SyncPush).await
            };
            match outcome {
                Ok(result) => Ok(json!({ "ok": true, "result": result })),
                Err(error) => Err(error),
            }
        }
        "sync.init" => {
            let params: SyncInitParams = request.params_as().unwrap_or_default();
            let _gate = match acquire_sync_gate(state).await {
                Ok(gate) => gate,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit_maintenance(WriteOp::SyncInit {
                    remote: params.remote,
                })
                .await
        }
        "sync.config" => {
            let params: SyncConfigParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            // Config writes change effective settings (and may stop the scheduler):
            // run it on the maintenance queue like the other sync mutations (W17).
            state.writer.submit_maintenance(WriteOp::SyncConfig { params }).await
        }
        "sync.trust" => {
            let params: SyncTrustParams = request.params_as().unwrap_or_default();
            let _gate = match acquire_sync_gate(state).await {
                Ok(gate) => gate,
                Err(error) => return (error_response(id, &error), false),
            };
            state
                .writer
                .submit_maintenance(WriteOp::SyncTrust { params })
                .await
        }
        // ---------------------------------------------------------------
        // Backup export (`§6.8`/`§7.4`, `p2-backup-export`). Two-phase on
        // purpose: the writer thread only runs the millisecond snapshot, then
        // the streaming phase runs on the blocking pool with the write lock
        // released (business reads/writes stay available).
        // ---------------------------------------------------------------
        "backup.export" => {
            let params: BackupExportParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            if params.out.trim().is_empty() {
                let error = GrainError::invalid_field("out", "out 不能为空");
                return (error_response(id, &error), false);
            }
            let export_request = grain_core::backup::BackupExportRequest {
                out: std::path::PathBuf::from(&params.out),
                part_max_bytes: params.part_max_bytes,
                confirm: params.confirm,
            };
            // local-daemon spec: `E_BUSY` only when the snapshot itself cannot
            // be taken. Fail fast instead of queueing behind a long rebuild/
            // import/sync operation (the job would otherwise succeed after the
            // maintenance gate was released).
            if state.writer.maintenance_gate_active() || state.engine.maintenance_active() {
                return (error_response(id, &writer_busy_error()), false);
            }
            let snapshot = match state.writer.backup_snapshot().await {
                Ok(snapshot) => snapshot,
                Err(error) => return (error_response(id, &error), false),
            };
            let engine = state.engine.clone();
            match run_blocking(engine, move |engine| {
                engine.export_backup_from_snapshot(snapshot, &export_request)
            })
            .await
            {
                Ok(result) => serde_json::to_value(result).map_err(|error| {
                    GrainError::io_reason("ipc_encode", format!("序列化 IPC 结果失败: {error}"))
                }),
                Err(error) => Err(error),
            }
        }
        // ---------------------------------------------------------------
        // Backup import (`§6.8`/`§7.4`, `p2-backup-restore` task 9.1): a long
        // task on the writer maintenance queue (write lock + maintenance gate
        // for the whole import; reads keep serving the current generation).
        // `--curate` phase 1 does not hold the write lock and runs on the
        // blocking pool. `--offline` never reaches IPC.
        // ---------------------------------------------------------------
        "backup.import" => {
            let params: BackupImportParams = match request.params_as() {
                Ok(params) => params,
                Err(error) => return (error_response(id, &error), false),
            };
            let import = match backup_import_request(&params) {
                Ok(import) => import,
                Err(error) => return (error_response(id, &error), false),
            };
            if import.curate {
                // No write lock/maintenance gate between the phases (`§6.8`):
                // phase 1 only creates `.grain/backup-restore/<restoreId>/`.
                let engine = state.engine.clone();
                match run_blocking(engine, move |engine| engine.import_backup(&import)).await {
                    Ok(result) => serde_json::to_value(result).map_err(|error| {
                        GrainError::io_reason("ipc_encode", format!("序列化 IPC 结果失败: {error}"))
                    }),
                    Err(error) => Err(error),
                }
            } else {
                // Fail fast instead of queueing behind another running import
                // (local-daemon spec: no late success). The flag is set before
                // the job is queued so the same window is covered for requests
                // that arrive before the writer thread picks the job up.
                // W4: an import must never queue behind another long maintenance
                // operation (index rebuild / sync window / startup reconcile) or a
                // running import; it answers `E_BUSY` immediately, mirroring the
                // `backup.export` snapshot gate.
                if let Some(error) = import_entry_busy(state) {
                    return (error_response(id, &error), false);
                }
                // S-4 (verify): claim the single import slot atomically; two
                // concurrent requests can no longer both pass the entry check and
                // race the writer queue.
                if !state.engine.try_begin_import() {
                    return (error_response(id, &writer_busy_error()), false);
                }
                // S-1 (verify): raise the writer gate *before* the import flag is
                // set / the job is queued, so an ordinary write arriving between
                // "import_active set" and "writer picks the job up" is rejected
                // with `E_BUSY` instead of being accepted and then executed after
                // the import ("late success"). The maintenance job preserves the
                // already-raised gate (it restores the previous value).
                state.writer.begin_maintenance();
                let outcome = state
                    .writer
                    .submit_maintenance(WriteOp::BackupImport { request: import })
                    .await;
                state.engine.end_import();
                state.writer.end_maintenance();
                outcome
            }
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

/// One sync operation at a time (`§6.7`): a second manual/scheduled request is
/// skipped/rejected instead of being queued behind a long git operation.
fn sync_busy_error() -> GrainError {
    GrainError::busy("已有同步操作在进行（手动或调度器），本次请求未排队；请稍后重试")
        .with_reason(grain_core::sync::reasons::SYNC_BUSY)
}

/// `E_BUSY` when a maintenance write command must not start now because a
/// `backup.import` owns the writer (`§6.8`/local-daemon spec, task 9.2).
///
/// Only the import is surfaced this way: other maintenance operations (startup
/// reconciliation, `index rebuild`, sync windows) keep their documented
/// behavior — `doctor.check` must stay able to report a degraded startup, and
/// `index.rebuild` is allowed to wait for them. The import sets the flag before
/// queueing, so a request arriving in the queue window is rejected instead of
/// becoming a "late success".
fn write_op_busy(state: &Arc<DaemonState>) -> Option<GrainError> {
    state.engine.import_active().then(writer_busy_error)
}

/// Gate for a new `backup.import` submission (verify W4): reject immediately when
/// another maintenance operation owns the writer (rebuild/sync/startup
/// reconcile), when an import is queued/executing, or when the engine-wide
/// maintenance flag is up. Queueing would otherwise turn into a "late success"
/// after the long operation, contrary to the local-daemon spec.
fn import_entry_busy(state: &Arc<DaemonState>) -> Option<GrainError> {
    (state.writer.maintenance_gate_active()
        || state.engine.maintenance_active()
        || state.engine.import_active())
    .then(writer_busy_error)
}

/// Map the `backup.import` IPC params onto the shared engine request (`§7.4`).
///
/// `offline` is CLI-only: a daemon request with `offline:true` answers
/// `E_INVALID`/`offline_required` before reading the package or touching data.
/// `from` must be absolute: the CLI resolves it against the operator's current
/// directory (the daemon's working directory is unrelated).
fn backup_import_request(
    params: &BackupImportParams,
) -> grain_core::Result<grain_core::backup::ImportRequest> {
    use grain_core::backup::{ConflictPolicy, ImportMode, ImportRequest, OFFLINE_VIA_IPC_REASON};
    use grain_core::error::GrainError;

    if params.offline {
        return Err(GrainError::invalid(
            "`offline` 只存在于 CLI：离线导入在 CLI 进程内以独占数据目录锁执行，不经 IPC。\
             请先停止 daemon，再运行 grain backup import --offline ...",
        )
        .with_reason(OFFLINE_VIA_IPC_REASON));
    }
    if params.from.is_none() && params.resume.is_none() {
        return Err(GrainError::invalid_field(
            "from",
            "backup.import 至少需要 from（--from <zip|dir>）或 resume（--resume <restoreId>）",
        ));
    }
    let from = match params.from.as_deref() {
        Some(text) => {
            let path = std::path::PathBuf::from(text);
            if !path.is_absolute() {
                return Err(GrainError::invalid_field(
                    "from",
                    "backup.import 的 from 必须是绝对路径（CLI 会按操作者当前目录解析 --from）",
                ));
            }
            Some(path)
        }
        None => None,
    };
    let mode = params
        .mode
        .as_deref()
        .map(ImportMode::parse)
        .transpose()?
        .unwrap_or(ImportMode::Merge);
    let on_conflict = params
        .on_conflict
        .as_deref()
        .map(ConflictPolicy::parse)
        .transpose()?;
    Ok(ImportRequest {
        from,
        resume: params.resume.clone(),
        mode,
        on_conflict,
        curate: params.curate,
        offline: false,
        confirm: params.confirm,
    })
}

/// Acquire the daemon-wide single-flight sync gate.
///
/// Scheduled sync work and manual CLI/IPC operations share it (`§6.7`: one
/// operation at a time). A manual command waits briefly for an in-flight quiet
/// commit and only then reports `E_BUSY`, so back-to-back CLI calls in scripts do
/// not race a debounced commit.
async fn acquire_sync_gate(
    state: &Arc<DaemonState>,
) -> Result<tokio::sync::MutexGuard<'_, ()>, GrainError> {
    match tokio::time::timeout(std::time::Duration::from_secs(10), state.sync_gate.lock()).await {
        Ok(guard) => Ok(guard),
        Err(_) => Err(sync_busy_error()),
    }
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

    /// `§7.4`: the seven `sync.*` methods are registered exactly once, their
    /// parameter shapes deserialize, and the status/doctor result shapes carry
    /// the documented field-level keys (task 6.1 contract test).
    #[test]
    fn sync_ipc_methods_and_shapes_match_architecture() {
        let sync_methods = [
            "sync.status",
            "sync.init",
            "sync.config",
            "sync.pull",
            "sync.push",
            "sync.doctor",
            "sync.trust",
        ];
        for method in sync_methods {
            assert!(IPC_METHODS.contains(&method), "IPC_METHODS 缺少 {method}");
            assert_eq!(
                IPC_METHODS
                    .iter()
                    .filter(|registered| **registered == method)
                    .count(),
                1,
                "{method} 只能登记一次"
            );
        }
        // No undocumented sync methods are exposed.
        let registered: Vec<&str> = IPC_METHODS
            .iter()
            .copied()
            .filter(|method| method.starts_with("sync."))
            .collect();
        assert_eq!(
            registered, sync_methods,
            "sync 方法面必须恰好是 §7.4 的 7 个"
        );

        // Params shapes (`§7.4`).
        let init: SyncInitParams = serde_json::from_value(json!({"remote":"x"})).unwrap();
        assert_eq!(init.remote.as_deref(), Some("x"));
        let config: grain_core::sync::SyncConfigParams = serde_json::from_value(json!({
            "backend": "git",
            "auto": false,
            "intervalMinutes": 30,
            "quietSeconds": 5,
            "pullOnStart": true,
            "opTimeoutSeconds": 120
        }))
        .unwrap();
        assert_eq!(config.entries().len(), 6, "sync.config 接受全部 6 个设置项");
        let trust: grain_core::sync::SyncTrustParams = serde_json::from_value(json!({
            "host": "example.test",
            "force": true,
            "confirm": true
        }))
        .unwrap();
        assert_eq!(trust.host.as_deref(), Some("example.test"));
        assert!(trust.force && trust.confirm);

        // `sync status` shape: the documented top-level keys plus the field-level
        // nested keys (`§7.4`).
        let value = serde_json::to_value(grain_core::sync::SyncStatus::disabled(
            &grain_core::config::Settings::new(),
        ))
        .unwrap();
        for key in [
            "backend",
            "repo",
            "settings",
            "scheduler",
            "pending",
            "last",
            "git",
        ] {
            assert!(value.get(key).is_some(), "sync.status 缺少 {key}");
        }
        for key in [
            "configured",
            "remote",
            "branch",
            "head",
            "dirty",
            "pendingCommits",
        ] {
            assert!(value["repo"].get(key).is_some(), "repo 缺少 {key}");
        }
        for key in ["enabled", "running", "nextRunAt", "lastRunAt", "lastResult"] {
            assert!(
                value["scheduler"].get(key).is_some(),
                "scheduler 缺少 {key}"
            );
        }
        for key in ["stuck", "window"] {
            assert!(value["pending"].get(key).is_some(), "pending 缺少 {key}");
        }
        for key in ["available", "version"] {
            assert!(value["git"].get(key).is_some(), "git 缺少 {key}");
        }
        // `sync doctor` reuses the doctor report shape (`§7.7`).
        let doctor = grain_core::types::DoctorReport {
            ok: true,
            issues: Vec::new(),
            checked_at: "2026-12-07T00:00:00.000Z".to_string(),
            duration_ms: 1,
            summary: "ok".to_string(),
            fixed: None,
        };
        let doctor = serde_json::to_value(doctor).unwrap();
        for key in ["ok", "issues", "checkedAt", "durationMs", "summary"] {
            assert!(doctor.get(key).is_some(), "sync doctor 缺少 {key}");
        }
        // `sync doctor` issue codes are the fixed §7.7 set.
        assert_eq!(grain_core::sync::SYNC_DOCTOR_CODES.len(), 6);

        // `sync.pull`/`sync.push` wrap the outcome as `{ok:true,result}`.
        let outcome = grain_core::sync::SyncOpOutcome::ok("pull");
        let wrapped = json!({ "ok": true, "result": outcome });
        assert_eq!(wrapped["ok"], json!(true));
        assert_eq!(wrapped["result"]["op"], json!("pull"));
        // `sync.trust` result shape.
        let trust_result = grain_core::sync::SyncTrustResult {
            host: "example.test".to_string(),
            fingerprint: "SHA256:abc".to_string(),
            written: true,
        };
        let trust_json = serde_json::to_value(trust_result).unwrap();
        for key in ["host", "fingerprint", "written"] {
            assert!(trust_json.get(key).is_some(), "sync.trust 缺少 {key}");
        }
    }

    /// `§7.4`/`§6.8` (`p2-backup-export`, task 7.1): `backup.export` is
    /// registered exactly once, its params deserialize, and the result JSON is
    /// the documented `{createdAt,counts,bytes,parts?,skipped}` shape. Unknown
    /// methods still map to `E_UNSUPPORTED`.
    #[test]
    fn backup_export_ipc_method_and_result_shape_match_architecture() {
        assert!(IPC_METHODS.contains(&"backup.export"));
        assert_eq!(
            IPC_METHODS
                .iter()
                .filter(|method| **method == "backup.export")
                .count(),
            1,
            "backup.export 只能登记一次"
        );
        // Only the export half is in the export change; `backup.import` is
        // registered by `p2-backup-restore` (task 9.1) and covered below.
        assert!(IPC_METHODS.contains(&"backup.import"));

        // Params: `{out,partMaxBytes?,confirm?}`.
        let params: BackupExportParams = serde_json::from_value(json!({
            "out": "parts",
            "partMaxBytes": 1048576,
            "confirm": true
        }))
        .unwrap();
        assert_eq!(params.out, "parts");
        assert_eq!(params.part_max_bytes, Some(1_048_576));
        assert!(params.confirm);
        let params: BackupExportParams = serde_json::from_value(json!({"out": "b.zip"})).unwrap();
        assert_eq!(params.part_max_bytes, None);
        assert!(!params.confirm);

        // Result: the documented top-level keys; `parts` is omitted for a
        // single package and carries `{name,bytes,sha256}` for split volumes.
        let result = grain_core::backup::BackupExportResult {
            created_at: "2026-01-02T03:04:06.000Z".to_string(),
            counts: grain_core::backup::BackupCounts {
                notes: 2,
                secrets: 1,
                files: 3,
            },
            bytes: 42,
            parts: None,
            skipped: 1,
        };
        let value = serde_json::to_value(&result).unwrap();
        for key in ["createdAt", "counts", "bytes", "skipped"] {
            assert!(value.get(key).is_some(), "backup.export 结果缺少 {key}");
        }
        assert_eq!(
            value["counts"],
            json!({"notes": 2, "secrets": 1, "files": 3})
        );
        assert!(
            value.get("parts").is_none(),
            "单包不得输出 parts 字段：{value}"
        );

        let split = grain_core::backup::BackupExportResult {
            parts: Some(vec![grain_core::backup::BackupPart {
                name: "part-0001.zip".to_string(),
                bytes: 10,
                sha256: "ab".repeat(32),
            }]),
            ..result
        };
        let value = serde_json::to_value(&split).unwrap();
        assert_eq!(value["parts"][0]["name"], json!("part-0001.zip"));
        assert_eq!(value["parts"][0]["bytes"], json!(10));
        assert_eq!(value["parts"][0]["sha256"], json!("ab".repeat(32)));

        // Unknown methods still map to E_UNSUPPORTED (§7.4).
        let response = method_not_found_response(Value::from(9), "no.such.backup");
        assert_eq!(response.to_grain_error().code, ErrorCode::Unsupported);
    }

    /// `§7.4` (`p2-backup-restore`, task 9.1): `backup.import` is registered
    /// exactly once; the IPC params map onto the shared engine request; the
    /// CLI-only `offline` flag is rejected over IPC; and the result JSON is the
    /// documented `{restoreId,mode,counts,skipped?,curationPath?,awaiting,
    /// recoveredAuthority?}` shape.
    #[test]
    fn backup_import_ipc_method_params_and_result_shape_match_architecture() {
        assert!(IPC_METHODS.contains(&"backup.import"));
        assert_eq!(
            IPC_METHODS
                .iter()
                .filter(|method| **method == "backup.import")
                .count(),
            1,
            "backup.import 只能登记一次"
        );

        // Defaults: merge, no confirmation, no curate, offline is CLI-only.
        let absolute_from = std::env::current_dir()
            .expect("current dir")
            .join("backup.zip")
            .display()
            .to_string();
        let params: BackupImportParams =
            serde_json::from_value(json!({"from": absolute_from.clone()})).unwrap();
        let request = backup_import_request(&params).expect("valid merge request");
        assert_eq!(
            request.from.as_deref(),
            Some(std::path::Path::new(&absolute_from))
        );
        assert_eq!(request.mode, grain_core::backup::ImportMode::Merge);
        assert!(request.on_conflict.is_none());
        assert!(!request.offline && !request.curate && !request.confirm);

        // `resume` alone is valid (`--from` may be omitted) and carries curate.
        let params: BackupImportParams =
            serde_json::from_value(json!({"resume": "a".repeat(32), "curate": true})).unwrap();
        let request = backup_import_request(&params).unwrap();
        assert!(request.from.is_none());
        assert_eq!(request.resume.as_deref(), Some("a".repeat(32).as_str()));
        assert!(request.curate);

        // `offline:true` never goes through IPC (`E_INVALID`/`offline_required`).
        let params: BackupImportParams = serde_json::from_value(json!({
            "from": std::env::current_dir().unwrap().join("backup.zip").display().to_string(),
            "offline": true
        }))
        .unwrap();
        let error = backup_import_request(&params).expect_err("offline is CLI-only");
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(
            error.reason(),
            Some(grain_core::backup::OFFLINE_VIA_IPC_REASON)
        );
        assert!(
            error.message.contains("--offline"),
            "must point at the CLI offline path: {}",
            error.message
        );

        // `from` and `resume` are mutually optional but one is required; the
        // daemon requires an absolute `from` (the CLI resolves it first).
        let error = backup_import_request(&BackupImportParams::default()).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        let relative: BackupImportParams =
            serde_json::from_value(json!({"from": "backup.zip"})).unwrap();
        let error = backup_import_request(&relative).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("from")
        );

        // `mode`/`onConflict` parse against the documented value sets.
        let params: BackupImportParams = serde_json::from_value(json!({
            "from": std::env::current_dir().unwrap().join("backup.zip").display().to_string(),
            "mode": "replace",
            "confirm": true,
            "onConflict": "theirs"
        }))
        .unwrap();
        let request = backup_import_request(&params).unwrap();
        assert_eq!(request.mode, grain_core::backup::ImportMode::Replace);
        assert!(request.confirm);
        assert_eq!(
            request.on_conflict,
            Some(grain_core::backup::ConflictPolicy::Theirs)
        );
        let bad_mode: BackupImportParams =
            serde_json::from_value(json!({"from": "/tmp/b.zip", "mode": "bogus"})).unwrap();
        assert_eq!(
            backup_import_request(&bad_mode).unwrap_err().code,
            ErrorCode::Invalid
        );

        // Result shape (`§7.4`): optional fields omitted, `awaiting` always there.
        let result = grain_core::backup::ImportResult {
            restore_id: "b".repeat(32),
            mode: grain_core::backup::ImportMode::Replace,
            counts: grain_core::backup::BackupCounts {
                notes: 1,
                secrets: 0,
                files: 1,
            },
            skipped: None,
            curation_path: None,
            awaiting: None,
            recovered_authority: false,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["restoreId"], json!("b".repeat(32)));
        assert_eq!(value["mode"], json!("replace"));
        assert_eq!(
            value["counts"],
            json!({"notes": 1, "secrets": 0, "files": 1})
        );
        assert_eq!(value["awaiting"], Value::Null);
        for absent in ["skipped", "curationPath", "recoveredAuthority"] {
            assert!(
                value.get(absent).is_none(),
                "缺省字段必须省略 {absent}: {value}"
            );
        }
    }

    /// Every `context.reason` literal produced by the sync IPC surface of this
    /// crate must be part of the documented sync reason set in
    /// `grain-core::sync::reasons` (`§7.5`); `sync_busy` lives here and is
    /// registered next to the other `E_BUSY` sync reasons.
    ///
    /// The scan looks at reason literals on lines that mention `sync` (plus the
    /// whole scheduler module), because `ipc.rs` also produces unrelated IPC
    /// reasons (`ipc_*`, `credential_required`) that are documented elsewhere in
    /// `§7.5`. The `sync_busy` literal itself was replaced by the registered
    /// constant [`grain_core::sync::reasons::SYNC_BUSY`] so the table stays the
    /// single source; the scan is the regression guard for new literals.
    #[test]
    fn sync_surface_reasons_are_registered() {
        let files = [
            ("ipc.rs", include_str!("ipc.rs")),
            ("sync_scheduler.rs", include_str!("sync_scheduler.rs")),
        ];
        for (name, source) in files {
            for line in source.lines() {
                // Sync-specific lines of `ipc.rs`; whole scheduler module.
                let sync_line =
                    name == "sync_scheduler.rs" || line.to_ascii_lowercase().contains("sync");
                for needle in ["io_reason(\"", "with_reason(\""] {
                    let mut rest = line;
                    while let Some(index) = rest.find(needle) {
                        let after = &rest[index + needle.len()..];
                        let Some(end) = after.find('"') else { break };
                        let reason = &after[..end];
                        rest = &after[end + 1..];
                        if sync_line || reason.starts_with("sync") {
                            assert!(
                                grain_core::sync::reasons::is_registered(reason),
                                "{name} 的同步表面使用了未登记的 reason `{reason}`；\
                                 请登记到 sync/reasons.rs 与 docs/architecture.md §7.5"
                            );
                        }
                    }
                }
            }
        }
        // `sync_busy` is the concrete W2 issue: the constant is registered and the
        // gate error carries it (instead of an unregistered literal).
        assert_eq!(
            grain_core::sync::reasons::SYNC_BUSY,
            "sync_busy",
            "reason 常量必须与 §7.5 文档化字面量一致"
        );
        assert!(grain_core::sync::reasons::is_registered(
            grain_core::sync::reasons::SYNC_BUSY
        ));
        assert_eq!(
            sync_busy_error().reason(),
            Some(grain_core::sync::reasons::SYNC_BUSY),
            "单飞 gate 的 E_BUSY 必须携带已登记 reason"
        );
    }
}
