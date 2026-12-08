//! Replace import (`--mode replace`, tasks 5.1–5.5) and the journal-driven
//! rollback/roll-forward algorithms shared with startup recovery
//! (`docs/architecture.md` §5.10/§5.13/§6.8/§6.13; design D4/D5).
//!
//! Replace is the only path that moves/replaces the whole `notes/`/`secrets/`
//! trees, so it is organised as the documented phase machine:
//!
//! 1. `staging` — journal persisted, package extracted/validated into the
//!    restore site. No user data is touched; every failure cleans the site.
//! 2. `validated` — the whole package passed (manifest, content set, hashes,
//!    §5.2 note rules, ciphertext shells, vault structure/consistency). The
//!    write phase may start.
//! 3. `moving-aside` (task 5.1) — `backupDir`/`movedAside` are persisted first,
//!    then the old `notes/`/`secrets/` directories are renamed into
//!    `.grain/backup-<ts>/` (bounded retries on Windows sharing violations).
//! 4. `applying` (task 5.2) — the signed-off package directories are renamed
//!    into the data directory, the landed `secrets/` tree is hardened and the
//!    in-memory vault session dropped, and the authoritative `files` table is
//!    rebuilt from the landed files (`written_by=import`, `trash`/`intents`/
//!    audit preserved).
//! 5. `rebuilding-index` (task 5.3) — full index rebuild into a new generation
//!    (previous generation kept by the index layer); a crash here rolls forward.
//! 6. `completed` — `marker.json` written, journal advanced, site cleaned.
//!
//! Any failure after `validated` enters `rolling-back` (task 5.4): delete the
//! half-applied new data, move the preserved old directories back, reconcile the
//! authoritative rows with the restored files and rebuild the index from them,
//! drop the objects this replace created when nothing references them, and mark
//! the journal `rolled-back`. The algorithm lives here (not in `recovery`) so the
//! writer and startup recovery run **one** implementation (`§6.13` step 4).
//!
//! `--mode replace` requires explicit confirmation (`--yes`/`confirm:true`,
//! task 5.5): the engine entry returns `E_INVALID`/`confirmation_required` before
//! reading the package or writing anything. The free-space pre-check runs as the
//! first action of the replace entry point (`§10.2`, task 9.5), before the restore
//! site/journal/backup directory exist, so a full volume is a proven zero-change
//! failure.
//!
//! Both retry/sites helpers assume the caller serialises writers (daemon writer
//! thread under the maintenance gate, or the `--offline` exclusive lock). The
//! 9.x IPC/CLI wiring owns that acquisition; tests call the engine directly.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::authority::written_by;
use crate::backup::{BackupCounts, ReplaceMarker};
use crate::engine::Engine;
use crate::error::{ErrorContext, ErrorItem, GrainError, Result};
use crate::layout::now_rfc3339;
use crate::platform;
use crate::types::Domain;
use crate::vault::format;
use crate::watch;

use super::journal::{advance_journal, write_journal, JournalPhase, RestoreJournal, MODE_REPLACE};
use super::merge::validate_package_notes;
use super::site::{
    allocate_backup_snapshot, backup_snapshot_from_name, marker_counts, remove_restore_site,
    write_replace_marker,
};
use super::vault::{
    plan_vault_adoption, secure_vault_tree, validate_package_vault, PackageVault,
    VaultAdoptionOutcome, VaultAdoptionPlan,
};
use super::{
    confirmation_required, JOURNAL_WRITE_REASON, RESTORE_SITE_INVALID_REASON,
    RESTORE_SITE_IO_REASON,
};
use super::{
    create_restore_site, import_hold_seam, replace_crash_seam, replace_fail_seam, restore_id_for,
    validate_package_secret_shells, BackupPackage, ImportLimits, ImportMode, ImportRequest,
    ImportResult, PackageSecretShell, RestoreSite, VAULT_MISMATCH_REASON,
};

/// Content-domain directories a replace moves aside, in the documented
/// `movedAside`/`restored` order (name ascending, `§5.13`).
const ROOT_DOMAIN_DIRS: [&str; 2] = ["notes", "secrets"];

/// Clock tolerance for "object was created by this replace" (journal `createdAt`
/// is written before the first object; the tolerance absorbs coarse filesystem
/// timestamp resolution and RFC3339 rounding).
const OBJECT_MTIME_TOLERANCE_SECONDS: i64 = 2;

/// Successful replace result (9.x wiring maps it to the `backup.import` result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceOutcome {
    /// Manifest `backupId` (the site may carry a `-N` suffix; this does not).
    pub restore_id: String,
    /// Package content counts (`{notes,secrets,files}`).
    pub counts: BackupCounts,
    /// `.grain/backup-<ts>/` directory holding the pre-replace data (never
    /// deleted automatically; always allocated once `moving-aside` is entered).
    pub backup_dir: Option<String>,
    /// What happened to the package vault (`§6.8` vault rules).
    pub vault: VaultAdoptionOutcome,
}

/// Result of one rollback/cleanup pass (task 5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReplaceRollback {
    /// Objects created by this replace that were removed as unreferenced.
    pub objects_removed: usize,
}

/// Everything the read-only phase collected for the write phase.
struct ReplacePlan {
    package_vault: Option<PackageVault>,
    vault_plan: VaultAdoptionPlan,
    /// Package files that must become `files` rows (`notes/**` / `secrets/*.md`);
    /// `secrets/.vault/**` content files are intentionally not rows (§5.4).
    expected_notes: u64,
    expected_secrets: u64,
}

