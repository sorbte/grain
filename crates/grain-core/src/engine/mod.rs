//! Synchronous engine façade (`grain-core::Engine`).
//!
//! The daemon owns one `Engine` behind `Arc`; the writer thread serializes every
//! mutation, while read methods are safe to call concurrently. Blocking SQLite/
//! Tantivy work is therefore always executed off the async runtime by the
//! caller (`spawn_blocking`) or on the dedicated writer thread.
//!
//! Method groups:
//! - `engine/write.rs`: `kb_store`/`kb_update`/`kb_rename`/`kb_delete`/trash restore
//! - `engine/read.rs`: get/list/search/index status/trash list/disk usage
//! - `engine/maintenance.rs`: rebuild/recovery/doctor/drift/purge/reconcile

mod audit;
mod maintenance;
mod read;
mod rebuild;
mod secrets;
mod write;

pub(crate) use write::AuthoritativeWrite;

use std::sync::Arc;

use parking_lot::Mutex;

use crate::audit::{AuditFailure, AuditLog, AuditRepairReport};
use crate::authority::Authority;
use crate::config::Settings;
use crate::constants::{PROTOCOL_VERSION, VERSION};
use crate::error::Result;
use crate::index::IndexManager;
use crate::layout::DataDir;
use crate::objects::{ObjectStore, PinSet};
use crate::platform;
use crate::types::{Health, HealthState, RuntimeInfo};
use crate::vault::VaultManager;

/// Internal daemon-facing state that is not persisted.
#[derive(Debug)]
pub(crate) struct EngineState {
    pub lifecycle: HealthState,
    pub index_ready: bool,
    pub maintenance: bool,
    /// `true` while a `backup.import` request owns the writer (`§6.8`, task 9.2):
    /// other maintenance-queue write commands (`index.*`) fail fast with
    /// `E_BUSY` instead of queueing behind the long import and succeeding later.
    pub import_active: bool,
    /// `true` during the replace move window (moving old `notes/`/`secrets/`
    /// aside / applying the package trees): path reads (`notes.get`/`kb_get`)
    /// return `E_BUSY` instead of lying about a temporarily missing path
    /// (`§6.8`, task 9.2).
    pub replace_move_window: bool,
    pub degraded_reasons: Vec<String>,
    pub last_recovery: Option<crate::types::RecoveryReport>,
    /// Startup audit repair report awaiting `announce_audit_repair()` (also kept
    /// by the `AuditLog` until the daemon logs the structured `audit.repair`
    /// event before `ready`, `§5.7`).
    pub audit_repair: Option<AuditRepairReport>,
    /// Startup audit fail-closed reason (damage/unreadable/repair failure);
    /// plaintext reads stay fail-closed while notes/search keep working
    /// (`§10.3`).
    pub audit_failure: Option<AuditFailure>,
}

