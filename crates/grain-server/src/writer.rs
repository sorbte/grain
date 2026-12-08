//! Single writer thread and the maintenance gate (`docs/architecture.md`
//! §4.3/§6.x/§10.4).
//!
//! Every business mutation queues a [`WriteOp`] on an mpsc channel; one
//! dedicated OS thread executes them in order, so SQLite/Tantivy work never
//! runs on a tokio worker. Reads bypass this queue and run on the blocking pool
//! (see [`run_blocking`]) so they keep working while maintenance is active.
//!
//! Gate semantics:
//! - daemon startup recovery / shutdown raise the daemon-level gate directly;
//! - `index rebuild` is submitted as a [`WriteJob::Maintenance`] job which holds
//!   the gate for its whole execution;
//! - business writes submitted or dequeued while the gate is up fail fast with
//!   `E_BUSY` instead of queueing behind a long rebuild.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use grain_core::backup::BackupSnapshot;
use grain_core::engine::Engine;
use grain_core::error::{GrainError, Result};
use grain_core::types::{RenameInput, StoreInput, UpdateInput};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::logging::Logger;

/// Business write operations accepted by the writer thread.
pub(crate) enum WriteOp {
    Store(StoreInput),
    Update(UpdateInput),
    Rename(RenameInput),
    Delete(String),
    SettingsSet {
        key: String,
        value: Value,
    },
    DriftRestore {
        ts: String,
        path: String,
    },
    DriftPurge(Option<u64>),
    TrashRestore(String),
    TrashPurge(Option<u64>),
    Rebuild {
        accept_external: bool,
    },
    DoctorFix {
        deep: bool,
        perf: bool,
        fix_acl: bool,
    },
    VaultInit {
        password: String,
        keyfile: Option<std::path::PathBuf>,
    },
    VaultUnlock {
        credential: grain_core::vault::UnlockCredential,
    },
    VaultLock,
    VaultPasswd {
        new_password: String,
    },
    VaultAgentCreate {
        label: String,
    },
    VaultAgentRevoke {
        label: String,
    },
    /// `vault.set` / `secret set`: whole-entry replacement (secrets domain).
    /// The credential is human-session for CLI/IPC and agent-key for HTTP MCP;
    /// this operation must never write a read audit.
    SecretSet {
        title: String,
        fields: Vec<grain_core::vault::crypto::SecretField>,
        credential: grain_core::vault::Credential,
    },
    /// `vault.delete` / `secret delete`: move an entry to the trash.
    SecretDelete {
        title: String,
        credential: grain_core::vault::Credential,
    },
    /// `sync init --remote <url>`: make the data directory the main repository.
    SyncInit {
        remote: Option<String>,
    },
    /// `sync config`: write any subset of the `sync.*` settings.
    SyncConfig {
        params: grain_core::sync::SyncConfigParams,
    },
    /// `sync fetch`: refresh `origin/<branch>` before the periodic pull
    /// (`commit → fetch → pull --rebase --autostash → push`).
    SyncFetch,
    /// `sync pull`: long task; persists the window and recomputes the authority.
    SyncPull,
    /// `sync push`: never force; a rejected non-fast-forward is `E_CONFLICT`.
    SyncPush,
    /// `sync trust-host`: display the fingerprint / write `known_hosts` with
    /// confirmation.
    SyncTrust {
        params: grain_core::sync::SyncTrustParams,
    },
    /// Quiet local commit (scheduler debounce; never pushes).
    SyncCommit,
    /// `backup.import` (merge/replace/resume; `p2-backup-restore` task 9.1).
    /// Long task: holds the write lock + maintenance gate for the whole import.
    BackupImport {
        request: grain_core::backup::ImportRequest,
    },
}

/// Notifier fired after a successful write to a tracked path so the daemon's
/// sync scheduler can debounce the quiet local commit (`§6.7`).
pub(crate) type WriteNotifier = tokio::sync::mpsc::UnboundedSender<()>;