// ---------------------------------------------------------------------------
// Test-only failure injection (replace writer phases)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod fault {
    use super::{GrainError, Result, RESTORE_SITE_IO_REASON};

    /// Deterministic failure points inside the write phase.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Point {
        /// First domain (`notes/`) moved aside, `secrets/` still live.
        AfterMovingNotes,
        /// Both package domains landed, before the authority rebuild.
        AfterLanding,
        /// Authority rebuilt from the landed files, index still old.
        AfterAuthorityRebuild,
        /// Journal advanced to `rebuilding-index`, before the index rebuild.
        BeforeIndexBuild,
    }

    thread_local! {
        static PENDING: std::cell::RefCell<Option<Point>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Arm one injected failure; it fires (once) when the writer reaches `point`.
    pub(super) fn inject(point: Point) {
        PENDING.with(|slot| *slot.borrow_mut() = Some(point));
    }

    pub(super) fn take(point: Point) -> Result<()> {
        let hit = PENDING.with(|slot| {
            let mut slot = slot.borrow_mut();
            if *slot == Some(point) {
                *slot = None;
                true
            } else {
                false
            }
        });
        if hit {
            return Err(GrainError::io_reason(
                RESTORE_SITE_IO_REASON,
                format!("replace 写入阶段故障注入（{point:?}）"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
macro_rules! replace_fault {
    ($point:ident) => {
        fault::take(fault::Point::$point)?
    };
}

#[cfg(not(test))]
macro_rules! replace_fault {
    ($point:ident) => {};
}

// ---------------------------------------------------------------------------
// Debug-only crash seams (kill -9 phase matrix e2e, `§11.1`)
// ---------------------------------------------------------------------------
//
// The replace crash seam lives in [`super::seam`] (`GRAIN_E2E_REPLACE_PAUSE`,
// optional `GRAIN_E2E_REPLACE_READY`): when armed at a phase name the write
// phase parks after the corresponding durable step so the test can hard-kill
// the process; the journal phase then drives startup recovery. Inert unless the
// env var is set and never compiled into release builds.

// ---------------------------------------------------------------------------
// Engine entry points
// ---------------------------------------------------------------------------

impl Engine {
    /// Unified `backup.import` engine entry (design D1/D10; 9.x wiring calls it
    /// after taking the maintenance gate/write lock).
    ///
    /// Task 5.5: `--mode replace` without confirmation returns
    /// `E_INVALID`/`confirmation_required` **before** reading the package or
    /// touching the data directory. Tasks 7.1–7.4 dispatch the two-phase
    /// curation modes (`--curate` = phase 1, `--resume` = phase 2).
    /// S2 (verify): reject an import while the authority still holds convergent
    /// write intents. A running daemon converges them at startup; an offline
    /// import cannot, and interleaving would risk overwriting a half-applied
    /// transaction. `E_BUSY`/`maintenance` with an actionable restart hint, zero
    /// change (nothing read/written yet).
    fn ensure_no_unfinished_intents(&self) -> Result<()> {
        let pending = self.authority().intents()?;
        if pending.is_empty() {
            return Ok(());
        }
        Err(GrainError::busy(format!(
            "权威库仍有 {} 条未收敛的写事务（intent）：备份导入需要权威库与工作区已收敛，\
             避免与新事务互相覆盖。请先启动/重启 daemon 让启动恢复收敛后重试；本次未改动任何数据",
            pending.len()
        ))
        .with_reason(crate::backup::MAINTENANCE_REASON))
    }

    pub fn import_backup(&self, request: &ImportRequest) -> Result<ImportResult> {
        // 5.5: the confirmation guard is the very first action of the engine
        // entry — no package read, no restore site, no journal.
        if request.mode == ImportMode::Replace && !request.confirm {
            return Err(confirmation_required());
        }
        // 7.1/7.3: mutually exclusive two-phase options.
        if request.curate && request.resume.is_some() {
            return Err(GrainError::invalid_field(
                "curate",
                "--curate 与 --resume 不能同时使用：--curate 只生成待梳理现场，--resume 应用已写好的 curation.json",
            ));
        }
        if request.curate && request.mode == ImportMode::Replace {
            return Err(GrainError::invalid_field(
                "curate",
                "--curate 的两阶段梳理只使用 merge 语义（add/skip/replace 决策），不支持 --mode replace；本次未做任何改动",
            ));
        }
        if let Some(resume) = request.resume.as_deref() {
            // S2 (verify): import requires a converged authority, otherwise a
            // stale intent from a previous failed write could interleave with the
            // import. Same check as merge/replace below.
            self.ensure_no_unfinished_intents()?;
            // Phase 2 needs no package path: the restore site already holds the
            // verified package content (`§6.8`: `--from` may be omitted).
            return self.resume_curation(resume);
        }
        if request.curate {
            let Some(from) = request.from.as_deref() else {
                return Err(GrainError::invalid_field(
                    "from",
                    "--curate 必须给出 `from`（--from <zip|dir>）以生成待梳理现场",
                ));
            };
            return self.import_curate(from);
        }
        let Some(from) = request.from.as_deref() else {
            return Err(GrainError::invalid_field(
                "from",
                "backup import 必须给出 `from`（--from <zip|dir>）；--resume 现场请用 `resume` 参数",
            ));
        };
        // S2 (verify): every import write path requires a converged authority.
        self.ensure_no_unfinished_intents()?;
        match request.mode {
            ImportMode::Merge => {
                let outcome = self.import_merge(from, request.on_conflict)?;
                // W2 / `§7.4`: `skipped` is omitted when nothing was skipped.
                let skipped = outcome.counts.skipped_total();
                Ok(ImportResult {
                    restore_id: outcome.restore_id.clone(),
                    mode: ImportMode::Merge,
                    counts: outcome.package_counts,
                    skipped: (skipped > 0).then_some(skipped),
                    curation_path: None,
                    awaiting: None,
                    recovered_authority: false,
                })
            }
            ImportMode::Replace => {
                let outcome = self.import_replace(from, true)?;
                Ok(ImportResult {
                    restore_id: outcome.restore_id,
                    mode: ImportMode::Replace,
                    counts: outcome.counts,
                    skipped: None,
                    curation_path: None,
                    awaiting: None,
                    recovered_authority: false,
                })
            }
        }
    }

    /// `backup import --mode replace --yes --from <zip|dir>` (tasks 5.1–5.4).
    ///
    /// Caller contract: the write lock + maintenance gate are held (9.x) and the
    /// watcher is paused; this method performs the swap, authority/index rebuild
    /// and journal-driven rollback. `confirm=false` is the task-5.5 guard and is
    /// answered before the free-space probe, the package read and any write.
    pub fn import_replace(&self, from: &Path, confirm: bool) -> Result<ReplaceOutcome> {
        if !confirm {
            return Err(confirmation_required());
        }
        // Verify W1 / `§6.8`/`§6.7`: a stuck sync window means the authority does
        // not match the pulled working tree; replace must reject with `E_BUSY`
        // before reading the package or writing anything (same guard as merge and
        // resume). It must not be placed inside the rollback/forward paths: those
        // run during startup recovery, where a window is converged in step 3.
        self.ensure_sync_window_writable()?;
        // Task 9.5 / §10.2: free-space pre-check before the first write. It is
        // deliberately before `BackupPackage::open`/site creation so a full
        // volume leaves no journal/backup-directory residue (zero change).
        self.ensure_write_space()?;

        let limits = ImportLimits::from_settings(&self.effective_settings());
        let package = BackupPackage::open(from, limits)?;
        let restore_id = restore_id_for(&package).to_string();
        let site = create_restore_site(self.data_dir(), &restore_id)?;
        let mut journal = RestoreJournal::new(site.restore_id(), MODE_REPLACE, package.counts());

        // `staging` is persisted before the first site byte so a crash always has
        // a journal to converge (cleanup-only: no user data touched).
        if let Err(error) = write_journal(site.path(), &journal) {
            cleanup_site_best_effort(&site, "journal");
            return Err(error);
        }
        // Debug-only crash matrix (`§11.1`): park after the durable `staging`
        // journal; startup recovery must clean the site without touching data.
        replace_crash_seam("staging");
        let plan = match self.prepare_replace(&package, &site) {
            Ok(plan) => plan,
            Err(error) => {
                cleanup_site_best_effort(&site, "staging");
                return Err(error);
            }
        };
        if let Err(error) = advance_journal(site.path(), &mut journal, JournalPhase::Validated) {
            cleanup_site_best_effort(&site, "validated");
            return Err(error);
        }
        // `validated` crash: every package check passed but no user data has
        // been touched; startup recovery cleans the site.
        replace_crash_seam("validated");
        match self.run_replace_write_phase(&package.counts(), &site, from, &mut journal, &plan) {
            Ok(outcome) => Ok(outcome),
            Err(cause) => {
                // The rollback itself sets/clears the move window; keeping the
                // path-reads-`E_BUSY` guarantee here covers the window between
                // the first move and the rollback entry.
                self.set_replace_move_window(true);
                let result = self.rollback_after_failure(&site, &journal, cause);
                self.set_replace_move_window(false);
                result
            }
        }
    }

    /// Read-only staging/validation phase: extract the package into the site and
    /// validate everything that can reject the import (`§6.8`), before the first
    /// user-data write. Any error leaves `notes/`/`secrets/` untouched.
    fn prepare_replace(&self, package: &BackupPackage, site: &RestoreSite) -> Result<ReplacePlan> {
        let content_dir = site.data_path();
        let extracted = package.extract_to(&content_dir)?;
        // Package `secrets/.vault/**`: validate structure/KDF and compute the
        // replace adoption rule (task 6.1 is a prerequisite; replace swaps the
        // whole `secrets/` tree so a differing vault is adopted wholesale).
        let package_vault = validate_package_vault(&content_dir)?;
        let vault_plan =
            plan_vault_adoption(self.data_dir(), package_vault.as_ref(), ImportMode::Replace)?;
        let shells = validate_package_secret_shells(&content_dir, &extracted.files)?;
        validate_replace_vault_consistency(&shells, package_vault.as_ref())?;
        validate_package_notes(&content_dir, &extracted.files)?;
        // `files` rows cover `notes/**` + `secrets/*.md` only; `.vault/**` content
        // files are package entries but never authority rows (§5.4).
        let expected_notes = extracted
            .files
            .iter()
            .filter(|file| file.domain == Some(Domain::Notes))
            .count() as u64;
        let expected_secrets = extracted
            .files
            .iter()
            .filter(|file| file.domain == Some(Domain::Secrets))
            .count() as u64;
        Ok(ReplacePlan {
            package_vault,
            vault_plan,
            expected_notes,
            expected_secrets,
        })
    }

    /// `moving-aside → applying → rebuilding-index → completed` (tasks 5.1–5.3).
    ///
    /// `journal` is advanced durably **before** each filesystem step; on any
    /// failure the caller rolls back from the last durable phase.
    fn run_replace_write_phase(
        &self,
        counts: &BackupCounts,
        site: &RestoreSite,
        from: &Path,
        journal: &mut RestoreJournal,
        plan: &ReplacePlan,
    ) -> Result<ReplaceOutcome> {
        // `§6.8`/local-daemon spec (task 9.2): path reads return `E_BUSY` for the
        // whole move/apply window until the authoritative rows are rebuilt.
        self.set_replace_move_window(true);

        // ---- 5.1 moving-aside ---------------------------------------------
        let backup = allocate_backup_snapshot(self.data_dir()).map_err(map_replace_phase_error)?;
        // §5.13: `backupDir` and the full `movedAside` progress are persisted
        // before the phase is entered, so a crash in the middle of the move can
        // be rolled back idempotently from the journal alone.
        journal.backup_dir = Some(backup.name().to_string());
        journal.source_zip = Some(from.display().to_string());
        journal.mark_moved_aside(ROOT_DOMAIN_DIRS[0])?;
        journal.mark_moved_aside(ROOT_DOMAIN_DIRS[1])?;
        advance_journal(site.path(), journal, JournalPhase::MovingAside)?;
        backup.create().map_err(map_replace_phase_error)?;
        // Debug-only deterministic hold (`GRAIN_E2E_IMPORT_HOLD=moving-aside`):
        // the e2e case observes the `E_BUSY` surface while the move window is
        // open, then releases the same writer by deleting the ready file.
        import_hold_seam("moving-aside");

        let root = self.data_dir().root().to_path_buf();
        for (index, domain) in ROOT_DOMAIN_DIRS.iter().enumerate() {
            let live = root.join(domain);
            match fs::symlink_metadata(&live) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("读取 {domain}/ 状态失败：{error}"),
                    ))
                }
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(GrainError::io_reason(
                            RESTORE_SITE_IO_REASON,
                            format!(
                                "{domain}/ 不是普通目录（符号链接/文件）；replace 拒绝搬移，用户数据未改动"
                            ),
                        ));
                    }
                }
            }
            let aside = backup.path().join(domain);
            platform::rename_dir_with_retry(&live, &aside).map_err(map_replace_phase_error)?;
            platform::persist_parent_after_rename(&aside).map_err(map_replace_phase_error)?;
            platform::persist_parent_after_rename(&live).map_err(map_replace_phase_error)?;
            if index == 0 {
                replace_crash_seam("moving-aside");
                replace_fault!(AfterMovingNotes);
            }
        }

        // ---- 5.2 applying --------------------------------------------------
        advance_journal(site.path(), journal, JournalPhase::Applying)?;
        for domain in ROOT_DOMAIN_DIRS {
            let source = site.data_path().join(domain);
            let target = root.join(domain);
            match fs::symlink_metadata(&source) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    platform::rename_dir_with_retry(&source, &target)
                        .map_err(map_replace_phase_error)?;
                    platform::persist_parent_after_rename(&target)
                        .map_err(map_replace_phase_error)?;
                }
                // The package had no file in this domain (empty backup group):
                // land the empty skeleton directory so the data directory shape
                // matches the package (an empty `notes/`/`secrets/` is valid).
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if domain == "secrets" {
                        platform::ensure_private_dir(&target).map_err(map_replace_phase_error)?;
                    } else {
                        fs::create_dir(&target).map_err(|error| {
                            GrainError::io_reason(
                                RESTORE_SITE_IO_REASON,
                                format!("创建空 {domain}/ 目录失败：{error}"),
                            )
                        })?;
                    }
                    platform::persist_parent_after_rename(&target)
                        .map_err(map_replace_phase_error)?;
                }
                Ok(_) => {
                    return Err(GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("现场 data/{domain}/ 不是普通目录；拒绝落位"),
                    ))
                }
                Err(error) => {
                    return Err(GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("读取现场 data/{domain}/ 状态失败：{error}"),
                    ))
                }
            }
        }
        replace_fault!(AfterLanding);
        // Debug-only in-process failure injection (`GRAIN_E2E_REPLACE_FAIL`): the
        // external-process crash matrix needs a real `rolling-back` journal, so
        // the write phase must fail after the old trees were moved aside.
        replace_fail_seam("after-landing")?;
        // Verify C1 regression seam: both package trees are landed while the
        // authoritative rows still describe the old tree — the exact window in
        // which the watcher must not classify/restore "drift".
        import_hold_seam("applying");

        // Vault: the package `secrets/.vault/**` landed with the tree; harden the
        // permissions and drop any in-memory session so no old DEK is used
        // against the new vault metadata (`§6.2`/§6.8, task 6.2).
        let vault = self.finalize_replace_secrets(plan)?;

        // Authority rebuilt from the landed files (`written_by=import`), keeping
        // `trash`/`intents`/audit untouched (design D4 step 4).
        let rebuilt = self
            .rebuild_authority_from_files(written_by::IMPORT)
            .map_err(map_replace_phase_error)?;
        if rebuilt.notes as u64 != plan.expected_notes
            || rebuilt.secrets as u64 != plan.expected_secrets
        {
            return Err(GrainError::io_reason(
                RESTORE_SITE_IO_REASON,
                format!(
                    "从文件重建权威的计数与包内内容文件不一致（清单 notes={} secrets={}，实际 notes={} secrets={}）；\
                     拒绝报告成功，回滚",
                    plan.expected_notes, plan.expected_secrets, rebuilt.notes, rebuilt.secrets
                ),
            ));
        }
        replace_crash_seam("applying");
        replace_fault!(AfterAuthorityRebuild);

        // The new data is in place and the authoritative rows agree with it:
        // path reads may resume (they serve the new generation from here on).
        self.set_replace_move_window(false);

        // ---- 5.3 rebuilding-index -----------------------------------------
        advance_journal(site.path(), journal, JournalPhase::RebuildingIndex)?;
        replace_crash_seam("rebuilding-index");
        replace_fault!(BeforeIndexBuild);
        // Full rebuild into a new generation; the index layer keeps the previous
        // generation until no reader references it (`§5.6`/§6.5).
        self.reconcile_restored_data()
            .map_err(map_replace_phase_error)?;

        // ---- completed -----------------------------------------------------
        let marker = ReplaceMarker::new(
            journal.restore_id.clone(),
            now_rfc3339(),
            marker_counts(journal),
            journal
                .source_zip
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        );
        write_replace_marker(&backup, &marker).map_err(map_replace_phase_error)?;
        advance_journal(site.path(), journal, JournalPhase::Completed)?;
        // `completed` crash matrix: data committed and the marker written; a
        // crash before the site cleanup only leaves a terminal site to clean.
        replace_crash_seam("completed");
        log_replace_event(
            self,
            "import.replace_completed",
            journal,
            json!({ "backupDir": backup.name(), "counts": marker_counts(journal) }),
        );
        // The restored data is committed; a cleanup failure only leaves a
        // `completed` site for the next startup recovery to remove (`§5.10`).
        if let Err(error) = remove_restore_site(site.path()) {
            log_replace_event(
                self,
                "import.replace_site_cleanup_failed",
                journal,
                json!({ "reason": watch::short_reason(&error) }),
            );
        }
        Ok(ReplaceOutcome {
            restore_id: journal.restore_id.clone(),
            counts: *counts,
            backup_dir: Some(backup.name().to_string()),
            vault,
        })
    }

    /// Harden the landed `secrets/` tree (`§8.3`) and invalidate the in-memory
    /// vault session; build the vault outcome for the replace result (`§6.8`).
    fn finalize_replace_secrets(&self, plan: &ReplacePlan) -> Result<VaultAdoptionOutcome> {
        let data_dir = self.data_dir();
        let secrets = data_dir.secrets_dir();
        if secrets.is_dir() {
            platform::ensure_private_dir(&secrets).map_err(map_replace_phase_error)?;
            for entry in fs::read_dir(&secrets).map_err(|error| {
                GrainError::io_reason(
                    RESTORE_SITE_IO_REASON,
                    format!("读取落地后的 secrets/ 失败：{error}"),
                )
            })? {
                let entry = entry.map_err(|error| {
                    GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("读取落地后的 secrets/ 条目失败：{error}"),
                    )
                })?;
                let path = entry.path();
                if entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                    && path.extension().and_then(|value| value.to_str()) == Some("md")
                {
                    platform::set_private_perms(&path, false).map_err(map_replace_phase_error)?;
                    platform::verify_private(&path, false).map_err(map_replace_phase_error)?;
                }
            }
            let vault_dir = format::vault_dir(data_dir);
            if vault_dir.is_dir() {
                secure_vault_tree(&vault_dir).map_err(map_replace_phase_error)?;
            }
        }
        self.invalidate_vault_session();
        let vault_id = plan
            .package_vault
            .as_ref()
            .map(|vault| vault.vault_id.clone());
        Ok(VaultAdoptionOutcome {
            plan: plan.vault_plan,
            vault_id,
            adopted: plan.package_vault.is_some(),
            session_invalidated: true,
        })
    }

    /// In-process failure path: roll back from the last durable journal phase and
    /// return the original failure; a rollback failure keeps the site + the
    /// `backup-<ts>/` data, marks the engine degraded and returns `E_IO`
    /// (task 5.4).
    fn rollback_after_failure(
        &self,
        site: &RestoreSite,
        journal: &RestoreJournal,
        cause: GrainError,
    ) -> Result<ReplaceOutcome> {
        match rollback_replace_site(self, site.path(), journal) {
            Ok(outcome) => {
                log_replace_event(
                    self,
                    "import.replace_rolled_back",
                    journal,
                    json!({
                        "fromPhase": journal.phase.as_str(),
                        "objectsRemoved": outcome.objects_removed,
                    }),
                );
                Err(map_replace_phase_error(cause))
            }
            Err(rollback_error) => {
                self.mark_degraded("backup.site_rollback_failed");
                log_replace_event(
                    self,
                    "import.replace_rollback_failed",
                    journal,
                    json!({
                        "fromPhase": journal.phase.as_str(),
                        "reason": watch::short_reason(&rollback_error),
                    }),
                );
                let mut error = GrainError::io_reason(
                    RESTORE_SITE_IO_REASON,
                    format!(
                        "replace 失败且自动回滚失败；已保留 restore 现场与 .grain/backup-<ts>/ 以便人工恢复\
                         （按 journal.json 相位手工移回旧 notes/secrets，旧数据在 backup-<ts>/ 中且永不自动删除）。\
                         失败原因：{}；回滚失败：{}",
                        watch::short_reason(&cause),
                        watch::short_reason(&rollback_error)
                    ),
                );
                error = error.with_context(ErrorContext {
                    path: Some(format!("backup-restore/{}", site.name())),
                    reason: Some(RESTORE_SITE_IO_REASON.to_string()),
                    ..Default::default()
                });
                Err(error)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared rollback (writer failures + startup recovery, §6.13 step 4)
// ---------------------------------------------------------------------------

/// Roll back an interrupted/failed replace and clean the restore site.
///
/// This is the single implementation used by the replace writer (in-process
/// failure) and by `recovery::run` step 4 (`moving-aside`/`applying`/
/// `rolling-back`), so the two paths can never drift (`§6.13`).
///
/// Idempotent by construction: the journal is advanced to `rolling-back` before
/// any move, every step checks path existence, per-domain progress is persisted
/// in `restored`, and the site is only removed after `rolled-back` is durable.
///
/// - `moving-aside`: the old directories are moved back; the live tree still
///   holds the old data, so nothing is deleted. Authority/index were never
///   touched and are not rebuilt.
/// - `applying`/`rolling-back`: half-applied new data is deleted, the preserved
///   directories are moved back, the `files` rows are reconciled with the
///   restored tree (no trash/drift pollution) and the index is rebuilt from it.
/// - Objects created by this replace are removed when neither `files`, `trash`
///   nor an unfinished intent references them (mtime after the journal
///   `createdAt` and not snapshot-pinned).
pub(crate) fn rollback_replace_site(
    engine: &Engine,
    site: &Path,
    journal: &RestoreJournal,
) -> Result<ReplaceRollback> {
    // The rollback moves user-data directories around: path reads keep seeing
    // `E_BUSY` until the old tree is back in place and the rows are rebuilt.
    engine.set_replace_move_window(true);
    let result = rollback_replace_site_inner(engine, site, journal);
    engine.set_replace_move_window(false);
    result
}

fn rollback_replace_site_inner(
    engine: &Engine,
    site: &Path,
    journal: &RestoreJournal,
) -> Result<ReplaceRollback> {
    let original_phase = journal.phase;
    let mut journal = journal.clone();
    // Persist the rollback direction before any filesystem move: a crash in the
    // middle re-enters this same idempotent path as `rolling-back`.
    advance_journal(site, &mut journal, JournalPhase::RollingBack)?;
    // Debug-only crash matrix (`§11.1`): park after the durable `rolling-back`
    // journal, before the first move; recovery must re-enter the same path.
    replace_crash_seam("rolling-back");
    let backup_dir = resolve_backup_dir(engine, &journal)?;
    let root = engine.data_dir().root().to_path_buf();

    if original_phase != JournalPhase::Validated {
        for domain in ROOT_DOMAIN_DIRS {
            if journal.is_restored(domain) {
                continue;
            }
            let live = root.join(domain);
            let aside = backup_dir.as_ref().map(|dir| dir.join(domain));
            let aside_exists = match &aside {
                Some(aside) => exists(aside)?,
                None => false,
            };
            match original_phase {
                // `moving-aside` never applied new data: domains that were not
                // moved yet still hold the old bytes and must not be deleted.
                JournalPhase::MovingAside => {
                    let Some(aside) = aside.as_ref() else {
                        continue;
                    };
                    if !aside_exists {
                        // S3 (verify): only a domain recorded in `movedAside` can
                        // be expected in `backup-<ts>/`. A domain never moved
                        // simply has no preserved copy (live may or may not exist;
                        // nothing was moved to restore).
                        if !journal.is_moved_aside(domain) {
                            continue;
                        }
                        // `movedAside` is pre-declared before the move, so an
                        // absent aside with a live directory means "not moved yet"
                        // or "an interrupted rollback already moved it back". Both
                        // gone means the site cannot be proven recoverable: never
                        // mark it `rolled-back` / delete it.
                        if !exists(&live)? {
                            return Err(GrainError::io_reason(
                                RESTORE_SITE_IO_REASON,
                                format!(
                                    "回滚现场不一致：journal 记录 {domain}/ 已搬移，\
                                     但 backup-<ts>/{domain}/ 与工作区 {domain}/ 都不存在；\
                                     拒绝标记 rolled-back，保留现场待人工检查"
                                ),
                            ));
                        }
                        continue;
                    }
                    if exists(&live)? {
                        return Err(GrainError::conflict(format!(
                            "回滚现场不一致：{domain}/ 与 backup-<ts>/{domain}/ 同时存在；\
                             拒绝删除任何一侧，保留现场待人工检查"
                        )));
                    }
                    platform::rename_dir_with_retry(aside, &live).map_err(map_rollback_error)?;
                    platform::persist_parent_after_rename(&live).map_err(map_rollback_error)?;
                }
                // `applying`/`rebuilding-index`/`rolling-back`: new data may be
                // (partially) in place. A domain recorded as moved aside either
                // still has its old directory in the backup or was already moved
                // back by a crashed rollback (keep the live old data). A domain
                // that was never moved aside had no old data, so anything live is
                // new data.
                JournalPhase::Applying
                | JournalPhase::RebuildingIndex
                | JournalPhase::RollingBack => {
                    match &aside {
                        Some(aside) if aside_exists => {
                            if exists(&live)? {
                                remove_dir(&live).map_err(map_rollback_error)?;
                            }
                            platform::rename_dir_with_retry(aside, &live)
                                .map_err(map_rollback_error)?;
                            platform::persist_parent_after_rename(&live)
                                .map_err(map_rollback_error)?;
                        }
                        _ if journal.is_moved_aside(domain) => {
                            // Already moved back by the interrupted rollback.
                        }
                        _ => {
                            if exists(&live)? {
                                remove_dir(&live).map_err(map_rollback_error)?;
                            }
                        }
                    }
                }
                other => {
                    return Err(GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("rollback 不接受相位 {}", other.as_str()),
                    ))
                }
            }
            journal.mark_restored(domain)?;
            journal.updated_at = now_rfc3339();
            write_journal(site, &journal)?;
        }
        // Persist the restored directory entries (`§5.11`; Linux directory fsync).
        platform::persist_parent_after_rename(&engine.data_dir().notes_dir())
            .map_err(map_rollback_error)?;
        platform::persist_parent_after_rename(&engine.data_dir().secrets_dir())
            .map_err(map_rollback_error)?;

        // Verify W-2.1: the restored `secrets/` tree brought the old
        // `secrets/.vault/**` back, but the in-memory `VaultManager`
        // (meta/vaultId/wraps) was loaded at `Engine::open` — before this
        // startup-recovery rollback ran — and now describes the abandoned new
        // vault. Drop the cached session/meta so `vault status`/`unlock`/
        // `secret_get` in the same daemon process see the restored vault without a
        // restart. (Forward roll does not move `secrets/`: the crash happens after
        // the package trees landed, so `Engine::open` already cached the right
        // vault there; no invalidation is needed on that path.)
        engine.invalidate_vault_session();

        // Only `applying`/`rebuilding-index`/`rolling-back` may have touched the
        // authoritative rows. A `moving-aside` rollback restored the directory
        // entries only: authority and index were never modified, so rebuilding
        // them would rewrite `written_by` values for no reason (and a transient
        // directory-listing failure must not be able to clear the rows).
        if matches!(
            original_phase,
            JournalPhase::Applying | JournalPhase::RebuildingIndex | JournalPhase::RollingBack
        ) {
            // Make the restored bytes authoritative again: a crash during
            // `applying` may have left rows for the new content. Rebuild from the
            // restored files and then the index; unchanged rows keep `written_by`.
            engine
                .reconcile_authority_after_rollback()
                .map_err(map_rollback_error)?;
            engine
                .reconcile_restored_data()
                .map_err(map_rollback_error)?;
        }
    }

    // Objects written by this replace that nothing references any more (task 5.4
    // "清理本次新写入且无引用的对象"; references = files + trash + intents).
    // A cleanup failure is logged but does not fail the rollback: the restored
    // data is already consistent and unreferenced objects are harmless garbage.
    let objects_removed = match cleanup_replace_objects(engine, &journal) {
        Ok(removed) => removed,
        Err(error) => {
            log_replace_event(
                engine,
                "import.replace_object_cleanup_failed",
                &journal,
                json!({ "reason": watch::short_reason(&error) }),
            );
            0
        }
    };
    // An empty `backup-<ts>/` (no old data was ever moved) is left in place:
    // `backup-<ts>/` directories are NEVER deleted automatically (`§5.10`), the
    // journal keeps the association and `doctor` can report the residue.

    advance_journal(site, &mut journal, JournalPhase::RolledBack)?;
    remove_restore_site(site)?;
    Ok(ReplaceRollback { objects_removed })
}

/// Complete a `rebuilding-index` site after a crash: the new data and the
/// authoritative rows are already durable, so recovery only rebuilds the index,
/// writes the preserved-data marker and marks the journal `completed`
/// (`§6.13` step 4, task 5.3). Shared with startup recovery.
pub(crate) fn complete_replace_forward(
    engine: &Engine,
    site: &Path,
    journal: &RestoreJournal,
) -> Result<()> {
    if journal.phase != JournalPhase::RebuildingIndex {
        return Ok(());
    }
    // Roll forward rebuilds only the index from the authoritative (already
    // rebuilt) rows; no directory is moved again.
    engine
        .reconcile_restored_data()
        .map_err(map_rollback_error)?;

    let mut journal = journal.clone();
    if let Some(path) = resolve_backup_dir(engine, &journal)? {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .ok_or_else(|| {
                GrainError::io_reason(
                    RESTORE_SITE_IO_REASON,
                    "无法从 backup-<ts> 路径解析目录名；保留现场待人工检查",
                )
            })?;
        let snapshot = backup_snapshot_from_name(engine.data_dir(), &name)?;
        let marker = ReplaceMarker::new(
            journal.restore_id.clone(),
            now_rfc3339(),
            marker_counts(&journal),
            journal
                .source_zip
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        );
        write_replace_marker(&snapshot, &marker)?;
    }
    advance_journal(site, &mut journal, JournalPhase::Completed)?;
    remove_restore_site(site)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Snapshot-dir association + object cleanup
// ---------------------------------------------------------------------------

/// Find the `.grain/backup-<ts>/` directory of this replace.
///
/// The journal records `backupDir` before `moving-aside`, so this is exact. For
/// journals written before that field existed, fall back to the only incomplete
/// `backup-<ts>/` directory; zero candidates means no old data was moved yet and
/// more than one is ambiguous (keep the site, never guess).
pub(crate) fn resolve_backup_dir(
    engine: &Engine,
    journal: &RestoreJournal,
) -> Result<Option<PathBuf>> {
    if let Some(name) = &journal.backup_dir {
        let path = super::backup_snapshot_path(engine.data_dir(), name)?;
        if path.is_dir() {
            return Ok(Some(path));
        }
        // The journal is written before the directory is created: a missing
        // directory means no old data was moved yet.
        return Ok(None);
    }
    let incomplete = super::incomplete_backup_snapshots(engine.data_dir())?;
    match incomplete.len() {
        0 => Ok(None),
        1 => Ok(Some(incomplete[0].path().to_path_buf())),
        count => Err(GrainError::conflict(format!(
            "{count} 个未完成 backup-<ts> 目录无法与 restore 现场唯一关联；保留现场待人工检查"
        ))),
    }
}

/// Remove objects written by this replace that `files`/`trash`/unfinished
/// `intents` no longer reference (snapshot pins are always kept, `§5.5`).
///
/// "Written by this replace" is decided by the object file modification time
/// (`>= journal.createdAt - tolerance`): extraction writes no objects and the
/// journal is persisted before the first object, so this does not touch earlier
/// garbage that the documented object GC grace period still covers.
fn cleanup_replace_objects(engine: &Engine, journal: &RestoreJournal) -> Result<usize> {
    if !engine.objects().root().is_dir() {
        return Ok(0);
    }
    let Some(cutoff) = journal_created_at(journal) else {
        return Ok(0);
    };
    let mut referenced: HashSet<String> = HashSet::new();
    for record in engine.authority().files()? {
        referenced.insert(record.sha256);
    }
    for record in engine.authority().list_trash(1_000_000, 0)?.0 {
        referenced.insert(record.sha256);
    }
    for intent in engine.authority().intents()? {
        if let Some(sha256) = intent.new_sha256 {
            referenced.insert(sha256);
        }
        if let Some(sha256) = intent.old_sha256 {
            referenced.insert(sha256);
        }
    }
    let pinned = engine.pins().pinned();
    let cutoff = cutoff - chrono::Duration::seconds(OBJECT_MTIME_TOLERANCE_SECONDS);
    let mut removed = 0usize;
    let buckets = fs::read_dir(engine.objects().root()).map_err(|error| {
        GrainError::io_reason(RESTORE_SITE_IO_REASON, format!("扫描对象目录失败：{error}"))
    })?;
    for bucket in buckets {
        let bucket = bucket.map_err(|error| {
            GrainError::io_reason(RESTORE_SITE_IO_REASON, format!("读取对象桶失败：{error}"))
        })?;
        if !bucket
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let entries = fs::read_dir(bucket.path()).map_err(|error| {
            GrainError::io_reason(
                RESTORE_SITE_IO_REASON,
                format!("读取对象桶条目失败：{error}"),
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                GrainError::io_reason(RESTORE_SITE_IO_REASON, format!("读取对象条目失败：{error}"))
            })?;
            if !entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if referenced.contains(&name) || pinned.contains(&name) {
                continue;
            }
            let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
                Ok(modified) => DateTime::<Utc>::from(modified),
                Err(_) => continue,
            };
            if modified < cutoff {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(error) => {
                    engine.mark_degraded("backup.object_cleanup_failed");
                    return Err(GrainError::io_reason(
                        RESTORE_SITE_IO_REASON,
                        format!("删除本次 replace 新增且无引用的对象失败：{error}"),
                    ));
                }
            }
        }
        // Best effort: an empty bucket adds no value.
        let _ = fs::remove_dir(bucket.path());
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Vault consistency (replace)
// ---------------------------------------------------------------------------

/// Replace-specific vault consistency pre-check (`§6.8`).
///
/// After a replace the only usable vault is the package's, because the old
/// `secrets/` (including the old vault) was moved aside. Therefore:
/// - a package with `secrets/*.md` but no `secrets/.vault/**` is rejected
///   (`E_INVALID`/`vault_mismatch`, zero writes) — those entries could never be
///   decrypted again;
/// - every shell's `vault` field must equal the package `vaultId`.
fn validate_replace_vault_consistency(
    shells: &[PackageSecretShell],
    package_vault: Option<&PackageVault>,
) -> Result<()> {
    if shells.is_empty() {
        return Ok(());
    }
    let Some(package_vault) = package_vault else {
        let items: Vec<ErrorItem> = shells
            .iter()
            .map(|shell| ErrorItem::new(VAULT_MISMATCH_REASON).with_path(&shell.path))
            .collect();
        let mut error = GrainError::invalid(format!(
            "包内有 {} 个密码条目，但包内没有 secrets/.vault/；replace 会把目标旧密码库整体移走，\
             这些条目将永远无法解密，拒绝导入（§6.8）。请改用包含 secrets/.vault/ 的备份包",
            shells.len()
        ))
        .with_items(items);
        if let Some(data) = error.data.as_mut() {
            data.count = Some(shells.len() as u64);
        }
        return Err(error.with_context(ErrorContext {
            path: Some("secrets/.vault".to_string()),
            reason: Some(VAULT_MISMATCH_REASON.to_string()),
            ..Default::default()
        }));
    };
    let mismatched: Vec<&PackageSecretShell> = shells
        .iter()
        .filter(|shell| shell.vault_id != package_vault.vault_id)
        .collect();
    if mismatched.is_empty() {
        return Ok(());
    }
    let items: Vec<ErrorItem> = mismatched
        .iter()
        .map(|shell| ErrorItem::new(VAULT_MISMATCH_REASON).with_path(&shell.path))
        .collect();
    let mut error = GrainError::invalid(format!(
        "包内有 {} 个密码条目的 vault 字段与包内密码库不一致；replace 后没有任何密码库能打开它们，\
         拒绝导入（§6.8）",
        mismatched.len()
    ))
    .with_items(items);
    if let Some(data) = error.data.as_mut() {
        data.count = Some(mismatched.len() as u64);
    }
    Err(error.with_context(ErrorContext {
        path: Some("secrets/.vault".to_string()),
        reason: Some(VAULT_MISMATCH_REASON.to_string()),
        ..Default::default()
    }))
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn journal_created_at(journal: &RestoreJournal) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&journal.created_at)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(GrainError::io_reason(
            RESTORE_SITE_IO_REASON,
            format!("读取恢复现场目录状态失败：{error}"),
        )),
    }
}

fn remove_dir(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        GrainError::io_reason(
            RESTORE_SITE_IO_REASON,
            format!("读取待删除路径状态失败：{error}"),
        )
    })?;
    if metadata.file_type().is_symlink() || metadata.is_file() {
        return fs::remove_file(path).map_err(|error| {
            GrainError::io_reason(
                RESTORE_SITE_IO_REASON,
                format!("删除半写入数据失败：{error}"),
            )
        });
    }
    fs::remove_dir_all(path).map_err(|error| {
        GrainError::io_reason(
            RESTORE_SITE_IO_REASON,
            format!("删除半写入数据失败：{error}"),
        )
    })
}

