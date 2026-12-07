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
use std::time::{Duration, Instant};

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
use crate::sync_scheduler::{self, SyncScheduler};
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
    /// Single-flight gate shared by the sync scheduler and manual CLI/IPC sync
    /// operations (`§6.7`: one git operation at a time, busy runs skip).
    pub(crate) sync_gate: Arc<tokio::sync::Mutex<()>>,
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

// ---------------------------------------------------------------------------
// Structured startup timing (`docs/architecture.md` §9.3, design D3)
// ---------------------------------------------------------------------------

/// Phase names of the structured `startup.timing` event, in measurement order.
///
/// The order is part of the harness contract: the phases are cumulative
/// milliseconds since the startup origin, so every later phase is >= the
/// previous one and the last (`ready`) equals `startupMs`.
const STARTUP_TIMING_PHASES: [&str; 9] = [
    "resolve",
    "settings",
    "lock",
    "token",
    "engine",
    "recovery",
    "listen",
    "daemon_json",
    "ready",
];

/// Single phase of the `startup.timing` event (camelCase JSON: `{name, ms}`).
#[derive(Debug, serde::Serialize)]
struct StartupPhase {
    name: &'static str,
    ms: f64,
}

/// `startup.timing` JSON payload (camelCase JSON: `{startupMs, phases}`).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StartupTimingEvent<'a> {
    startup_ms: f64,
    phases: &'a [StartupPhase],
}

/// Monotonic in-process startup measurement (`Instant` based).
///
/// One instance is created immediately before the data-directory resolve in
/// `run()` and marked at each documented phase boundary. It only ever holds
/// phase names and numbers: no paths, tokens or content can leak into the
/// event.
#[derive(Debug)]
struct StartupTiming {
    origin: Instant,
    phases: Vec<StartupPhase>,
}

impl StartupTiming {
    fn start() -> Self {
        Self {
            origin: Instant::now(),
            phases: Vec::with_capacity(STARTUP_TIMING_PHASES.len()),
        }
    }

    /// Cumulative elapsed milliseconds since the origin, rounded to 3 decimals
    /// (rounding is monotonic, so the documented non-decreasing order holds).
    fn elapsed_ms(&self) -> f64 {
        let ms = self.origin.elapsed().as_secs_f64() * 1000.0;
        (ms * 1000.0).round() / 1000.0
    }

    /// Record one phase boundary; ignores duplicate/reordered names.
    fn mark(&mut self, name: &'static str) {
        debug_assert!(
            STARTUP_TIMING_PHASES.contains(&name),
            "undocumented startup phase {name}"
        );
        debug_assert!(
            self.phases.last().is_none_or(|last| {
                STARTUP_TIMING_PHASES
                    .iter()
                    .position(|phase| *phase == last.name)
                    .zip(
                        STARTUP_TIMING_PHASES
                            .iter()
                            .position(|phase| *phase == name),
                    )
                    .is_some_and(|(last, current)| current > last)
            }),
            "startup phase {name} marked out of order"
        );
        self.phases.push(StartupPhase {
            name,
            ms: self.elapsed_ms(),
        });
    }

    /// Serialize the fixed event payload; the last phase must be `ready` so
    /// `startupMs` is exactly the cumulative ready time.
    fn payload(&self) -> Option<String> {
        let startup_ms = self.phases.last()?.ms;
        serde_json::to_string(&StartupTimingEvent {
            startup_ms,
            phases: &self.phases,
        })
        .ok()
    }
}

/// Emit the single structured `startup.timing` INFO line.
///
/// Returns `None` (and writes nothing) for a degraded startup: the event only
/// describes a successful startup that publishes `/health.ready` (design D3).
/// The line is emitted before `engine.mark_ready()` so a harness that observes
/// readiness can always find it in `daemon.log`.
fn emit_startup_timing(
    timing: &mut StartupTiming,
    logger: &Logger,
    degraded: bool,
) -> Option<String> {
    if degraded {
        return None;
    }
    timing.mark("ready");
    let payload = timing.payload()?;
    logger.info(format!("startup.timing {payload}"));
    Some(payload)
}