impl WriteOp {
    fn name(&self) -> &'static str {
        match self {
            WriteOp::Store(_) => "notes.store",
            WriteOp::Update(_) => "notes.update",
            WriteOp::Rename(_) => "notes.rename",
            WriteOp::Delete(_) => "notes.delete",
            WriteOp::SettingsSet { .. } => "settings.set",
            WriteOp::DriftRestore { .. } => "drift.restore",
            WriteOp::DriftPurge(_) => "drift.purge",
            WriteOp::TrashRestore(_) => "trash.restore",
            WriteOp::TrashPurge(_) => "trash.purge",
            WriteOp::Rebuild { .. } => "index.rebuild",
            WriteOp::DoctorFix { .. } => "doctor.check",
            WriteOp::VaultInit { .. } => "vault.create",
            WriteOp::VaultUnlock { .. } => "vault.unlock",
            WriteOp::VaultLock => "vault.lock",
            WriteOp::VaultPasswd { .. } => "vault.passwd",
            WriteOp::VaultAgentCreate { .. } => "vault.agent.create",
            WriteOp::VaultAgentRevoke { .. } => "vault.agent.revoke",
            WriteOp::SecretSet { .. } => "vault.set",
            WriteOp::SecretDelete { .. } => "vault.delete",
            WriteOp::SyncInit { .. } => "sync.init",
            WriteOp::SyncConfig { .. } => "sync.config",
            WriteOp::SyncFetch => "sync.fetch",
            WriteOp::SyncPull => "sync.pull",
            WriteOp::SyncPush => "sync.push",
            WriteOp::SyncTrust { .. } => "sync.trust",
            WriteOp::SyncCommit => "sync.commit",
            WriteOp::BackupImport { .. } => "backup.import",
        }
    }

    fn holds_maintenance(&self) -> bool {
        // Long/serialized sync operations hold the gate exactly like rebuild: the
        // pull window owns the working tree while it runs (§6.7/§6.13.1).
        matches!(
            self,
            WriteOp::Rebuild { .. }
                | WriteOp::SyncInit { .. }
                | WriteOp::SyncConfig { .. }
                | WriteOp::SyncFetch
                | WriteOp::SyncPull
                | WriteOp::SyncPush
                | WriteOp::SyncTrust { .. }
                | WriteOp::SyncCommit
                // `§6.8`: import holds the write lock + maintenance gate for the
                // whole write/rebuild (merge does not block reads).
                | WriteOp::BackupImport { .. }
        )
    }

    /// Writes that touch `notes/`/`secrets/` and therefore feed the quiet commit.
    fn notifies_sync_scheduler(&self) -> bool {
        matches!(
            self,
            WriteOp::Store(_)
                | WriteOp::Update(_)
                | WriteOp::Rename(_)
                | WriteOp::Delete(_)
                | WriteOp::SecretSet { .. }
                | WriteOp::SecretDelete { .. }
                | WriteOp::TrashRestore(_)
                | WriteOp::DriftRestore { .. }
        )
    }
}

pub(crate) enum WriteJob {
    Op {
        op: WriteOp,
        reply: oneshot::Sender<Result<Value>>,
    },
    Maintenance {
        op: WriteOp,
        reply: oneshot::Sender<Result<Value>>,
    },
    /// `backup.export` phase 1 (`§6.8`/`§7.4`): take the authoritative snapshot
    /// on the writer thread so no business write can interleave, then hand it
    /// back to the caller. The streaming phase runs on the blocking pool with
    /// the write lock released, so business reads/writes are only blocked for
    /// the milliseconds this job takes.
    BackupSnapshot {
        reply: oneshot::Sender<Result<BackupSnapshot>>,
    },
    Barrier(std::sync::mpsc::Sender<()>),
    Shutdown(std::sync::mpsc::Sender<()>),
    #[cfg(test)]
    Probe {
        id: u32,
        delay_ms: u64,
        log: Arc<parking_lot::Mutex<Vec<u32>>>,
        in_flight: Arc<AtomicBool>,
        overlaps: Arc<std::sync::atomic::AtomicUsize>,
        reply: oneshot::Sender<Result<Value>>,
    },
}

/// Cloneable handle used by IPC/HTTP handlers to submit writes.
#[derive(Clone)]
pub(crate) struct WriterClient {
    tx: mpsc::Sender<WriteJob>,
    maintenance: Arc<AtomicBool>,
    rejecting: Arc<AtomicBool>,
}