/// A failed move/fsync in the replace phases is reported as the documented
/// `restore_site` I/O reason; `disk_full` and `dir_fsync_failed` keep their
/// shared stable reasons.
fn map_replace_phase_error(error: GrainError) -> GrainError {
    map_phase_error(error, "replace 写入阶段失败")
}

fn map_rollback_error(error: GrainError) -> GrainError {
    map_phase_error(error, "replace 回滚失败")
}

fn map_phase_error(error: GrainError, label: &str) -> GrainError {
    if error.code != crate::error::ErrorCode::Io {
        return error;
    }
    let documented = matches!(
        error.reason(),
        Some(reason)
            if reason == RESTORE_SITE_IO_REASON
                || reason == RESTORE_SITE_INVALID_REASON
                || reason == JOURNAL_WRITE_REASON
                || reason == crate::storage::quota::DISK_FULL_REASON
                || reason == platform::DIR_FSYNC_FAILED_REASON
    );
    if documented {
        return error;
    }
    GrainError::io_reason(
        RESTORE_SITE_IO_REASON,
        format!("{label}：{}", error.message),
    )
}

fn cleanup_site_best_effort(site: &RestoreSite, phase: &str) {
    if let Err(error) = remove_restore_site(site.path()) {
        // The site holds extracted package bytes only (`staging`/`validated`);
        // startup recovery removes it anyway, so this is a warning, not a
        // replacement for the original failure.
        eprintln!(
            "warn: cleanup restore site {} after {phase} failed: {}",
            site.name(),
            watch::short_reason(&error)
        );
    }
}

fn log_replace_event(
    engine: &Engine,
    event: &str,
    journal: &RestoreJournal,
    fields: serde_json::Value,
) {
    let mut object = serde_json::Map::new();
    object.insert("restoreId".to_string(), json!(journal.restore_id));
    object.insert("phase".to_string(), json!(journal.phase.as_str()));
    if let serde_json::Value::Object(map) = fields {
        for (key, value) in map {
            object.insert(key, value);
        }
    }
    watch::log_event(engine, event, serde_json::Value::Object(object));
}

#[cfg(test)]
#[path = "replace_tests.rs"]
mod tests;