#[cfg(test)]
impl DaemonState {
    /// Minimal `DaemonState` for MCP/HTTP handler unit tests.
    ///
    /// No listeners are bound and the shutdown channel has no observer; only the
    /// fields the tool handlers read are populated. Test-only (never part of the
    /// production startup path).
    pub(crate) fn for_test(
        engine: Arc<Engine>,
        writer: WriterClient,
        tokens: Arc<TokenManager>,
        logger: Arc<Logger>,
        data_dir: DataDir,
    ) -> Arc<Self> {
        let settings = engine.settings().clone();
        let (shutdown, _receiver) = tokio_watch::channel(false);
        Arc::new(Self {
            engine,
            writer,
            tokens,
            logger,
            data_dir,
            settings,
            http_port: 0,
            ipc_mode: "test".to_string(),
            pid: std::process::id(),
            started_at: now_rfc3339(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            sync_gate: Arc::new(tokio::sync::Mutex::new(())),
            shutdown,
        })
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

// ---------------------------------------------------------------------------
// Startup reconciliation watchdog (§4.3 step 11, p0-closeout design D3)
// ---------------------------------------------------------------------------

/// Stable degraded reason recorded when startup reconciliation misses its
/// budget (`docs/architecture.md` §4.3 step 11 / §7.3).
pub(crate) const STARTUP_RECONCILE_TIMEOUT_REASON: &str = "startup_reconcile_timeout";

/// Debug-only env hook used by `crates/grain/tests/e2e_acceptance.rs` to hold the
/// startup reconciliation past the watchdog budget. Never compiled into a
/// release build (the accessor below is the only user).
#[cfg(debug_assertions)]
const SLOW_STARTUP_RECONCILE_ENV: &str = "GRAIN_TEST_SLOW_STARTUP_RECONCILE_MS";

/// Outcome of waiting for the startup reconciliation worker under its budget.
enum StartupReconcileOutcome {
    /// The worker finished in time and returned the reconciliation result.
    Completed(Result<grain_core::watch::ReconcileReport>),
    /// The deadline elapsed while the worker was still running.
    TimedOut,
}

/// Test-only slow-startup injection: only present in debug builds, and only when
/// the explicit environment hook is set. Release builds always return zero and
/// never read the environment.
fn startup_reconcile_test_delay() -> Duration {
    #[cfg(debug_assertions)]
    {
        let Ok(raw) = std::env::var(SLOW_STARTUP_RECONCILE_ENV) else {
            return Duration::ZERO;
        };
        if let Ok(milliseconds) = raw.trim().parse::<u64>() {
            return Duration::from_millis(milliseconds);
        }
    }
    Duration::ZERO
}

/// Run `startup_reconcile` on a dedicated thread and wait at most `budget`.
///
/// The worker is the only writer during step 11 (the daemon-level maintenance
/// gate is still held, so business writes fail fast with `E_BUSY` and the main
/// thread never mutates domain state). When the budget elapses the worker is
/// *abandoned* rather than killed (Rust threads cannot be cancelled safely):
/// the abandoned flag makes it skip reconciliation if it has not started yet,
/// and a late completion is never allowed to report readiness again.
///
/// Returns the outcome plus the worker join handle for the timeout case, so the
/// caller can wait a bounded moment during shutdown (and tests can reap it).
fn wait_for_startup_reconcile(
    engine: Arc<Engine>,
    logger: Arc<Logger>,
    budget: Duration,
    pre_delay: Duration,
) -> (StartupReconcileOutcome, Option<std::thread::JoinHandle<()>>) {
    let abandoned = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker_engine = engine.clone();
    let worker_logger = logger.clone();
    let worker_abandoned = abandoned.clone();
    let spawned = std::thread::Builder::new()
        .name("grain-startup-reconcile".to_string())
        .spawn(move || {
            if !pre_delay.is_zero() {
                worker_logger.warn(format!(
                    "startup.reconcile_slow_test_hook：延迟 {}ms（仅 debug 构建测试注入，生产不生效）",
                    pre_delay.as_millis()
                ));
                std::thread::sleep(pre_delay);
            }
            if worker_abandoned.load(Ordering::SeqCst) {
                worker_logger.warn(
                    "startup.reconcile_abandoned：对账超出预算后才开始，已跳过（daemon 保持 degraded）",
                );
                return;
            }
            let result = worker_engine.startup_reconcile();
            if worker_abandoned.load(Ordering::SeqCst) {
                // The deadline already transitioned the daemon to degraded. A late
                // completion must not re-publish `indexReady` or claim readiness:
                // keep the gate up and require an explicit restart/rebuild repair.
                worker_engine.set_index_ready(false);
                worker_engine.mark_degraded("startup_reconcile_completed_late");
                worker_engine.set_lifecycle(HealthState::Degraded);
                worker_logger.warn(
                    "startup.reconcile_completed_late：对账在超时后才完成；daemon 保持 degraded，\
                     修复：grain daemon restart（必要时 grain index rebuild）",
                );
                return;
            }
            let _ = sender.send(result);
        });
    let worker = match spawned {
        Ok(worker) => worker,
        Err(error) => {
            let grain = GrainError::io_reason(
                "startup_reconcile_spawn",
                format!("启动对账工作线程失败: {error}"),
            );
            return (StartupReconcileOutcome::Completed(Err(grain)), None);
        }
    };
    match receiver.recv_timeout(budget) {
        Ok(result) => {
            // The worker sent its result and is about to return; reaping keeps the
            // success path free of lingering threads.
            let _ = worker.join();
            (StartupReconcileOutcome::Completed(result), None)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            abandoned.store(true, Ordering::SeqCst);
            (StartupReconcileOutcome::TimedOut, Some(worker))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // The worker panicked before sending anything; the daemon must not
            // pretend reconciliation succeeded.
            let _ = worker.join();
            let grain = GrainError::io_reason(
                "startup_reconcile_worker_gone",
                "启动对账工作线程意外退出（panic），未完成对账",
            );
            (StartupReconcileOutcome::Completed(Err(grain)), None)
        }
    }
}

/// Apply the documented degraded transition for a stuck startup reconciliation:
/// `lifecycle=degraded`, `ready=false` (derived), `indexReady=false`, reason
/// recorded for `/health` consumers, `daemon status` and `doctor` repair hints.
fn degrade_for_startup_reconcile_timeout(engine: &Engine) {
    engine.mark_degraded(STARTUP_RECONCILE_TIMEOUT_REASON);
    engine.set_lifecycle(HealthState::Degraded);
    engine.set_index_ready(false);
}

/// Wait a bounded moment for an abandoned reconciliation worker during shutdown.
///
/// The worker may be sleeping/blocked inside reconciliation; the shutdown budget
/// (§4.3: 5 s) must win, so the thread is left detached when it does not finish.
fn wait_abandoned_reconcile_worker(
    worker: &mut Option<std::thread::JoinHandle<()>>,
    logger: &Logger,
) {
    let Some(worker) = worker.take() else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    while !worker.is_finished() {
        if Instant::now() >= deadline {
            logger.warn(
                "shutdown.reconcile_still_running：超时后的启动对账仍在后台执行；进程退出（下次启动 recovery 收敛）",
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = worker.join();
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
    // Origin of the in-process startup measurement (design D3): immediately
    // before the data-directory resolve, measured with `Instant`.
    let mut timing = StartupTiming::start();
    let data = DataDir::resolve(data_dir.as_deref())?;
    data.ensure_runtime()?;
    timing.mark("resolve");
    let settings = Settings::load(&data.settings_path())?;
    let logger = Arc::new(Logger::open(
        &data.daemon_log_path(),
        settings.daemon_log_max_bytes(),
        settings.daemon_log_keep_files(),
    )?);
    timing.mark("settings");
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
    timing.mark("lock");
    logger.info("单实例锁已取得");

    // Token: generated on first successful start, read afterwards.
    let tokens = Arc::new(TokenManager::load_or_create(&data)?);
    timing.mark("token");
    logger.info("token 就绪（值不写日志）");

    // Step 4: open authority/schema; step 5: writer + maintenance gate.
    let engine = Arc::new(Engine::open_with_settings(data.clone(), settings.clone())?);
    // Route structured core events (watch/recovery/drift) through the rotating
    // daemon Logger instead of letting core append to daemon.log directly.
    {
        let logger = logger.clone();
        engine.set_event_sink(Arc::new(move |line: &str| logger.event_line(line)));
    }
    let (sync_notifier, sync_writes) = sync_scheduler::notifier_channel();
    let writer = WriterHandle::spawn(engine.clone(), Some(logger.clone()), Some(sync_notifier))?;
    writer.begin_maintenance();
    timing.mark("engine");
    logger.info("authority 已打开；writer 线程就绪（启动维护门已上锁）");

    // §5.7/§4.3: the audit log was opened and repaired during Engine init, after
    // the rotating event sink is installed it is announced here and before the
    // daemon publishes `ready`. A fail-closed audit is reported (WARN) but never
    // as a successful repair event and never by changing the global
    // `ready`/`degraded` lifecycle (§10.2 clarification for this change).
    if engine.announce_audit_repair() {
        logger.info("audit.repair 已写入 daemon.log（启动修复截断了审计末尾半行）");
    }
    let audit_status = engine.audit_status();
    if !audit_status.healthy {
        let reason = audit_status
            .failure
            .as_ref()
            .map(|failure| failure.reason.as_str())
            .unwrap_or("-");
        logger.warn(format!(
            "审计日志 fail-closed（reason={reason}）：明文读取将返回 E_IO；未改变 daemon ready/degraded 状态，请运行 grain doctor check 获取恢复指引"
        ));
    }

    let mut lifecycle = Lifecycle {
        data_dir: data,
        logger: logger.clone(),
        writer: Some(writer),
        socket_path: None,
        daemon_json_written: false,
    };
    let result = run_body(
        &mut lifecycle,
        engine,
        tokens,
        settings,
        sync_writes,
        &mut timing,
    );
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
    sync_writes: tokio::sync::mpsc::UnboundedReceiver<()>,
    timing: &mut StartupTiming,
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
    timing.mark("recovery");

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
    // The `listen` phase covers the tokio runtime build plus both binds (and the
    // optional TCP fallback record), as documented for design D3.
    timing.mark("listen");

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
        sync_gate: Arc::new(tokio::sync::Mutex::new(())),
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
    // `daemon_json` covers building `DaemonState`, writing the `starting` record
    // and spawning both serve tasks (design D3).
    timing.mark("daemon_json");

    if degraded.is_none() {
        // Publish the ready state in daemon.json before flipping /health.ready so
        // clients observing readiness never see an inconsistent cached record.
        write_daemon_record(&state, Some(pid), HealthState::Ready)?;
        // Structured startup timing (design D3): one INFO event, emitted before
        // mark_ready so the harness finds it as soon as `/health.ready` is true.
        // A degraded startup never emits it (the payload return is only used by
        // the unit test).
        let _ = emit_startup_timing(timing, &logger, false);
        engine.mark_ready();
        logger.info("/health ready=true");
    } else {
        logger.warn("daemon 以降级状态启动：health.state=degraded，ready=false，写操作 E_BUSY");
    }

    // Step 11 (§4.3): startup reconciliation runs under the daemon-level
    // maintenance gate. The watchdog budget is `daemon.startTimeoutSeconds`: if
    // the worker is still reconciling at the deadline the daemon must stop
    // claiming readiness instead of staying `ready` indefinitely (design D3).
    let mut watch_handle: Option<WatchHandle> = None;
    let mut startup_reconcile_worker: Option<std::thread::JoinHandle<()>> = None;
    if degraded.is_none() {
        let budget = Duration::from_secs(settings.daemon_start_timeout_secs());
        let (outcome, worker) = wait_for_startup_reconcile(
            engine.clone(),
            logger.clone(),
            budget,
            startup_reconcile_test_delay(),
        );
        startup_reconcile_worker = worker;
        match outcome {
            StartupReconcileOutcome::Completed(Ok(report)) => {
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
            StartupReconcileOutcome::Completed(Err(error)) => {
                logger.error(format!(
                    "启动对账失败 code={}；进入降级（写操作 E_BUSY）",
                    error.code.as_str()
                ));
                engine.mark_degraded(format!("startup_reconcile_failed: {}", error.code.as_str()));
                engine.set_lifecycle(HealthState::Degraded);
                engine.set_index_ready(false);
                let _ = write_daemon_record(&state, Some(pid), HealthState::Degraded);
            }
            StartupReconcileOutcome::TimedOut => {
                logger.error(format!(
                    "startup.reconcile_timeout：启动对账未在 {} 秒（daemon.startTimeoutSeconds）内完成；\
                     daemon 进入降级：ready=false、indexReady=false、业务写 E_BUSY、读沿用旧代际。\
                     修复：grain daemon restart（必要时 grain index rebuild）",
                    budget.as_secs()
                ));
                degrade_for_startup_reconcile_timeout(&engine);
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

    // §6.7/local-daemon: the sync scheduler runs inside the daemon only after
    // `ready` (the startup pull is asynchronous and must not delay readiness). A
    // `none` backend starts no task and spawns no git subprocess.
    let sync_scheduler = if degraded.is_none() && !engine.is_degraded() {
        Some(SyncScheduler::start(
            runtime.handle(),
            engine.clone(),
            state.writer.clone(),
            state.sync_gate.clone(),
            settings.clone(),
            sync_writes,
            shutdown_rx.clone(),
            logger.clone(),
        ))
    } else {
        logger.warn("降级模式下不启动同步调度器");
        None
    };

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
    // Stop scheduling before the writer drains; an in-flight operation is waited
    // for (within its own op budget) so a clean stop leaves no window behind.
    if let Some(scheduler) = sync_scheduler {
        runtime.block_on(async { scheduler.stop(Duration::from_secs(10)).await });
        logger.info("同步调度器已停止");
    }
    if let Some(mut handle) = watch_handle.take() {
        handle.stop();
        logger.info("文件监听已停止");
    }
    // An abandoned (timed-out) reconciliation worker may still be running; give
    // it a bounded moment so a nearly-finished pass can publish its result in an
    // orderly way before the process exits.
    wait_abandoned_reconcile_worker(&mut startup_reconcile_worker, &logger);

    let writer = lifecycle.writer.take().expect("writer 在退出阶段存在");
    if !writer.shutdown(Duration::from_secs(3)) {
        logger.warn("shutdown.drain_timeout：writer 队列未在 3 秒内排空（下次启动 recovery 收敛）");
    } else {
        logger.info("writer 队列已排空");
    }

    // §4.3 step 8 / §6.6: clear the in-memory DEK on shutdown. Keyring entries
    // are deliberately NOT deleted here (the next process may restore them).
    engine.vault().shutdown();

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

    // -----------------------------------------------------------------------
    // Startup reconciliation watchdog (§4.3 step 11)
    // -----------------------------------------------------------------------

    fn test_engine() -> (tempfile::TempDir, Arc<Engine>, Arc<Logger>) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let engine = Arc::new(Engine::open(data.clone()).expect("open engine"));
        let logger = Arc::new(Logger::open(&data.daemon_log_path(), 1024 * 1024, 2).unwrap());
        (dir, engine, logger)
    }

    #[test]
    fn startup_reconcile_within_budget_completes_and_keeps_ready() {
        let (_dir, engine, logger) = test_engine();
        engine.mark_ready();
        let (outcome, worker) = wait_for_startup_reconcile(
            engine.clone(),
            logger,
            Duration::from_secs(10),
            Duration::ZERO,
        );
        assert!(worker.is_none(), "成功路径不应遗留工作线程");
        match outcome {
            StartupReconcileOutcome::Completed(Ok(_)) => {}
            StartupReconcileOutcome::Completed(Err(error)) => {
                panic!("预算内对账不应失败：{}", error.message)
            }
            StartupReconcileOutcome::TimedOut => panic!("预算内对账不应超时"),
        }
        // In-budget completion keeps the documented behaviour unchanged.
        assert!(engine.health().ready, "预算内完成时 ready 不变");
        assert!(!engine.is_degraded(), "预算内完成不得降级");
    }

    #[test]
    fn startup_reconcile_timeout_degrades_health_and_abandons_worker() {
        let (_dir, engine, logger) = test_engine();
        engine.mark_ready();
        let started = Instant::now();
        let (outcome, worker) = wait_for_startup_reconcile(
            engine.clone(),
            logger,
            Duration::from_millis(30),
            Duration::from_millis(300),
        );
        assert!(
            matches!(outcome, StartupReconcileOutcome::TimedOut),
            "超过预算必须报告 TimedOut"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "watchdog 必须在预算附近返回：{:?}",
            started.elapsed()
        );
        let worker = worker.expect("超时需返回工作线程句柄供有界等待");

        degrade_for_startup_reconcile_timeout(&engine);
        let health = engine.health();
        assert_eq!(
            health.state,
            HealthState::Degraded,
            "超时后 lifecycle=degraded"
        );
        assert!(!health.ready, "超时后 ready=false");
        assert!(!health.index_ready, "超时后 indexReady=false");
        assert!(
            engine
                .degraded_reasons()
                .contains(&STARTUP_RECONCILE_TIMEOUT_REASON.to_string()),
            "degraded reasons 必须包含 {STARTUP_RECONCILE_TIMEOUT_REASON}：{:?}",
            engine.degraded_reasons()
        );

        // The abandoned worker wakes up, sees the flag and must not publish a
        // success/readiness claim.
        worker.join().expect("abandoned worker should exit cleanly");
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(!engine.health().index_ready);
    }

    #[test]
    fn startup_reconcile_failure_does_not_report_ready() {
        let (_dir, engine, _logger) = test_engine();
        // Simulate the documented failure branch result handling: the daemon
        // must degrade and force indexReady=false even if recovery had set it.
        engine.mark_ready();
        engine.set_index_ready(true);
        let error = GrainError::io_reason("startup_reconcile_test", "injected failure");
        engine.mark_degraded(format!("startup_reconcile_failed: {}", error.code.as_str()));
        engine.set_lifecycle(HealthState::Degraded);
        engine.set_index_ready(false);
        let health = engine.health();
        assert_eq!(health.state, HealthState::Degraded);
        assert!(!health.ready);
        assert!(!health.index_ready);
    }

    #[test]
    fn shutdown_waits_bounded_for_an_abandoned_worker() {
        let (_dir, _engine, logger) = test_engine();
        let mut worker = Some(std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
        }));
        let started = Instant::now();
        wait_abandoned_reconcile_worker(&mut worker, &logger);
        assert!(worker.is_none(), "句柄必须被消费");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1200),
            "关闭时有界等待不得超过预算：{elapsed:?}"
        );

        // No worker: returns immediately.
        let mut none = None;
        let started = Instant::now();
        wait_abandoned_reconcile_worker(&mut none, &logger);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn startup_reconcile_test_delay_is_debug_only_and_parses_env() {
        // The hook must be inert unless the debug-only env var is set. Unit tests
        // do not set it here; the product e2e sets it for the debug binary.
        #[cfg(debug_assertions)]
        {
            // A malformed value must be ignored (no panic, no delay).
            std::env::set_var(SLOW_STARTUP_RECONCILE_ENV, "not-a-number");
            assert_eq!(startup_reconcile_test_delay(), Duration::ZERO);
            std::env::remove_var(SLOW_STARTUP_RECONCILE_ENV);
        }
        assert_eq!(startup_reconcile_test_delay(), Duration::ZERO);
    }

    // -----------------------------------------------------------------------
    // Structured startup timing (design D3 / task 2.1)
    // -----------------------------------------------------------------------

    fn timing_logger(dir: &tempfile::TempDir) -> (PathBuf, Arc<Logger>) {
        let path = dir.path().join("daemon.log");
        let logger = Arc::new(Logger::open(&path, 1024 * 1024, 2).unwrap());
        (path, logger)
    }

    #[test]
    fn startup_timing_event_is_structured_ordered_and_monotonic() {
        let dir = tempdir().unwrap();
        let (log_path, logger) = timing_logger(&dir);
        let mut timing = StartupTiming::start();
        // Same boundaries as the production path (ready is added by emit).
        for name in &STARTUP_TIMING_PHASES[..STARTUP_TIMING_PHASES.len() - 1] {
            timing.mark(name);
        }
        let payload =
            emit_startup_timing(&mut timing, &logger, false).expect("non-degraded startup emits");
        let event: serde_json::Value =
            serde_json::from_str(&payload).expect("startup.timing payload must be JSON");
        assert!(
            event["startupMs"]
                .as_f64()
                .is_some_and(|value| value >= 0.0),
            "startupMs must be a non-negative number: {payload}"
        );
        let phases = event["phases"].as_array().expect("phases must be an array");
        assert_eq!(
            phases.len(),
            STARTUP_TIMING_PHASES.len(),
            "every documented phase must be present: {payload}"
        );
        for (phase, expected) in phases.iter().zip(STARTUP_TIMING_PHASES) {
            assert_eq!(phase["name"].as_str(), Some(expected), "phase order");
            assert!(
                phase["ms"].as_f64().is_some_and(|value| value >= 0.0),
                "phase {expected} ms must be a number: {payload}"
            );
        }
        let mut previous = 0.0_f64;
        for phase in phases {
            let ms = phase["ms"].as_f64().expect("numeric phase ms");
            assert!(
                ms >= previous,
                "cumulative phase ms must be non-decreasing: {payload}"
            );
            previous = ms;
        }
        let last = phases.last().expect("non-empty phases");
        assert_eq!(last["name"].as_str(), Some("ready"));
        let startup_ms = event["startupMs"].as_f64().expect("numeric startupMs");
        assert_eq!(
            startup_ms,
            last["ms"].as_f64().expect("numeric ready ms"),
            "startupMs must equal the cumulative ready time"
        );

        // The physical line is one INFO line through the shared Logger; a line
        // written after readiness lands strictly after it (harness ordering).
        logger.info("startup.timing.sentinel");
        let text = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            text.matches("startup.timing ").count(),
            1,
            "exactly one startup.timing INFO line: {text}"
        );
        let event_line = text
            .lines()
            .find(|line| line.contains("startup.timing "))
            .expect("startup.timing line");
        assert!(
            event_line.contains(" INFO ") && event_line.contains("pid="),
            "logger physical format must be kept: {event_line}"
        );
        let event_at = text.find("startup.timing ").unwrap();
        let sentinel_at = text.find("startup.timing.sentinel").unwrap();
        assert!(
            event_at < sentinel_at,
            "the event must be in the log before a line written after ready"
        );

        // No paths/tokens/content: the payload is fixed phase names + numbers.
        let data_dir_text = dir.path().to_string_lossy().into_owned();
        for forbidden in ["dataDir", "token=", "Bearer", &data_dir_text, "正文"] {
            assert!(
                !payload.contains(forbidden),
                "startup.timing must not contain {forbidden:?}: {payload}"
            );
        }
        assert!(
            !text.contains(&data_dir_text),
            "the log line must not contain the data directory path"
        );
    }

    #[test]
    fn startup_timing_is_not_emitted_for_degraded_startup() {
        let dir = tempdir().unwrap();
        let (log_path, logger) = timing_logger(&dir);
        let mut timing = StartupTiming::start();
        timing.mark("resolve");
        assert!(
            emit_startup_timing(&mut timing, &logger, true).is_none(),
            "degraded startup must not produce the success timing event"
        );
        assert_eq!(
            timing.phases.len(),
            1,
            "degraded path must not add the ready boundary"
        );
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            !text.contains("startup.timing"),
            "degraded startup must not write startup.timing: {text}"
        );
    }
}
