//! Daemon-owned sync scheduler (`docs/architecture.md` §6.7, design D5,
//! `local-daemon` spec).
//!
//! Responsibilities:
//! - one asynchronous `pullOnStart` attempt that never delays `ready`;
//! - a debounced quiet local commit after tracked writes (`sync.quietSeconds`,
//!   fixed message, never pushes);
//! - the periodic `sync.auto` sequence "commit → fetch → pull → push";
//! - single-flight: scheduled runs and manual CLI/IPC runs share one
//!   `sync_gate`; a scheduled run that finds it busy skips instead of queueing;
//! - clean shutdown: stop scheduling, wait for the in-flight operation within the
//!   documented budget and leave no window that needs manual repair.
//!
//! Every operation is submitted through the single writer
//! (`submit_maintenance`), so it is serialized with rebuild/import and holds the
//! write lock + maintenance gate exactly like those long tasks.

use std::sync::Arc;
use std::time::Duration;

use grain_core::config::Settings;
use grain_core::engine::Engine;
use grain_core::layout::now_rfc3339;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::logging::Logger;
use crate::writer::{WriteNotifier, WriteOp, WriterClient};

/// Shutdown waits at most this long for an in-flight scheduled operation.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);

/// Create the writer→scheduler notification channel.
pub(crate) fn notifier_channel() -> (WriteNotifier, mpsc::UnboundedReceiver<()>) {
    mpsc::unbounded_channel()
}

/// Handle keeping the scheduler task alive and stopping it cleanly.
pub(crate) struct SyncScheduler {
    join: Option<JoinHandle<()>>,
}

impl SyncScheduler {
    /// Start the scheduler task. A `none` backend starts the (inert) task but
    /// never spawns git; `sync init`/`sync config --backend git` takes effect at
    /// the next tick/quiet notification without a daemon restart.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        runtime: &tokio::runtime::Handle,
        engine: Arc<Engine>,
        writer: WriterClient,
        gate: Arc<tokio::sync::Mutex<()>>,
        settings: Settings,
        writes: mpsc::UnboundedReceiver<()>,
        shutdown: watch::Receiver<bool>,
        logger: Arc<Logger>,
    ) -> Self {
        if settings.sync_backend() != "git" {
            logger.info("同步未启用（sync.backend=none）：调度器处于惰性状态，不 spawn git");
        }
        // The daemon calls this outside an async context: spawn on its runtime
        // handle explicitly (a bare `tokio::spawn` would panic).
        let join = runtime.spawn(run(
            engine, writer, gate, settings, writes, shutdown, logger,
        ));
        Self { join: Some(join) }
    }

    /// Stop scheduling new work and wait for an in-flight operation.
    pub(crate) async fn stop(mut self, budget: Duration) {
        if let Some(join) = self.join.take() {
            match tokio::time::timeout(budget.max(Duration::from_secs(1)), join).await {
                Ok(_) => {}
                Err(_) => {
                    // The task keeps finishing its writer job in the background;
                    // the writer drain budget covers the actual operation.
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    engine: Arc<Engine>,
    writer: WriterClient,
    gate: Arc<tokio::sync::Mutex<()>>,
    settings: Settings,
    mut writes: mpsc::UnboundedReceiver<()>,
    mut shutdown: watch::Receiver<bool>,
    logger: Arc<Logger>,
) {
    logger.info("同步调度器已启动");
    engine.sync_runtime().set_scheduler_running(true);
    let mut startup: Option<JoinHandle<()>> = None;
    if settings.sync_backend() == "git" && settings.sync_pull_on_start() {
        // Asynchronous: `/health.ready` has already been published by the daemon
        // before the scheduler starts, so a slow remote never delays readiness.
        let task_engine = engine.clone();
        let task_writer = writer.clone();
        let task_gate = gate.clone();
        let task_logger = logger.clone();
        startup = Some(tokio::spawn(async move {
            let _ = run_one(
                &task_engine,
                &task_writer,
                &task_gate,
                &task_logger,
                "pullOnStart",
                WriteOp::SyncPull,
            )
            .await;
        }));
    }
    let mut next_periodic =
        tokio::time::Instant::now() + interval_duration(&current_settings(&engine, &settings));

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = async {
                if let Some(handle) = startup.as_mut() {
                    let _ = handle.await;
                }
            }, if startup.is_some() => {
                startup = None;
            }
            _ = tokio::time::sleep_until(next_periodic) => {
                let settings = current_settings(&engine, &settings);
                if settings.sync_backend() == "git" && settings.sync_auto() {
                    run_periodic(&engine, &writer, &gate, &logger).await;
                }
                next_periodic =
                    tokio::time::Instant::now() + interval_duration(&current_settings(&engine, &settings));
            }
            event = writes.recv() => {
                if event.is_none() {
                    break;
                }
                // Debounce: keep swallowing notifications until the quiet window
                // elapses, then create exactly one local commit (§6.7).
                let settings = current_settings(&engine, &settings);
                if settings.sync_backend() != "git" {
                    continue;
                }
                let quiet = Duration::from_secs(settings.sync_quiet_seconds().clamp(1, 3600));
                let deadline = tokio::time::Instant::now() + quiet;
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remaining, writes.recv()).await {
                        Ok(Some(())) => continue,
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                let _ = run_one(
                    &engine,
                    &writer,
                    &gate,
                    &logger,
                    "quietCommit",
                    WriteOp::SyncCommit,
                )
                .await;
            }
        }
    }
    if let Some(handle) = startup.take() {
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, handle).await;
    }
    engine.sync_runtime().set_scheduler_running(false);
    logger.info("同步调度器已停止");
}