impl WriterClient {
    /// Submit a business write; `E_BUSY` while maintenance is active or during
    /// shutdown.
    pub async fn submit(&self, op: WriteOp) -> Result<Value> {
        self.ensure_accepting()?;
        let (reply, receiver) = oneshot::channel();
        self.tx
            .send(WriteJob::Op { op, reply })
            .await
            .map_err(|_| writer_stopped())?;
        receiver.await.map_err(|_| writer_stopped())?
    }

    /// Submit a maintenance write (long task) that holds the gate while running.
    pub async fn submit_maintenance(&self, op: WriteOp) -> Result<Value> {
        if self.rejecting.load(Ordering::SeqCst) {
            return Err(writer_stopped());
        }
        let (reply, receiver) = oneshot::channel();
        self.tx
            .send(WriteJob::Maintenance { op, reply })
            .await
            .map_err(|_| writer_stopped())?;
        receiver.await.map_err(|_| writer_stopped())?
    }

    /// Run the `backup.export` snapshot phase on the writer thread (`§6.8`).
    ///
    /// The job is only queued (not executed) here; it fails with `E_BUSY` when
    /// the daemon gate or the engine maintenance gate is held (index rebuild,
    /// restore, sync window, startup recovery), matching the local-daemon spec:
    /// `E_BUSY` only when the snapshot itself cannot be taken. The long
    /// streaming phase is NOT submitted here — see [`crate::ipc`].
    pub async fn backup_snapshot(&self) -> Result<BackupSnapshot> {
        if self.rejecting.load(Ordering::SeqCst) {
            return Err(writer_stopped());
        }
        let (reply, receiver) = oneshot::channel();
        self.tx
            .send(WriteJob::BackupSnapshot { reply })
            .await
            .map_err(|_| writer_stopped())?;
        receiver.await.map_err(|_| writer_stopped())?
    }

    /// `true` while a maintenance job holds the writer gate (or startup recovery
    /// raised it). Callers that must fail fast instead of queueing behind a long
    /// job (e.g. the export snapshot) check this before submitting.
    pub fn maintenance_gate_active(&self) -> bool {
        self.maintenance.load(Ordering::SeqCst)
    }

    fn ensure_accepting(&self) -> Result<()> {
        if self.rejecting.load(Ordering::SeqCst) {
            return Err(writer_stopped());
        }
        if self.maintenance.load(Ordering::SeqCst) {
            return Err(busy_error());
        }
        Ok(())
    }

    /// Raise/lower the daemon-level gate (startup recovery, shutdown, tests).
    pub fn begin_maintenance(&self) {
        self.maintenance.store(true, Ordering::SeqCst);
    }

    pub fn end_maintenance(&self) {
        self.maintenance.store(false, Ordering::SeqCst);
    }

