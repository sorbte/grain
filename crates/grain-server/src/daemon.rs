//! Daemon lifecycle (`docs/architecture.md` §4.3/§4.4): startup order, single
//! instance lock, readiness, graceful shutdown.
//!
//! `run_foreground` is used by `grain daemon start --foreground` and by the
//! detached process the CLI spawns (`<exe> --data-dir <root> daemon start
//! --foreground`). Background spawning itself is the CLI's job; this module
//! only owns the foreground process plus the `daemon.log` sink.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use grain_core::config::Settings;
use grain_core::constants::{PROTOCOL_VERSION, SHUTDOWN_BUDGET_SECONDS};
use grain_core::engine::Engine;
use grain_core::error::{GrainError, Result};
use grain_core::layout::{now_rfc3339, DataDir};
use grain_core::platform::{self, FileLock};
use grain_core::types::{DaemonRecord, HealthState};
use grain_core::watch::{self, WatchHandle};
use tokio::sync::watch as tokio_watch;

use crate::http;
use crate::ipc;
use crate::logging::Logger;
use crate::token::TokenManager;
use crate::writer::{WriterClient, WriterHandle};

/// Shared runtime state handed to the HTTP/IPC/MCP surfaces.
pub(crate) struct DaemonState {
    pub(crate) engine: Arc<Engine>,
    pub(crate) writer: WriterClient,
    pub(crate) tokens: Arc<TokenManager>,
    pub(crate) logger: Arc<Logger>,
    pub(crate) data_dir: DataDir,
    pub(crate) settings: Settings,
    pub(crate) http_port: u16,
    pub(crate) ipc_mode: String,
    pub(crate) pid: u32,
    pub(crate) started_at: String,
    /// Set as soon as shutdown begins so `/mcp` answers `503 E_BUSY`.
    pub(crate) shutting_down: Arc<AtomicBool>,
    shutdown: tokio_watch::Sender<bool>,
}

