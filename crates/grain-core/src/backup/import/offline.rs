//! `--offline` import session (`docs/architecture.md` §5.11/§6.8/§6.13/§10.3;
//! design D8; OpenSpec change `p2-backup-restore`, tasks 8.1–8.4).
//!
//! [`OfflineSession`] is the in-process single-writer used by
//! `grain backup import --offline` (9.3 wires the CLI options to this type): it
//! owns the data directory for the whole operation, exactly like a daemon does,
//! so no IPC/daemon is involved:
//!
//! 1. **Exclusive lock first.** The session takes the **same** `daemon.lock`
//!    the daemon takes (`platform::acquire_lock`, non-blocking). If a daemon (or
//!    another offline process) owns it, the call returns `E_LOCKED` with the
//!    holder pid in `data.context.pid`; it never waits, never steals the lock and
//!    changes nothing. The lock is released when the session is dropped (and by
//!    the OS on crash).
//! 2. **Authority quarantine (task 8.2).** If `.grain/authority/` cannot be
//!    opened because the database is unreadable/corrupt, the whole directory is
//!    renamed to `.grain/authority-corrupt-<ts>/` (`<ts>` = UTC
//!    `YYYYMMDDTHHMMSSZ`, suffix-shifted on collision) so the evidence is
//!    preserved and never deleted, a fresh empty authority database is
//!    initialized, the import runs, and the result reports
//!    `recoveredAuthority:true` (plus a structured log line). A future-version
//!    authority database (`E_UNSUPPORTED`) is **not** corrupt: it is rejected
//!    unchanged instead of being quarantined (`§5.12`: never silently downgrade).
//!    If opening the engine fails after the quarantine, the fresh directory is
//!    removed and the quarantined one moved back (best effort) so a failed
//!    session leaves the previous state.
//!
//! **Restore-site convergence first (verify W-1).** Before accepting the
//!    import the session runs the daemon's startup-recovery step 4
//!    (`recovery::backup`): crashed `moving-aside`/`applying`/`rolling-back`
//!    sites are rolled back, `rebuilding-index` sites are rolled forward,
//!    terminal/pre-data sites are cleaned and a `curation-pending.json` scene is
//!    preserved. If a site cannot be converged (unknown/corrupt journal, failed
//!    rollback/cleanup) the session returns `E_IO` with an actionable message
//!    instead of reporting a successful import that the next daemon start would
//!    silently roll back. The exclusive lock is released on that failure.
//!
//! 3. **Import.** The engine entry points are the same ones the daemon path
//!    uses (`Engine::import_backup`, i.e. merge / replace / `--curate` /
//!    `--resume`), so validation, journal, rollback, index rebuild and the
//!    knowledge of which user data may change are identical. The session copies
//!    the quarantine fact into the returned [`ImportResult`].
//! 4. **Release.** Dropping the session releases the lock; the next daemon start
//!    sees a completed/rolled-back journal or a cleaned site and performs no
//!    second recovery (tasks 8.3/8.4).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::json;

use crate::authority::Authority;
use crate::engine::Engine;
use crate::error::{ErrorCode, GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::platform;
use crate::types::HealthState;

use super::{ImportRequest, ImportResult, AUTHORITY_CORRUPT_PREFIX, RECOVERED_AUTHORITY_FIELD};

/// Stable `data.context.reason` for a failed authority quarantine/rollback
/// (`E_IO`, `§6.8`/§7.5).
pub const AUTHORITY_QUARANTINE_REASON: &str = "authority_quarantine";
/// `<ts>` stamp of the quarantine directory names (`§6.8`/§5.9 same stamp).
const QUARANTINE_STAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// Allocate `.grain/authority-corrupt-<ts>/` without touching the filesystem
/// (collisions inside the same second shift the timestamp forward so earlier
/// evidence is never overwritten, same rule as drift evidence).
pub fn allocate_authority_quarantine(data_dir: &DataDir) -> Result<PathBuf> {
    let base: DateTime<Utc> = Utc::now();
    for offset in 0..600i64 {
        let ts = (base + ChronoDuration::seconds(offset))
            .format(QUARANTINE_STAMP_FORMAT)
            .to_string();
        let dir = data_dir
            .grain_dir()
            .join(format!("{AUTHORITY_CORRUPT_PREFIX}{ts}"));
        if !dir.exists() {
            return Ok(dir);
        }
    }
    Err(GrainError::io_reason(
        AUTHORITY_QUARANTINE_REASON,
        "无法分配权威库隔离目录名（同一秒内隔离次数过多）；未改动数据",
    ))
}

/// An in-process exclusive import session over one data directory.
pub struct OfflineSession {
    engine: Engine,
    /// `daemon.lock` guard; released on drop (explicit `drop(session)` in the
    /// CLI after the import).
    _lock: platform::FileLock,
    /// `Some(<quarantine dir>)` when a corrupt authority database was quarantined.
    quarantine: Option<PathBuf>,
}

impl std::fmt::Debug for OfflineSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineSession")
            .field("data_dir", &self.engine.data_dir().root())
            .field("quarantined_authority", &self.quarantine.is_some())
            .finish()
    }
}

