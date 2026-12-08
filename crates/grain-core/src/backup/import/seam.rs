//! Debug-only deterministic test seams for the backup-import crash/busy matrix
//! (`docs/architecture.md` §11.1; OpenSpec change `p2-backup-restore`,
//! tasks 9.2/10.5).
//!
//! Every seam is inert unless the named environment variable is set and is
//! compiled out of release builds (`#[cfg(debug_assertions)]`). They exist so an
//! **external** process (the e2e harness re-executes the real binary or the test
//! binary) can park an import at a documented durable step, hard-kill it
//! (`taskkill /F` / `kill -9`), and let startup recovery prove the convergence
//! rule from the journal/intents alone.
//!
//! Seams:
//!
//! | env | value | behaviour |
//! |---|---|---|
//! | `GRAIN_E2E_REPLACE_PAUSE` | phase name | park the replace writer after the durable step; optional `GRAIN_E2E_REPLACE_READY` file marks arrival |
//! | `GRAIN_E2E_REPLACE_FAIL` | phase name | inject one in-process `E_IO` failure so the rollback path runs |
//! | `GRAIN_E2E_IMPORT_HOLD` | point name | hold the writer at the point until `GRAIN_E2E_IMPORT_HOLD_READY` is removed (bounded), used to observe the `E_BUSY` surface |
//! | `GRAIN_E2E_MERGE_PAUSE` | `after-first-write` | park a merge after the first committed file (crash mid-merge) |
//! | `GRAIN_E2E_CURATE_PAUSE` | `after-pending` | park `--curate` phase 1 after `curation-pending.json` was written (crash between the phases) |

#[cfg(debug_assertions)]
use std::time::Duration;

/// Parking loop granularity for the hold seam (the test polls the ready file).
#[cfg(debug_assertions)]
const HOLD_POLL: Duration = Duration::from_millis(10);
/// Upper bound for the hold seam so a forgotten test cannot hang a daemon
/// forever; the e2e harness releases the writer long before this.
#[cfg(debug_assertions)]
const HOLD_MAX: Duration = Duration::from_secs(180);

/// Park forever once `pause_env` names `point`; the optional `ready_env` file is
/// written first so the parent can observe arrival before killing the process.
#[cfg(debug_assertions)]
pub(crate) fn crash_seam(pause_env: &str, ready_env: &str, point: &str) {
    let Ok(expected) = std::env::var(pause_env) else {
        return;
    };
    if expected != point {
        return;
    }
    if let Some(ready) = std::env::var_os(ready_env) {
        let _ = std::fs::write(ready, point.as_bytes());
    }
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Replace-writer crash seam (`GRAIN_E2E_REPLACE_PAUSE`/`GRAIN_E2E_REPLACE_READY`).
#[cfg(debug_assertions)]
pub(crate) fn replace_crash_seam(point: &str) {
    crash_seam("GRAIN_E2E_REPLACE_PAUSE", "GRAIN_E2E_REPLACE_READY", point);
}

#[cfg(not(debug_assertions))]
pub(crate) fn replace_crash_seam(_point: &str) {}

/// Inject one `E_IO` at `point` when `GRAIN_E2E_REPLACE_FAIL` names it, so the
/// replace writer enters its documented `rolling-back` phase in an external
/// process (the release build ignores the variable).
#[cfg(debug_assertions)]
pub(crate) fn replace_fail_seam(point: &str) -> crate::error::Result<()> {
    let Ok(expected) = std::env::var("GRAIN_E2E_REPLACE_FAIL") else {
        return Ok(());
    };
    if expected != point {
        return Ok(());
    }
    Err(crate::error::GrainError::io_reason(
        super::RESTORE_SITE_IO_REASON,
        format!("replace 写入阶段故障注入（{point}）"),
    ))
}

#[cfg(not(debug_assertions))]
pub(crate) fn replace_fail_seam(_point: &str) -> crate::error::Result<()> {
    Ok(())
}

/// Hold the import writer at `point` while `GRAIN_E2E_IMPORT_HOLD_READY` exists.
///
/// Used by the concurrent-write e2e case: while the import is parked inside the
/// replace move window, other IPC requests must observe the documented `E_BUSY`
/// surface; deleting the ready file resumes the same writer (no re-run).
#[cfg(debug_assertions)]
pub(crate) fn import_hold_seam(point: &str) {
    let Ok(expected) = std::env::var("GRAIN_E2E_IMPORT_HOLD") else {
        return;
    };
    if expected != point {
        return;
    }
    let Some(ready) = std::env::var_os("GRAIN_E2E_IMPORT_HOLD_READY") else {
        return;
    };
    let _ = std::fs::write(&ready, point.as_bytes());
    let started = std::time::Instant::now();
    while std::path::Path::new(&ready).exists() {
        if started.elapsed() >= HOLD_MAX {
            break;
        }
        std::thread::sleep(HOLD_POLL);
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn import_hold_seam(_point: &str) {}

/// Merge crash seam after the first file was committed (`GRAIN_E2E_MERGE_PAUSE`).
#[cfg(debug_assertions)]
pub(crate) fn merge_crash_seam() {
    crash_seam(
        "GRAIN_E2E_MERGE_PAUSE",
        "GRAIN_E2E_MERGE_READY",
        "after-first-write",
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn merge_crash_seam() {}

/// Curate phase-1 crash seam after `curation-pending.json` was written
/// (`GRAIN_E2E_CURATE_PAUSE`).
#[cfg(debug_assertions)]
pub(crate) fn curate_crash_seam() {
    crash_seam(
        "GRAIN_E2E_CURATE_PAUSE",
        "GRAIN_E2E_CURATE_READY",
        "after-pending",
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn curate_crash_seam() {}