impl DaemonState {
    /// Ask the main loop to start the documented shutdown sequence.
    pub(crate) fn request_shutdown(&self, reason: &str) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.logger.info(format!("收到停止请求：{reason}"));
        let _ = self.shutdown.send(true);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

/// Artifacts created during startup, kept together so a failed start can clean
/// up its residue (socket/record/pid) without touching user data.
struct Lifecycle {
    data_dir: DataDir,
    logger: Arc<Logger>,
    writer: Option<WriterHandle>,
    socket_path: Option<PathBuf>,
    daemon_json_written: bool,
}

impl Lifecycle {
    fn cleanup_after_failure(&mut self) {
        if let Some(writer) = self.writer.take() {
            let _ = writer.shutdown(Duration::from_secs(1));
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
        ipc::remove_tcp_record(&self.data_dir);
        if self.daemon_json_written {
            // A record with pid:null is the documented "not running" state.
            let _ = write_daemon_json(
                &self.data_dir,
                &self.logger,
                None,
                HealthState::Stopping,
                "127.0.0.1",
                0,
                "unknown",
                &now_rfc3339(),
            );
        }
    }
}

/// Foreground daemon entry point; returns the process exit code.
pub fn run_foreground(data_dir: Option<PathBuf>) -> i32 {
    match run(data_dir) {
        Ok(()) => 0,
        Err(error) => {
            // stderr carries the actionable startup error; the CLI surfaces it
            // and `daemon logs` keeps the stored copy.
            eprintln!("{error}");
            error.exit_code()
        }
    }
}

fn run(data_dir: Option<PathBuf>) -> Result<()> {
    let data = DataDir::resolve(data_dir.as_deref())?;
    data.ensure_runtime()?;
    let settings = Settings::load(&data.settings_path())?;
    let logger = Arc::new(Logger::open(
        &data.daemon_log_path(),
        settings.daemon_log_max_bytes(),
        settings.daemon_log_keep_files(),
    )?);
    let pid = std::process::id();
    logger.info(format!(
        "daemon 启动中 pid={pid} dataDir={} protocolVersion={PROTOCOL_VERSION}",
        data.display()
    ));

    // Step 3: single-instance exclusive lock (E_LOCKED with holder pid).
    let lock: FileLock = match platform::acquire_lock(&data.daemon_lock_path()) {
        Ok(lock) => lock,
        Err(error) => {
            // Windows byte-range locks can hide the pid line from a plain read;
            // daemon.json is the documented best-effort holder hint, so prefer
            // it when the lock file itself does not expose a pid.
            let holder = error.context().and_then(|context| context.pid).or_else(|| {
                grain_core::ipc_client::read_daemon_record(&data)
                    .ok()
                    .flatten()
                    .and_then(|record| record.pid)
            });
            logger.error(format!(
                "取得单实例锁失败 code={} pid={holder:?}",
                error.code.as_str()
            ));
            return Err(GrainError::locked(
                holder,
                format!(
                    "该数据目录已有 Grain 在运行（pid {}）；请运行 grain daemon status 查看，或先 grain daemon stop 停止已有实例",
                    holder
                        .map(|pid| pid.to_string())
                        .unwrap_or_else(|| "未知".to_string())
                ),
            ));
        }
    };
    logger.info("单实例锁已取得");

    // Token: generated on first successful start, read afterwards.
    let tokens = Arc::new(TokenManager::load_or_create(&data)?);
    logger.info("token 就绪（值不写日志）");

    // Step 4: open authority/schema; step 5: writer + maintenance gate.
    let engine = Arc::new(Engine::open_with_settings(data.clone(), settings.clone())?);
    // Route structured core events (watch/recovery/drift) through the rotating
    // daemon Logger instead of letting core append to daemon.log directly.
    {
        let logger = logger.clone();
        engine.set_event_sink(Arc::new(move |line: &str| logger.event_line(line)));
    }
    let writer = WriterHandle::spawn(engine.clone(), Some(logger.clone()))?;
    writer.begin_maintenance();
    logger.info("authority 已打开；writer 线程就绪（启动维护门已上锁）");

    let mut lifecycle = Lifecycle {
        data_dir: data,
        logger: logger.clone(),
        writer: Some(writer),
        socket_path: None,
        daemon_json_written: false,
    };
    let result = run_body(&mut lifecycle, engine, tokens, settings);
    if result.is_err() {
        lifecycle.cleanup_after_failure();
    }
    drop(lock);
    logger.info("daemon 进程结束");
    result
}

fn run_body(
    lifecycle: &mut Lifecycle,
    engine: Arc<Engine>,
    tokens: Arc<TokenManager>,
    settings: Settings,
) -> Result<()> {
    let data = lifecycle.data_dir.clone();
    let logger = lifecycle.logger.clone();
    let pid = std::process::id();

    // Step 7: one startup recovery pass while the maintenance gate is held.
    let mut degraded: Option<String> = None;
    logger.info("开始 recovery.run");
    match engine.run_recovery() {
        Ok(report) => {
            logger.info(format!(
                "recovery 完成 intents={} converged={} indexRepaired={} degraded={}",
                report.intents_seen,
                report.intents_converged,
                report.index_repaired,
                report.degraded
            ));
            if report.degraded {
                let reason = if report.reasons.is_empty() {
                    "recovery_degraded".to_string()
                } else {
                    format!("recovery_degraded: {}", report.reasons.join("; "))
                };
                degraded = Some(reason);
            }
        }
        Err(error) => {
            logger.error(format!(
                "recovery 失败 code={} reason={}；以降级状态继续（写操作 E_BUSY）",
                error.code.as_str(),
                error.reason().unwrap_or("-")
            ));
            degraded = Some(format!(
                "recovery_failed: {} {}",
                error.code.as_str(),
                error.reason().unwrap_or("-")
            ));
        }
    }
    if let Some(reason) = &degraded {
        engine.mark_degraded(reason.clone());
        engine.set_lifecycle(HealthState::Degraded);
    }

    // Steps 9-10: bind IPC + HTTP, publish daemon.json, become ready.
    let cores = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(2)
        .clamp(1, 4);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores)
        .enable_all()
        .build()
        .map_err(|error| {
            GrainError::io_reason("runtime", format!("创建 tokio runtime 失败: {error}"))
        })?;

    let port = settings.daemon_port();
    let (http_listener, bound_ipc) = runtime.block_on(async {
        let http_listener = http::bind(port).await?;
        let bound_ipc = ipc::bind(&data, &settings).await?;
        Ok::<_, GrainError>((http_listener, bound_ipc))
    })?;
    let http_port = http_listener
        .local_addr()
        .map_err(|error| {
            GrainError::io_reason("http_addr", format!("读取 HTTP 监听地址失败: {error}"))
        })?
        .port();
    let ipc_mode = bound_ipc.mode().to_string();
    if let Some(tcp_port) = bound_ipc.tcp_port() {
        ipc::write_tcp_record(&data, tcp_port, pid)?;
        logger.info(format!(
            "IPC 回退通道 127.0.0.1:{tcp_port}（Bearer 首行握手）"
        ));
    }
    if let Some(path) = bound_ipc.cleanup_path() {
        lifecycle.socket_path = Some(path);
    }
    logger.info(format!(
        "监听就绪：HTTP 127.0.0.1:{http_port}，IPC 模式 {ipc_mode}"
    ));