    #[cfg(test)]
    async fn submit_probe(
        &self,
        id: u32,
        delay_ms: u64,
        log: Arc<parking_lot::Mutex<Vec<u32>>>,
        in_flight: Arc<AtomicBool>,
        overlaps: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Result<Value> {
        self.ensure_accepting()?;
        let (reply, receiver) = oneshot::channel();
        self.tx
            .send(WriteJob::Probe {
                id,
                delay_ms,
                log,
                in_flight,
                overlaps,
                reply,
            })
            .await
            .map_err(|_| writer_stopped())?;
        receiver.await.map_err(|_| writer_stopped())?
    }
}

/// Writer thread owner: keeps the join handle and exposes the cloneable client.
pub(crate) struct WriterHandle {
    client: WriterClient,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WriterHandle {
    /// Spawn the dedicated writer thread bound to `engine`.
    pub(crate) fn spawn(
        engine: Arc<Engine>,
        logger: Option<Arc<Logger>>,
        notifier: Option<WriteNotifier>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(64);
        let maintenance = Arc::new(AtomicBool::new(false));
        let rejecting = Arc::new(AtomicBool::new(false));
        let thread_maintenance = maintenance.clone();
        let thread_rejecting = rejecting.clone();
        let join = std::thread::Builder::new()
            .name("grain-writer".to_string())
            .spawn(move || {
                writer_loop(
                    Some(engine),
                    logger,
                    thread_maintenance,
                    thread_rejecting,
                    notifier,
                    rx,
                )
            })
            .map_err(|error| {
                GrainError::io_reason("writer_spawn", format!("启动 writer 线程失败: {error}"))
            })?;
        Ok(Self {
            client: WriterClient {
                tx,
                maintenance,
                rejecting,
            },
            join: Some(join),
        })
    }

    /// Test-only writer with no Engine bound; probe jobs only.
    #[cfg(test)]
    pub(crate) fn spawn_probe() -> Self {
        let (tx, rx) = mpsc::channel(64);
        let maintenance = Arc::new(AtomicBool::new(false));
        let rejecting = Arc::new(AtomicBool::new(false));
        let thread_maintenance = maintenance.clone();
        let thread_rejecting = rejecting.clone();
        let join = std::thread::Builder::new()
            .name("grain-writer-test".to_string())
            .spawn(move || writer_loop(None, None, thread_maintenance, thread_rejecting, None, rx))
            .expect("spawn probe writer");
        Self {
            client: WriterClient {
                tx,
                maintenance,
                rejecting,
            },
            join: Some(join),
        }
    }

    pub(crate) fn client(&self) -> WriterClient {
        self.client.clone()
    }

    pub(crate) fn begin_maintenance(&self) {
        self.client.begin_maintenance();
    }

    pub(crate) fn end_maintenance(&self) {
        self.client.end_maintenance();
    }

    /// Drain and stop within `budget`: queued writes still execute in order, then
    /// the thread exits. Returns `false` when the budget was exhausted.
    pub(crate) fn shutdown(mut self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        self.client.rejecting.store(true, Ordering::SeqCst);
        // Let already-queued business writes drain (§4.3 step 2).
        self.client.maintenance.store(false, Ordering::SeqCst);

        let (barrier_tx, barrier_rx) = std::sync::mpsc::channel();
        if try_send_before(&self.client.tx, WriteJob::Barrier(barrier_tx), deadline) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = barrier_rx.recv_timeout(remaining);
        }
        let (shutdown_tx, _shutdown_rx) = std::sync::mpsc::channel();
        let _ = try_send_before(&self.client.tx, WriteJob::Shutdown(shutdown_tx), deadline);
        let Some(join) = self.join.take() else {
            return true;
        };
        while !join.is_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = join.join();
        true
    }
}

fn try_send_before(tx: &mpsc::Sender<WriteJob>, mut job: WriteJob, deadline: Instant) -> bool {
    loop {
        match tx.try_send(job) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Full(returned)) => {
                if Instant::now() >= deadline {
                    return false;
                }
                job = returned;
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
}

fn writer_loop(
    engine: Option<Arc<Engine>>,
    logger: Option<Arc<Logger>>,
    maintenance: Arc<AtomicBool>,
    _rejecting: Arc<AtomicBool>,
    notifier: Option<WriteNotifier>,
    mut rx: mpsc::Receiver<WriteJob>,
) {
    while let Some(job) = rx.blocking_recv() {
        match job {
            WriteJob::Op { op, reply } => {
                let blocked = maintenance.load(Ordering::SeqCst)
                    || engine
                        .as_ref()
                        .map(|engine| engine.maintenance_active() || engine.sync_window_stuck())
                        .unwrap_or(false);
                let notify = op.notifies_sync_scheduler();
                let result = if blocked {
                    Err(busy_error())
                } else {
                    execute(engine.as_ref(), &logger, op)
                };
                notify_if_tracked(&notifier, notify, &result);
                let _ = reply.send(result);
            }
            WriteJob::Maintenance { op, reply } => {
                let holds = op.holds_maintenance();
                let notify = op.notifies_sync_scheduler();
                let previous = maintenance.load(Ordering::SeqCst);
                // §10.3: business maintenance writes (index rebuild) are frozen
                // while a sync window is stuck; sync/doctor operations still run so
                // the repair path stays available.
                let frozen = matches!(op, WriteOp::Rebuild { .. })
                    && engine
                        .as_ref()
                        .map(|engine| engine.sync_window_stuck())
                        .unwrap_or(false);
                let result = if frozen {
                    Err(busy_error())
                } else {
                    if holds {
                        maintenance.store(true, Ordering::SeqCst);
                    }
                    let result = execute(engine.as_ref(), &logger, op);
                    if holds {
                        maintenance.store(previous, Ordering::SeqCst);
                    }
                    result
                };
                notify_if_tracked(&notifier, notify, &result);
                let _ = reply.send(result);
            }
            WriteJob::BackupSnapshot { reply } => {
                // Fail fast when a maintenance operation owns the writer: the
                // snapshot must not silently wait for a long rebuild/import and
                // then succeed after the gate is gone (local-daemon spec).
                let blocked = maintenance.load(Ordering::SeqCst)
                    || engine
                        .as_ref()
                        .map(|engine| engine.maintenance_active() || engine.sync_window_stuck())
                        .unwrap_or(false);
                let started = Instant::now();
                let result = if blocked {
                    Err(busy_error())
                } else {
                    match engine.as_ref() {
                        Some(engine) => engine.backup_snapshot(),
                        None => Err(writer_no_engine()),
                    }
                };
                if let Some(logger) = &logger {
                    let elapsed = started.elapsed().as_millis();
                    match &result {
                        Ok(snapshot) => logger.info(format!(
                            "write backup.snapshot 完成 {elapsed}ms entries={} skipped={}",
                            snapshot.counts().files,
                            snapshot.skipped()
                        )),
                        Err(error) => logger.error(format!(
                            "write backup.snapshot 失败 code={} reason={} {elapsed}ms",
                            error.code.as_str(),
                            error.reason().unwrap_or("-")
                        )),
                    }
                }
                let _ = reply.send(result);
            }
            WriteJob::Barrier(ack) => {
                let _ = ack.send(());
            }
            WriteJob::Shutdown(ack) => {
                let _ = ack.send(());
                break;
            }
            #[cfg(test)]
            WriteJob::Probe {
                id,
                delay_ms,
                log,
                in_flight,
                overlaps,
                reply,
            } => {
                let blocked = maintenance.load(Ordering::SeqCst);
                if blocked {
                    let _ = reply.send(Err(busy_error()));
                    continue;
                }
                if in_flight.swap(true, Ordering::SeqCst) {
                    overlaps.fetch_add(1, Ordering::SeqCst);
                }
                log.lock().push(id);
                if delay_ms > 0 {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
                in_flight.store(false, Ordering::SeqCst);
                let _ = reply.send(Ok(json!({ "id": id })));
            }
        }
    }
}

fn execute(
    engine: Option<&Arc<Engine>>,
    logger: &Option<Arc<Logger>>,
    op: WriteOp,
) -> Result<Value> {
    let Some(engine) = engine else {
        return Err(GrainError::io_reason(
            "writer_no_engine",
            "writer 未绑定 Engine（仅在测试中出现）",
        ));
    };
    let name = op.name();
    let started = Instant::now();
    let result = execute_inner(engine, op);
    if let Some(logger) = logger {
        let elapsed = started.elapsed().as_millis();
        match &result {
            Ok(_) => logger.info(format!("write {name} 完成 {elapsed}ms")),
            Err(error) => logger.error(format!(
                "write {name} 失败 code={} reason={} {elapsed}ms detail={}",
                error.code.as_str(),
                error.reason().unwrap_or("-"),
                {
                    let mut detail = error.message.replace('\n', " ");
                    detail.truncate(
                        detail
                            .char_indices()
                            .map(|(i, _)| i)
                            .nth(240)
                            .unwrap_or(detail.len()),
                    );
                    detail
                }
            )),
        }
    }
    result
}

fn execute_inner(engine: &Engine, op: WriteOp) -> Result<Value> {
    match op {
        WriteOp::Store(input) => to_value(engine.store_note(input)?),
        WriteOp::Update(input) => to_value(engine.update_note(input)?),
        WriteOp::Rename(input) => to_value(engine.rename_note(input)?),
        WriteOp::Delete(path) => to_value(engine.delete_note(&path)?),
        WriteOp::SettingsSet { key, value } => engine.settings_set(&key, value),
        WriteOp::SyncInit { remote } => to_value(engine.sync_init(remote.as_deref())?),
        WriteOp::SyncConfig { params } => engine.sync_config(&params),
        WriteOp::SyncFetch => to_value(engine.sync_fetch()?),
        WriteOp::SyncPull => to_value(engine.sync_pull()?),
        WriteOp::SyncPush => to_value(engine.sync_push()?),
        WriteOp::SyncTrust { params } => to_value(engine.sync_trust_host(&params)?),
        WriteOp::SyncCommit => to_value(engine.sync_commit_quiet()?),
        WriteOp::DriftRestore { ts, path } => {
            engine.drift_restore(&ts, &path)?;
            Ok(json!({ "ok": true }))
        }
        WriteOp::DriftPurge(older_than_days) => to_value(engine.drift_purge(older_than_days)?),
        WriteOp::TrashRestore(id) => {
            engine.restore_trash(&id)?;
            Ok(json!({ "ok": true }))
        }
        WriteOp::TrashPurge(older_than_days) => to_value(engine.trash_purge(older_than_days)?),
        WriteOp::Rebuild { accept_external } => to_value(engine.rebuild_index(accept_external)?),
        WriteOp::DoctorFix {
            deep,
            perf,
            fix_acl,
        } => to_value(engine.doctor_check(deep, perf, fix_acl)?),
        WriteOp::VaultInit { password, keyfile } => {
            to_value(engine.vault().init(&password, keyfile.as_deref())?)
        }
        WriteOp::VaultUnlock { credential } => to_value(engine.vault().unlock(&credential)?),
        WriteOp::VaultLock => to_value(engine.vault().lock()?),
        WriteOp::VaultPasswd { new_password } => {
            engine.vault().passwd(&new_password)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        WriteOp::VaultAgentCreate { label } => to_value(engine.vault().agent_create(&label)?),
        WriteOp::VaultAgentRevoke { label } => to_value(engine.vault().agent_revoke(&label)?),
        WriteOp::SecretSet {
            title,
            fields,
            credential,
        } => to_value(engine.secret_set(&credential, &title, fields)?),
        WriteOp::SecretDelete { title, credential } => {
            to_value(engine.secret_delete(&credential, &title)?)
        }
        WriteOp::BackupImport { request } => {
            // The IPC handler sets `Engine::set_import_active` before queueing
            // this job and clears it after the reply, so `index.rebuild` /
            // `doctor.check` / concurrent imports fail fast with `E_BUSY`
            // instead of queueing behind the import (task 9.2). The engine-wide
            // maintenance flag is raised for the executing window too: the
            // watcher (verify C1) must never classify the import's tree swap as
            // external drift and `drift.restore` old bytes over the new tree.
            engine.set_maintenance(true);
            let result = engine.import_backup(&request);
            engine.set_maintenance(false);
            to_value(result?)
        }
    }
}

fn to_value<T: Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| {
        GrainError::io_reason("writer_encode", format!("序列化写结果失败: {error}"))
    })
}

fn notify_if_tracked(notifier: &Option<WriteNotifier>, tracked: bool, result: &Result<Value>) {
    if !tracked || result.is_err() {
        return;
    }
    if let Some(notifier) = notifier {
        // Receiver gone means the scheduler is not running (sync disabled or
        // shutdown): dropping the notification is correct.
        let _ = notifier.send(());
    }
}

pub(crate) fn busy_error() -> GrainError {
    GrainError::busy("daemon 维护中或正在退出，写操作暂不可用；请稍后重试")
        .with_reason(grain_core::backup::MAINTENANCE_REASON)
}

pub(crate) fn writer_stopped() -> GrainError {
    GrainError::busy("daemon 正在停止，写操作未执行").with_reason("shutting_down")
}

/// Test-only: the `spawn_probe` writer has no Engine. A running daemon always
/// binds one, so this reason can never surface through IPC and is **not** part of
/// the production error/reason contract.
fn writer_no_engine() -> GrainError {
    GrainError::io_reason("writer_no_engine", "writer 未绑定 Engine（仅在测试中出现）")
}

/// Run a synchronous Engine read on the blocking pool (never on an async worker).
pub(crate) async fn run_blocking<T, F>(engine: Arc<Engine>, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(move || operation(&engine)).await {
        Ok(result) => result,
        Err(error) => Err(GrainError::io_reason(
            "blocking_task",
            format!("阻塞任务执行失败: {error}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn data() -> (
        Arc<parking_lot::Mutex<Vec<u32>>>,
        Arc<AtomicBool>,
        Arc<AtomicUsize>,
    ) {
        (
            Arc::new(parking_lot::Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        )
    }

    #[test]
    fn writer_serializes_probe_jobs_without_overlap() {
        let writer = WriterHandle::spawn_probe();
        let (log, in_flight, overlaps) = data();
        let runtime = runtime();
        runtime.block_on(async {
            let mut handles = Vec::new();
            for id in 0..16u32 {
                let client = writer.client();
                let log = log.clone();
                let in_flight = in_flight.clone();
                let overlaps = overlaps.clone();
                handles.push(tokio::spawn(async move {
                    client.submit_probe(id, 1, log, in_flight, overlaps).await
                }));
            }
            for handle in handles {
                assert!(handle.await.unwrap().is_ok());
            }
        });
        assert_eq!(overlaps.load(Ordering::SeqCst), 0, "writer jobs overlapped");
        assert_eq!(*log.lock(), (0..16u32).collect::<Vec<_>>());
        assert!(writer.shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn maintenance_gate_rejects_business_writes() {
        let writer = WriterHandle::spawn_probe();
        let client = writer.client();
        client.begin_maintenance();
        let runtime = runtime();
        let (log, in_flight, overlaps) = data();
        let error = runtime
            .block_on(client.submit_probe(0, 0, log, in_flight, overlaps))
            .unwrap_err();
        assert_eq!(error.code, grain_core::ErrorCode::Busy);
        assert_eq!(error.reason(), Some("maintenance"));
        client.end_maintenance();
        let (log, in_flight, overlaps) = data();
        assert!(runtime
            .block_on(client.submit_probe(0, 0, log, in_flight, overlaps))
            .is_ok());
        assert!(writer.shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn backup_snapshot_is_busy_while_maintenance_gate_is_held() {
        // `§6.8`/local-daemon spec: the snapshot phase must fail fast with
        // `E_BUSY` while a maintenance operation owns the writer instead of
        // queueing behind it (and then succeeding after the gate is released).
        let writer = WriterHandle::spawn_probe();
        let client = writer.client();
        client.begin_maintenance();
        assert!(client.maintenance_gate_active());
        let runtime = runtime();
        let error = runtime.block_on(client.backup_snapshot()).unwrap_err();
        assert_eq!(error.code, grain_core::ErrorCode::Busy);
        assert_eq!(error.reason(), Some("maintenance"));
        client.end_maintenance();
        assert!(!client.maintenance_gate_active());

        // Without an engine bound (probe writer) the job reaches the writer
        // thread and fails as an internal error instead of hanging.
        let error = runtime.block_on(client.backup_snapshot()).unwrap_err();
        assert_eq!(error.code, grain_core::ErrorCode::Io);
        assert_eq!(error.reason(), Some("writer_no_engine"));

        assert!(writer.shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn shutdown_drains_queued_probe_jobs() {
        let writer = WriterHandle::spawn_probe();
        let client = writer.client();
        let (log, in_flight, overlaps) = data();
        let mut threads = Vec::new();
        for id in 0..4u32 {
            let client = client.clone();
            let log = log.clone();
            let in_flight = in_flight.clone();
            let overlaps = overlaps.clone();
            threads.push(std::thread::spawn(move || {
                let runtime = runtime();
                runtime
                    .block_on(client.submit_probe(id, 20, log, in_flight, overlaps))
                    .map(|_| ())
            }));
        }
        // Let the jobs enter the queue, then shut down while they run.
        std::thread::sleep(Duration::from_millis(5));
        assert!(writer.shutdown(Duration::from_secs(5)));
        for thread in threads {
            assert!(thread.join().unwrap().is_ok());
        }
        let mut ids = log.lock().clone();
        ids.sort_unstable();
        assert_eq!(ids, vec![0, 1, 2, 3]);
    }
}