/// Sink for structured daemon log events (one JSON object per line).
///
/// The daemon installs a sink backed by its rotating `Logger`; core-only users
/// (unit tests, bench, CLI offline paths) keep the documented direct append
/// fallback. Centralising this prevents core from bypassing log rotation
/// (`daemon.logMaxBytes`/`daemon.logKeepFiles`) which caused an unbounded
/// `daemon.log` during the Linux watcher feedback bug.
pub type EventSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Domain façade shared by the daemon writer thread, HTTP/IPC handlers and tests.
pub struct Engine {
    pub(crate) data_dir: DataDir,
    pub(crate) settings: Settings,
    pub(crate) authority: Authority,
    pub(crate) objects: ObjectStore,
    pub(crate) index: IndexManager,
    /// Password-vault service; opened read-only at startup (no interactive
    /// unlock, no keyring probe, no `secrets/` skeleton creation).
    pub(crate) vault: VaultManager,
    /// Plaintext-read audit log (`§5.7`). `None` only when it could not even be
    /// opened; audit-data damage is represented as a fail-closed `AuditStatus`
    /// on an `Ok` handle instead.
    pub(crate) audit: Option<AuditLog>,
    /// Sync runtime view (`sync-state.json` window/last-run mirror plus the
    /// daemon-owned scheduler view, §6.7/§7.4).
    pub(crate) sync: crate::sync::SyncRuntime,
    /// In-process snapshot pins (`§5.5`/§6.8): object `sha256` values and
    /// `secrets/.vault/**` paths referenced by an in-flight backup/share
    /// snapshot. Cleanup/GC MUST consult this set before deleting bytes.
    pub(crate) pins: Arc<PinSet>,
    pub(crate) state: Mutex<EngineState>,
    event_sink: parking_lot::RwLock<Option<EventSink>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl Engine {
    /// Open the domain layer against a data directory. Creates `.grain/` runtime
    /// directories but never the `notes/`/`secrets/` user skeleton.
    ///
    /// Recovery is NOT run here: the daemon calls `run_recovery()` before it
    /// reports ready (`§4.3`/§6.13).
    pub fn open(data_dir: DataDir) -> Result<Self> {
        let settings = Settings::load(&data_dir.settings_path())?;
        Self::open_with_settings(data_dir, settings)
    }

    pub fn open_with_settings(data_dir: DataDir, settings: Settings) -> Result<Self> {
        data_dir.ensure_runtime()?;
        // Open + repair the audit log as early as possible (still before the
        // daemon publishes `ready`, `§4.3` clarification): fail-closed takes
        // effect before any plaintext read path exists, while audit damage or
        // I/O problems never block notes/search startup (`§10.3`).
        let (audit, audit_repair, audit_failure) = match AuditLog::open(&data_dir, &settings) {
            Ok(log) => {
                let status = log.status();
                (Some(log), status.repair, status.failure)
            }
            Err(error) => (
                None,
                None,
                Some(AuditFailure::from_error("audit_unavailable", &error)),
            ),
        };
        let authority = Authority::open(&data_dir)?;
        // One pin registry shared by the object store (GC consults it) and the
        // backup/share snapshot guards (§5.5/§6.8).
        let pins = PinSet::new();
        let objects = ObjectStore::with_pins(
            data_dir.objects_dir(),
            settings.zstd_objects(),
            Arc::clone(&pins),
        );
        let index = IndexManager::open(&data_dir, &settings)?;
        let vault = VaultManager::open_readonly(&data_dir, &settings)?;
        // `sync-state.json` is runtime/resettable state (§5.1): a missing,
        // corrupt or future-version file is logged and treated as empty instead
        // of blocking startup (§6.7).
        let loaded_sync = crate::sync::state::load(&data_dir.sync_state_path());
        let sync = crate::sync::SyncRuntime::new(&loaded_sync.state);
        let engine = Self {
            data_dir,
            settings,
            authority,
            objects,
            index,
            vault,
            audit,
            sync,
            pins,
            state: Mutex::new(EngineState {
                lifecycle: HealthState::Starting,
                index_ready: false,
                maintenance: false,
                import_active: false,
                replace_move_window: false,
                degraded_reasons: Vec::new(),
                last_recovery: None,
                audit_repair,
                audit_failure,
            }),
            event_sink: parking_lot::RwLock::new(None),
        };
        // §5.11/§6.7: a corrupt or future-version `sync-state.json` is logged and
        // treated as empty instead of silently pretending there was no warning.
        for warning in &loaded_sync.warnings {
            engine.emit_log_line(
                &serde_json::json!({
                    "v": 1,
                    "ts": crate::layout::now_rfc3339(),
                    "event": "sync.state_fallback",
                    "warning": warning,
                })
                .to_string(),
            );
        }
        Ok(engine)
    }

    /// Shared sync runtime state (window mirror, last run, scheduler view).
    pub fn sync_runtime(&self) -> &crate::sync::SyncRuntime {
        &self.sync
    }

    /// `§10.3`: while a persisted sync window cannot be converged, business
    /// writes must fail with `E_BUSY` instead of silently accepting data. Reads
    /// keep serving the current authority/old index generation.
    pub(crate) fn ensure_sync_window_writable(&self) -> crate::error::Result<()> {
        if self.sync_window_stuck() {
            return Err(crate::sync::window_stuck_error());
        }
        Ok(())
    }

    /// Install the daemon's rotating log sink. Idempotent; the last sink wins.
    pub fn set_event_sink(&self, sink: EventSink) {
        *self.event_sink.write() = Some(sink);
    }

    /// Password-vault service owned by this engine/daemon.
    pub fn vault(&self) -> &VaultManager {
        &self.vault
    }

    /// Invalidate any in-memory vault session after the vault files changed
    /// underneath the engine (`docs/architecture.md` §6.8; OpenSpec change
    /// `p2-backup-restore` task 6.2).
    ///
    /// Used by backup import after adopting the package vault (or replacing the
    /// old `secrets/` wholesale): the old DEK must never be used against new
    /// vault metadata. Never unlocks, never writes, never creates the
    /// `notes/`/`secrets/` skeleton.
    pub fn invalidate_vault_session(&self) {
        self.vault.reload_after_external_change();
    }

    /// Audit log handle when it could be opened (audit-data damage is reported
    /// through [`Engine::audit_status`], not by a missing handle).
    pub fn audit(&self) -> Option<&AuditLog> {
        self.audit.as_ref()
    }

    /// Emit one already-serialized structured log line.
    ///
    /// With a sink installed (daemon) the line goes through the rotating
    /// `Logger`; without one (tests/bench/offline CLI) it is appended directly
    /// and only while the file is below `daemon.logMaxBytes`, so a core-only
    /// caller can never grow `daemon.log` without bound.
    pub fn emit_log_line(&self, line: &str) {
        let sink = self.event_sink.read().clone();
        if let Some(sink) = sink {
            sink(line);
            return;
        }
        let path = self.data_dir.daemon_log_path();
        let max = self.settings.daemon_log_max_bytes();
        if let Ok(metadata) = std::fs::metadata(&path) {
            if metadata.len() >= max {
                return;
            }
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let truncated = truncate_utf8(line, 8 * 1024);
            let _ = writeln!(file, "{truncated}");
            let _ = file.flush();
        }
    }

    pub fn data_dir(&self) -> &DataDir {
        &self.data_dir
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Effective settings for read-only views and write pre-checks.
    ///
    /// Prefers the persisted `settings.json` so a `settings set` takes effect
    /// immediately without a daemon restart; falls back to the in-memory copy
    /// when the file does not exist or is unreadable (same policy as
    /// `sync::current_settings`).
    pub(crate) fn effective_settings(&self) -> Settings {
        let path = self.data_dir.settings_path();
        if path.is_file() {
            Settings::load(&path).unwrap_or_else(|_| self.settings.clone())
        } else {
            self.settings.clone()
        }
    }

    pub fn authority(&self) -> &Authority {
        &self.authority
    }

    pub fn objects(&self) -> &ObjectStore {
        &self.objects
    }

    /// Process-wide snapshot pin registry (`§5.5`/§6.8). Cleanup/GC MUST treat
    /// pinned tokens as referenced; backup/share snapshots hold guards.
    pub fn pins(&self) -> &Arc<PinSet> {
        &self.pins
    }

    pub fn index(&self) -> &IndexManager {
        &self.index
    }

    pub fn runtime_info(&self) -> RuntimeInfo {
        RuntimeInfo {
            version: VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
        }
    }

    /// `/health` body. `ready` is only true after startup recovery finished.
    pub fn health(&self) -> Health {
        let state = self.state.lock();
        let index_state = self.index.health().state;
        Health {
            version: VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            ready: state.lifecycle == HealthState::Ready,
            index_ready: state.index_ready && index_state.is_ready(),
            state: state.lifecycle,
            host: platform::current_hostname(),
        }
    }

    pub fn lifecycle(&self) -> HealthState {
        self.state.lock().lifecycle
    }

    pub fn set_lifecycle(&self, lifecycle: HealthState) {
        self.state.lock().lifecycle = lifecycle;
    }

    pub fn mark_ready(&self) {
        self.state.lock().lifecycle = HealthState::Ready;
    }

    pub fn set_index_ready(&self, ready: bool) {
        self.state.lock().index_ready = ready;
    }

    pub fn maintenance_active(&self) -> bool {
        self.state.lock().maintenance
    }

    /// Set the engine-wide maintenance flag. Used by the daemon writer around a
    /// `backup.import` job (cross-crate; verify C1) and by recovery/tests.
    pub fn set_maintenance(&self, active: bool) {
        self.state.lock().maintenance = active;
    }

    /// `true` while a `backup.import` request is executing on the writer thread
    /// (`§6.8`; task 9.2). Maintenance-queue write commands that would otherwise
    /// queue behind the import (`index.rebuild`) fail fast with `E_BUSY` instead.
    pub fn import_active(&self) -> bool {
        self.state.lock().import_active
    }

    /// Set the import window flag (`§6.8`; used by the daemon writer thread in
    /// `grain-server` around `Engine::import_backup`).
    pub fn set_import_active(&self, active: bool) {
        self.state.lock().import_active = active;
    }

    /// Atomically claim the single import slot (verify S-4: compare-and-set under
    /// the engine state lock). Returns `false` when an import is already active or
    /// the engine-wide maintenance flag is up, so two concurrent `backup.import`
    /// requests cannot both pass the entry check and race the writer queue.
    pub fn try_begin_import(&self) -> bool {
        let mut state = self.state.lock();
        if state.import_active || state.maintenance {
            return false;
        }
        state.import_active = true;
        true
    }

    /// Release the import slot claimed by [`Self::try_begin_import`].
    pub fn end_import(&self) {
        self.state.lock().import_active = false;
    }

    /// `true` during the replace move window (`moving-aside`/`applying` before
    /// the authoritative rows are rebuilt); path reads return `E_BUSY` then
    /// (`§6.8`/local-daemon spec; task 9.2).
    pub fn replace_move_window_active(&self) -> bool {
        self.state.lock().replace_move_window
    }

    pub(crate) fn set_replace_move_window(&self, active: bool) {
        self.state.lock().replace_move_window = active;
    }

    pub fn is_degraded(&self) -> bool {
        !self.state.lock().degraded_reasons.is_empty()
            || self.state.lock().lifecycle == HealthState::Degraded
    }

    pub fn degraded_reasons(&self) -> Vec<String> {
        self.state.lock().degraded_reasons.clone()
    }

    /// Record a degraded condition; never clears itself silently.
    pub fn mark_degraded(&self, reason: impl Into<String>) {
        let mut state = self.state.lock();
        let reason = reason.into();
        if !state.degraded_reasons.contains(&reason) {
            state.degraded_reasons.push(reason);
        }
    }

    pub fn clear_degraded(&self) {
        let mut state = self.state.lock();
        state.degraded_reasons.clear();
        // `is_degraded` treats the lifecycle as authoritative too, so clearing
        // the reasons must also leave the degraded lifecycle. The daemon then
        // re-marks ready after a successful repair/restart.
        if state.lifecycle == HealthState::Degraded {
            state.lifecycle = HealthState::Starting;
        }
    }

    pub(crate) fn record_recovery(&self, report: &crate::types::RecoveryReport) {
        self.state.lock().last_recovery = Some(report.clone());
    }

    pub fn last_recovery(&self) -> Option<crate::types::RecoveryReport> {
        self.state.lock().last_recovery.clone()
    }

    /// Shared handle used by the watcher thread and the daemon runtime.
    pub fn into_arc(self) -> Arc<Self> {
        Arc::new(self)
    }
}

/// Truncate `text` to at most `max_bytes` without splitting a UTF-8 character.
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Engine>();
        assert_send_sync::<Arc<Engine>>();
    }