impl OfflineSession {
    /// Acquire the data-directory single-writer lock and open the engine.
    ///
    /// `E_LOCKED` (with the holder pid when readable) when a daemon or another
    /// offline process owns the lock; nothing is changed in that case.
    pub fn open(data_dir: DataDir) -> Result<Self> {
        // 8.1: the lock is the very first step, so a running daemon is reported
        // before any data-directory inspection/mutation.
        let lock = platform::acquire_lock(&data_dir.daemon_lock_path())?;
        match open_engine(&data_dir) {
            Ok((engine, quarantine)) => {
                engine.set_lifecycle(HealthState::Ready);
                // Verify W-1: an offline import must not run on top of a crashed
                // restore site. Otherwise the daemon's next startup recovery would
                // roll the *new* import back (old `backup-<ts>/` data restored,
                // freshly imported files deleted) while this run reported success.
                // We hold the exclusive lock, so run the same idempotent startup
                // convergence the daemon runs (`recovery::run` step 4) before
                // accepting the import. Failure keeps the site and reports an
                // actionable `E_IO` (nothing user-data-changing happened here).
                if let Err(error) = converge_restore_sites(&engine) {
                    drop(lock);
                    return Err(error);
                }
                if let Some(path) = &quarantine {
                    log_quarantine(engine.data_dir(), path);
                }
                Ok(Self {
                    engine,
                    _lock: lock,
                    quarantine,
                })
            }
            Err(error) => {
                // Dropping `lock` here releases it on both success/failure paths.
                drop(lock);
                Err(error)
            }
        }
    }

    /// Engine handle for the session (same API the daemon path uses).
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// `.grain/authority-corrupt-<ts>/` when the session quarantined a corrupt
    /// authority database (task 8.2); `None` otherwise.
    pub fn quarantine_path(&self) -> Option<&Path> {
        self.quarantine.as_deref()
    }

    /// The import result reports the quarantine through
    /// `recoveredAuthority:true` (`§7.4` result field).
    pub fn recovered_authority(&self) -> bool {
        self.quarantine.is_some()
    }

    /// Run one `backup.import` request under the session lock (merge / replace /
    /// `--curate` / `--resume`); the returned result carries this session's
    /// `recoveredAuthority` state.
    pub fn import_backup(&self, request: &ImportRequest) -> Result<ImportResult> {
        let mut result = self.engine.import_backup(request)?;
        result.recovered_authority = self.recovered_authority();
        Ok(result)
    }

    /// Drop the session explicitly (releases the lock). Equivalent to letting it
    /// go out of scope; provided so call sites state the intent.
    pub fn release(self) {}
}

/// Verify W-1: converge crashed restore sites before an offline import.
///
/// Runs exactly the startup-recovery step-4 algorithms (`recovery::backup`), so
/// the two paths cannot drift: terminal/pre-data sites are cleaned, `moving-aside`
/// / `applying` / `rolling-back` sites are rolled back, `rebuilding-index` sites
/// are rolled forward, and a `curation-pending.json` scene is preserved. If any
/// site remains unconverged (unknown/corrupt journal, failed rollback/cleanup) the
/// session refuses with `E_IO` instead of letting the next daemon start roll the
/// new import back. The site and user data are left as found.
fn converge_restore_sites(engine: &Engine) -> Result<()> {
    use crate::recovery::backup::{complete_forward_sites, converge_sites};

    let outcome = converge_sites(engine).map_err(|error| {
        GrainError::io_reason(
            super::RESTORE_SITE_IO_REASON,
            format!(
                "扫描 .grain/backup-restore 恢复现场失败，拒绝在未知现场上执行离线导入：{}；\
                 请先运行 grain daemon start 让启动恢复收敛后重试（本次未改动用户数据）",
                crate::watch::short_reason(&error)
            ),
        )
    })?;
    let forward_total = outcome.forward.len();
    let (forwarded, forward_reasons) = complete_forward_sites(engine, &outcome.forward);
    if outcome.kept > 0 || forwarded < forward_total {
        let mut sample = outcome.reasons.clone();
        sample.extend(forward_reasons);
        let line = json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": "backup.offline_restore_sites_unconverged",
            "kept": outcome.kept,
            "forwarded": forwarded,
            "forwardTotal": forward_total,
            "sample": sample.iter().take(5).collect::<Vec<_>>(),
        });
        engine.emit_log_line(&line.to_string());
        return Err(GrainError::io_reason(
            super::RESTORE_SITE_IO_REASON,
            format!(
                "数据目录存在未收敛的备份恢复现场（保留 {} 个；前滚成功 {}/{}）：离线导入拒绝在未收敛现场上继续，\
                 否则下次 daemon 启动的恢复会把本次导入静默回滚。现场与用户数据已保留；\
                 请先运行 grain daemon start 让启动恢复收敛（或用 grain doctor check 查看人工步骤）后重试离线导入",
                outcome.kept, forwarded, forward_total
            ),
        ));
    }
    if outcome.converged > 0 || forwarded > 0 || outcome.curation_pending > 0 {
        let line = json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": "backup.offline_restore_sites_converged",
            "converged": outcome.converged,
            "forwarded": forwarded,
            "curationPending": outcome.curation_pending,
        });
        engine.emit_log_line(&line.to_string());
    }
    Ok(())
}