    let (shutdown_tx, shutdown_rx) = tokio_watch::channel(false);
    let state = Arc::new(DaemonState {
        engine: engine.clone(),
        writer: lifecycle
            .writer
            .as_ref()
            .expect("writer 在启动阶段存在")
            .client(),
        tokens,
        logger: logger.clone(),
        data_dir: data.clone(),
        settings: settings.clone(),
        http_port,
        ipc_mode: ipc_mode.clone(),
        pid,
        started_at: now_rfc3339(),
        shutting_down: Arc::new(AtomicBool::new(false)),
        shutdown: shutdown_tx,
    });

    let record_state = if degraded.is_some() {
        HealthState::Degraded
    } else {
        HealthState::Starting
    };
    write_daemon_record(&state, Some(pid), record_state)?;
    lifecycle.daemon_json_written = true;

    let http_task = runtime.spawn(http::serve(
        http_listener,
        state.clone(),
        shutdown_rx.clone(),
    ));
    let ipc_task = runtime.spawn(ipc::serve(bound_ipc, state.clone(), shutdown_rx.clone()));

    if degraded.is_none() {
        // Publish the ready state in daemon.json before flipping /health.ready so
        // clients observing readiness never see an inconsistent cached record.
        write_daemon_record(&state, Some(pid), HealthState::Ready)?;
        engine.mark_ready();
        logger.info("/health ready=true");
    } else {
        logger.warn("daemon 以降级状态启动：health.state=degraded，ready=false，写操作 E_BUSY");
    }

    // Steps 11: first reconciliation, then subscribe to file events.
    let mut watch_handle: Option<WatchHandle> = None;
    if degraded.is_none() {
        match engine.startup_reconcile() {
            Ok(report) => {
                // `startup_reconcile()` already sets `indexReady` from the index
                // health it repaired; do not overwrite it with an optimistic true.
                lifecycle
                    .writer
                    .as_ref()
                    .expect("writer 在启动阶段存在")
                    .end_maintenance();
                logger.info(format!(
                    "启动对账完成 indexReady={} checked={} restored={} unregistered={}",
                    engine.health().index_ready,
                    report.checked,
                    report.restored,
                    report.unregistered.len()
                ));
            }
            Err(error) => {
                logger.error(format!(
                    "启动对账失败 code={}；进入降级（写操作 E_BUSY）",
                    error.code.as_str()
                ));
                engine.mark_degraded(format!("startup_reconcile_failed: {}", error.code.as_str()));
                engine.set_lifecycle(HealthState::Degraded);
                let _ = write_daemon_record(&state, Some(pid), HealthState::Degraded);
            }
        }
        if !engine.is_degraded() {
            match watch::spawn_watch(engine.clone(), settings.clone()) {
                Ok(handle) => {
                    watch_handle = Some(handle);
                    logger.info("文件监听已启动");
                }
                Err(error) => {
                    logger.error(format!(
                        "启动文件监听失败 code={}；进入降级（写操作 E_BUSY）",
                        error.code.as_str()
                    ));
                    engine.mark_degraded(format!("watch_failed: {}", error.code.as_str()));
                    engine.set_lifecycle(HealthState::Degraded);
                    let _ = write_daemon_record(&state, Some(pid), HealthState::Degraded);
                }
            }
        }
    } else {
        logger.warn("降级模式下跳过启动对账与文件监听");
    }

    // Wait for Ctrl-C or `daemon.stop` (IPC).
    runtime.block_on(async {
        let mut shutdown_waiter = shutdown_rx.clone();
        tokio::select! {
            _ = shutdown_waiter.wait_for(|value| *value) => {}
            signal = tokio::signal::ctrl_c() => {
                if signal.is_ok() {
                    state.request_shutdown("Ctrl-C");
                }
            }
        }
    });