    #[test]
    fn health_starts_in_starting_state() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open(data).unwrap();
        let health = engine.health();
        assert_eq!(health.version, VERSION);
        assert_eq!(health.protocol_version, PROTOCOL_VERSION);
        assert_eq!(health.state, HealthState::Starting);
        assert!(!health.ready);
        assert!(!health.index_ready);
        assert!(!engine.maintenance_active());
        assert!(!engine.is_degraded());

        engine.set_lifecycle(HealthState::Degraded);
        engine.mark_degraded("index_corrupt");
        assert!(engine.is_degraded());
        assert_eq!(engine.degraded_reasons(), vec!["index_corrupt".to_string()]);
        engine.clear_degraded();
        assert!(!engine.is_degraded());
    }

    /// S-4 (verify): the single import slot is claimed atomically; two concurrent
    /// `backup.import` requests can never both pass the entry check.
    #[test]
    fn import_slot_is_claimed_atomically_once() {
        use std::sync::{Arc, Barrier};
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Arc::new(Engine::open(data).unwrap());
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let engine = engine.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    engine.try_begin_import()
                })
            })
            .collect();
        let wins = handles
            .into_iter()
            .map(|handle| handle.join().expect("join claim thread"))
            .filter(|claimed| *claimed)
            .count();
        assert_eq!(wins, 1, "exactly one concurrent import may claim the slot");
        assert!(engine.import_active());
        engine.end_import();
        assert!(!engine.import_active());
        assert!(engine.try_begin_import(), "slot is reusable after release");
        engine.end_import();
        engine.set_maintenance(true);
        assert!(
            !engine.try_begin_import(),
            "engine maintenance must reject a new import slot claim"
        );
        engine.set_maintenance(false);
    }
}