/// Open the engine, quarantining a corrupt authority database first (task 8.2).
fn open_engine(data_dir: &DataDir) -> Result<(Engine, Option<PathBuf>)> {
    match Authority::open(data_dir) {
        Ok(_) => Ok((Engine::open(data_dir.clone())?, None)),
        // A future schema version is not corruption: never quarantine it
        // (`§5.12`, "不得静默降级或覆盖").
        Err(error) if error.code == ErrorCode::Unsupported => Err(error),
        Err(corrupt) => quarantine_and_open(data_dir, &corrupt),
    }
}

/// Quarantine the unreadable/corrupt `.grain/authority/` and initialize a new
/// empty one. The quarantine directory is never deleted; a failure to open the
/// engine afterwards rolls the move back (best effort) and reports `E_IO`.
fn quarantine_and_open(
    data_dir: &DataDir,
    corrupt: &GrainError,
) -> Result<(Engine, Option<PathBuf>)> {
    let authority_dir = data_dir.authority_dir();
    let quarantine = allocate_authority_quarantine(data_dir)?;
    match fs::symlink_metadata(&authority_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(GrainError::io_reason(
                    AUTHORITY_QUARANTINE_REASON,
                    format!(
                        "{AUTHORITY_CORRUPT_PREFIX} 隔离失败：.grain/authority 不是普通目录，\
                         拒绝搬移；未改动数据"
                    ),
                ));
            }
            fs::rename(&authority_dir, &quarantine).map_err(|error| {
                GrainError::io_reason(
                    AUTHORITY_QUARANTINE_REASON,
                    format!(
                        "权威库损坏，但隔离（改名到 .grain/{}）失败：{error}；未改动数据",
                        quarantine.file_name().unwrap_or_default().to_string_lossy()
                    ),
                )
            })?;
            platform::persist_parent_after_rename(&quarantine)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(GrainError::io_reason(
                AUTHORITY_QUARANTINE_REASON,
                format!("读取 .grain/authority 状态失败，无法隔离损坏的权威库：{error}"),
            ))
        }
    }
    // `Engine::open` creates a fresh schema-v1 authority database.
    match Engine::open(data_dir.clone()) {
        Ok(engine) => Ok((engine, Some(quarantine))),
        Err(failure) => {
            // Best-effort rollback so a failed offline session leaves the
            // previous directory in place instead of a hidden quarantine.
            let _ = fs::remove_dir_all(&authority_dir);
            let _ = fs::rename(&quarantine, &authority_dir);
            Err(GrainError::io_reason(
                AUTHORITY_QUARANTINE_REASON,
                format!(
                    "权威库损坏已隔离，但初始化空权威库失败：{}（权威库原错误：{}）；\
                     已尽力回退隔离",
                    failure.message, corrupt.message
                ),
            ))
        }
    }
}

/// One structured log line for the quarantine (never an absolute path; the
/// directory name is enough for doctor/log correlation, `§6.8`).
fn log_quarantine(data_dir: &DataDir, quarantine: &Path) {
    let name = quarantine
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let line = json!({
        "v": 1,
        "ts": now_rfc3339(),
        "event": "backup.offline_authority_quarantined",
        "dir": name,
    });
    let mut line = line;
    line[RECOVERED_AUTHORITY_FIELD] = json!(true);
    let line = line.to_string();
    // The engine may not exist yet when this runs; append directly with the same
    // bounded/no-panic rules as `Engine::emit_log_line` (offline CLI process).
    let path = data_dir.daemon_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

#[cfg(test)]
#[path = "offline_tests.rs"]
mod tests;