/// `sync.intervalMinutes` as a duration (1–10080 minutes).
fn interval_duration(settings: &Settings) -> Duration {
    Duration::from_secs(settings.sync_interval_minutes().clamp(1, 10_080) * 60)
}

/// The persisted settings file is the live source (`sync config` takes effect
/// without a restart); fall back to the startup snapshot.
fn current_settings(engine: &Engine, fallback: &Settings) -> Settings {
    let path = engine.data_dir().settings_path();
    if path.is_file() {
        Settings::load(&path).unwrap_or_else(|_| fallback.clone())
    } else {
        fallback.clone()
    }
}

/// Periodic sequence: collect pending commits → fetch → pull --rebase --autostash
/// → push, as one non-overlapping operation (§6.7).
async fn run_periodic(
    engine: &Engine,
    writer: &WriterClient,
    gate: &tokio::sync::Mutex<()>,
    logger: &Logger,
) {
    let Ok(_guard) = gate.try_lock() else {
        log_skipped(engine, logger, "periodic", "busy");
        return;
    };
    engine.sync_runtime().set_scheduler_running(true);
    for op in [
        WriteOp::SyncCommit,
        WriteOp::SyncFetch,
        WriteOp::SyncPull,
        WriteOp::SyncPush,
    ] {
        let name = match op {
            WriteOp::SyncCommit => "commit",
            WriteOp::SyncFetch => "fetch",
            WriteOp::SyncPull => "pull",
            WriteOp::SyncPush => "push",
            _ => "sync",
        };
        match writer.submit_maintenance(op).await {
            Ok(_) => logger.info(format!("sync.periodic.{name} 完成")),
            Err(error) => {
                logger.warn(format!(
                    "sync.periodic.{name} 失败 code={} reason={}",
                    error.code.as_str(),
                    error.reason().unwrap_or("-")
                ));
                // A conflict/timeout stops the sequence; the next interval retries.
                break;
            }
        }
    }
    engine.sync_runtime().set_scheduler_running(false);
}

/// Run one scheduled operation under the shared single-flight gate. A busy gate
/// means a manual/scheduled operation is in progress: skip, never queue (§6.7).
async fn run_one(
    engine: &Engine,
    writer: &WriterClient,
    gate: &tokio::sync::Mutex<()>,
    logger: &Logger,
    label: &str,
    op: WriteOp,
) -> Option<grain_core::error::Result<serde_json::Value>> {
    let Ok(_guard) = gate.try_lock() else {
        log_skipped(engine, logger, label, "busy");
        return None;
    };
    engine.sync_runtime().set_scheduler_running(true);
    let result = writer.submit_maintenance(op).await;
    engine.sync_runtime().set_scheduler_running(false);
    match &result {
        Ok(_) => logger.info(format!("sync.{label} 完成")),
        Err(error) => logger.warn(format!(
            "sync.{label} 失败 code={} reason={}",
            error.code.as_str(),
            error.reason().unwrap_or("-")
        )),
    }
    Some(result)
}

fn log_skipped(engine: &Engine, logger: &Logger, label: &str, reason: &str) {
    logger.info(format!("sync.{label} 跳过（{reason}）"));
    engine
        .sync_runtime()
        .set_scheduler_last_run(Some(now_rfc3339()), Some("skipped".to_string()));
}