    // Shutdown order §4.3: stop accepting -> close listeners -> stop watch ->
    // drain writer -> pid:null -> release lock.
    engine.set_lifecycle(HealthState::Stopping);
    state.shutting_down.store(true, Ordering::SeqCst);
    let _ = write_daemon_record(&state, Some(pid), HealthState::Stopping);
    logger.info("开始优雅退出：停止接受新请求");
    let _ = state.shutdown.send(true);

    runtime.block_on(async {
        // Closing the listeners is expected to be immediate; keep a short bound
        // so the overall §4.3 shutdown budget (5 s) is never exceeded by the
        // 3 s writer drain + 0.5 s runtime teardown.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            let _ = http_task.await;
        })
        .await;
        ipc_task.abort();
    });
    if let Some(mut handle) = watch_handle.take() {
        handle.stop();
        logger.info("文件监听已停止");
    }

    let writer = lifecycle.writer.take().expect("writer 在退出阶段存在");
    if !writer.shutdown(Duration::from_secs(3)) {
        logger.warn("shutdown.drain_timeout：writer 队列未在 3 秒内排空（下次启动 recovery 收敛）");
    } else {
        logger.info("writer 队列已排空");
    }

    let _ = write_daemon_record(&state, None, HealthState::Stopping);
    if let Some(path) = lifecycle.socket_path.take() {
        let _ = std::fs::remove_file(path);
    }
    ipc::remove_tcp_record(&data);
    runtime.shutdown_timeout(Duration::from_millis(500));
    logger.info(format!(
        "daemon 已退出（预算 {} 秒，pid={pid}）",
        SHUTDOWN_BUDGET_SECONDS
    ));
    Ok(())
}

/// Write `daemon.json` atomically (best-effort runtime cache, never the lock).
pub(crate) fn write_daemon_record(
    state: &DaemonState,
    pid: Option<u32>,
    health: HealthState,
) -> Result<()> {
    write_daemon_json(
        &state.data_dir,
        &state.logger,
        pid,
        health,
        "127.0.0.1",
        state.http_port,
        &state.ipc_mode,
        &state.started_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_daemon_json(
    data_dir: &DataDir,
    logger: &Logger,
    pid: Option<u32>,
    health: HealthState,
    host: &str,
    port: u16,
    ipc_mode: &str,
    started_at: &str,
) -> Result<()> {
    let record = DaemonRecord {
        pid,
        host: host.to_string(),
        port,
        protocol_version: PROTOCOL_VERSION.to_string(),
        state: health,
        ipc_mode: Some(ipc_mode.to_string()),
        started_at: Some(started_at.to_string()),
    };
    let bytes = serde_json::to_vec_pretty(&record).map_err(|error| {
        GrainError::io_reason(
            "daemon_json_encode",
            format!("序列化 daemon.json 失败: {error}"),
        )
    })?;
    let path = data_dir.daemon_json_path();
    platform::atomic_write(&path, &bytes)?;
    logger.info(format!(
        "daemon.json 已更新 pid={pid:?} state={} port={port}",
        health.as_str()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn daemon_json_records_pid_null_on_exit_state() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let logger = Arc::new(Logger::open(&data.daemon_log_path(), 1024 * 1024, 2).unwrap());
        write_daemon_json(
            &data,
            &logger,
            None,
            HealthState::Stopping,
            "127.0.0.1",
            47821,
            "socket",
            "2026-12-05T00:00:00.000Z",
        )
        .unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.daemon_json_path()).unwrap()).unwrap();
        assert!(
            raw.get("pid").is_none(),
            "pid must serialize as absent/null"
        );
        assert_eq!(raw["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(raw["state"], "stopping");
        assert_eq!(raw["ipcMode"], "socket");
    }

    #[test]
    fn daemon_json_uses_camel_case_fields() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let logger = Arc::new(Logger::open(&data.daemon_log_path(), 1024 * 1024, 2).unwrap());
        write_daemon_json(
            &data,
            &logger,
            Some(42),
            HealthState::Ready,
            "127.0.0.1",
            47821,
            "http",
            "2026-12-05T00:00:00.000Z",
        )
        .unwrap();
        let record = grain_core::ipc_client::read_daemon_record(&data)
            .unwrap()
            .expect("daemon.json");
        assert_eq!(record.pid, Some(42));
        assert_eq!(record.state, HealthState::Ready);
        assert_eq!(record.port, 47821);
    }

    #[test]
    fn startup_error_exit_codes_are_stable() {
        assert_eq!(GrainError::locked(None, "x").exit_code(), 3);
        assert_eq!(GrainError::invalid("x").exit_code(), 2);
    }
}
