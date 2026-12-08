//! Restore journal (`journal.json`) atomic write and phase advancement
//! (`docs/architecture.md` §5.13/§6.8/§6.13; OpenSpec change
//! `p2-backup-restore`, task 3.1).
//!
//! Every replace import creates `<site>/journal.json` v1
//! (`{v,restoreId,mode,phase,counts,createdAt,updatedAt,backupDir?,sourceZip?}`)
//! and advances the documented phases:
//!
//! `staging → validated → moving-aside → applying → rebuilding-index → completed`
//! and on failure `… → rolling-back → rolled-back`.
//!
//! Rules enforced here:
//!
//! - a phase is only written **after** the corresponding filesystem step is
//!   durable; callers advance the journal *before* starting the next step
//!   (`moving-aside`/`applying`/`rebuilding-index` mean "this step may be
//!   partially done" for startup recovery);
//! - every journal write is atomic and fsynced (`platform::atomic_write`:
//!   sibling temp file + `sync_all` + rename; Linux also fsyncs the parent
//!   directory), so a crash leaves either the old or the new phase, never a
//!   half-written file;
//! - transitions are validated (`staging` cannot jump to `completed`), so a
//!   persisted journal always describes a real recovery direction;
//! - the optional `backupDir`/`sourceZip` fields are written before
//!   `moving-aside` (design D4): rollback uses `backupDir` to find the exact
//!   `.grain/backup-<ts>/` directory and roll-forward uses `sourceZip` for
//!   `marker.json` (§5.13). Readers ignore unknown fields.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backup::BackupCounts;
use crate::error::{GrainError, Result};
use crate::layout::now_rfc3339;
use crate::platform;

use super::manifest::is_lower_hex;
use super::site::is_backup_snapshot_name;
use super::{
    manifest_version, JOURNAL_FILE_NAME, RESTORE_ID_HEX_LEN, RESTORE_SITE_INVALID_REASON,
    RESTORE_SITE_IO_REASON,
};

/// `journal.json` format version (`§5.13`).
pub const JOURNAL_VERSION: u32 = 1;
/// The only documented journal mode (`§5.13`: `mode:"replace"`).
pub const MODE_REPLACE: &str = "replace";

/// Replace-import phase (`§5.13` phase table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JournalPhase {
    /// Site created, package content being extracted (no user data touched).
    Staging,
    /// Package fully validated in the site; safe to start modifying user data.
    Validated,
    /// Old `notes/`/`secrets/` being moved into `.grain/backup-<ts>/`.
    MovingAside,
    /// Package content being written and the authoritative rows rebuilt.
    Applying,
    /// Full index rebuild in progress.
    RebuildingIndex,
    /// Replace finished (marker written).
    Completed,
    /// Failure handling: moving old data back / deleting new data.
    RollingBack,
    /// Rollback finished; the site is cleaned next.
    RolledBack,
}

impl JournalPhase {
    /// Every phase in documented order (contract tests, doctor samples).
    pub const ALL: [JournalPhase; 8] = [
        JournalPhase::Staging,
        JournalPhase::Validated,
        JournalPhase::MovingAside,
        JournalPhase::Applying,
        JournalPhase::RebuildingIndex,
        JournalPhase::Completed,
        JournalPhase::RollingBack,
        JournalPhase::RolledBack,
    ];

    /// Wire value (`staging`, `moving-aside`, …).
    pub const fn as_str(self) -> &'static str {
        match self {
            JournalPhase::Staging => "staging",
            JournalPhase::Validated => "validated",
            JournalPhase::MovingAside => "moving-aside",
            JournalPhase::Applying => "applying",
            JournalPhase::RebuildingIndex => "rebuilding-index",
            JournalPhase::Completed => "completed",
            JournalPhase::RollingBack => "rolling-back",
            JournalPhase::RolledBack => "rolled-back",
        }
    }

    /// Finished phases: only residual cleanup remains (`§5.13`).
    pub const fn is_terminal(self) -> bool {
        matches!(self, JournalPhase::Completed | JournalPhase::RolledBack)
    }

    /// Phases whose step may have modified user data and must roll back.
    pub const fn is_rollback_required(self) -> bool {
        matches!(
            self,
            JournalPhase::MovingAside | JournalPhase::Applying | JournalPhase::RollingBack
        )
    }

    /// Forward-roll phase: new data is in place, finish by rebuilding the index.
    pub const fn is_forward(self) -> bool {
        matches!(self, JournalPhase::RebuildingIndex)
    }

    /// Phases that never touched user data (cleanup only, `§6.13` step 4).
    pub const fn is_pre_data(self) -> bool {
        matches!(self, JournalPhase::Staging | JournalPhase::Validated)
    }

    /// Whether `from → to` is a documented transition. Re-advancing to the same
    /// phase is allowed so recovery retries are idempotent.
    pub fn can_transition_to(self, to: JournalPhase) -> bool {
        if self == to {
            return true;
        }
        match self {
            JournalPhase::Staging => {
                matches!(to, JournalPhase::Validated | JournalPhase::RollingBack)
            }
            JournalPhase::Validated => {
                matches!(to, JournalPhase::MovingAside | JournalPhase::RollingBack)
            }
            JournalPhase::MovingAside => {
                matches!(to, JournalPhase::Applying | JournalPhase::RollingBack)
            }
            JournalPhase::Applying => matches!(
                to,
                JournalPhase::RebuildingIndex | JournalPhase::RollingBack
            ),
            JournalPhase::RebuildingIndex => {
                matches!(to, JournalPhase::Completed | JournalPhase::RollingBack)
            }
            JournalPhase::RollingBack => matches!(to, JournalPhase::RolledBack),
            JournalPhase::Completed | JournalPhase::RolledBack => false,
        }
    }
}

/// `<site>/journal.json` v1 (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreJournal {
    pub v: u32,
    pub restore_id: String,
    pub mode: String,
    pub phase: JournalPhase,
    pub counts: BackupCounts,
    pub created_at: String,
    pub updated_at: String,
    /// `.grain/backup-<ts>/` directory name chosen for this replace; written
    /// before `moving-aside` (optional for forward compatibility, §5.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<String>,
    /// Import source (`--from` value) persisted for the completion
    /// `marker.json` if the process crashes before `completed` (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_zip: Option<String>,
    /// Domain directories (`notes`/`secrets`) already moved into
    /// `.grain/backup-<ts>/`; recorded before each move so rollback can tell an
    /// old directory from half-written new data (design D4, §5.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_aside: Option<Vec<String>>,
    /// Domain directories already moved back during rollback; makes a crash in
    /// `rolling-back` converge without deleting restored old data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<Vec<String>>,
}

impl RestoreJournal {
    /// New `staging` journal using the current UTC time.
    pub fn new(restore_id: &str, mode: &str, counts: BackupCounts) -> Self {
        Self::new_at(restore_id, mode, counts, &now_rfc3339())
    }

    /// New `staging` journal with a fixed `createdAt` (deterministic tests).
    pub fn new_at(restore_id: &str, mode: &str, counts: BackupCounts, created_at: &str) -> Self {
        Self {
            v: JOURNAL_VERSION,
            restore_id: restore_id.to_string(),
            mode: mode.to_string(),
            phase: JournalPhase::Staging,
            counts,
            created_at: created_at.to_string(),
            updated_at: created_at.to_string(),
            backup_dir: None,
            source_zip: None,
            moved_aside: None,
            restored: None,
        }
    }

    /// Mark one domain directory as moved into `.grain/backup-<ts>/` (design D4:
    /// record progress before the move; rollback uses it to distinguish old
    /// directories from half-written new data).
    pub fn mark_moved_aside(&mut self, domain: &str) -> Result<()> {
        let list = self.moved_aside.get_or_insert_with(Vec::new);
        push_domain(list, domain)
    }

    /// Mark one domain directory as moved back during rollback; a crash in
    /// `rolling-back` then converges without deleting restored old data.
    pub fn mark_restored(&mut self, domain: &str) -> Result<()> {
        let list = self.restored.get_or_insert_with(Vec::new);
        push_domain(list, domain)
    }

    /// True when `domain` was recorded in `moved_aside`.
    pub fn is_moved_aside(&self, domain: &str) -> bool {
        self.moved_aside
            .as_ref()
            .is_some_and(|list| list.iter().any(|item| item == domain))
    }

    /// True when `domain` was recorded in `restored`.
    pub fn is_restored(&self, domain: &str) -> bool {
        self.restored
            .as_ref()
            .is_some_and(|list| list.iter().any(|item| item == domain))
    }

    /// Validate the documented v1 shape (`§5.13`).
    pub fn validate(&self) -> Result<()> {
        if self.v > JOURNAL_VERSION {
            return Err(manifest_version(format!(
                "journal.json 版本 {} 高于当前支持的 v{JOURNAL_VERSION}",
                self.v
            )));
        }
        if self.v != JOURNAL_VERSION {
            return Err(journal_invalid(format!(
                "journal.json v 必须是 {JOURNAL_VERSION}，实际 {}",
                self.v
            )));
        }
        if !is_lower_hex(&self.restore_id, RESTORE_ID_HEX_LEN) {
            return Err(journal_invalid(format!(
                "journal.json restoreId 必须是 {RESTORE_ID_HEX_LEN} 个十六进制字符（小写）"
            )));
        }
        if self.mode != MODE_REPLACE {
            return Err(journal_invalid(format!(
                "journal.json mode 必须是 {MODE_REPLACE:?}，实际 {:?}",
                self.mode
            )));
        }
        if self.created_at.trim().is_empty() || self.updated_at.trim().is_empty() {
            return Err(journal_invalid("journal.json createdAt/updatedAt 不能为空"));
        }
        if let Some(backup_dir) = &self.backup_dir {
            if !is_backup_snapshot_name(backup_dir) {
                return Err(journal_invalid(format!(
                    "journal.json backupDir 必须是 backup-<YYYYMMDD-HHMMSS> 目录名，实际 {backup_dir:?}"
                )));
            }
        }
        for (field, list) in [
            ("movedAside", &self.moved_aside),
            ("restored", &self.restored),
        ] {
            let Some(list) = list else { continue };
            let mut previous: Option<&str> = None;
            for domain in list {
                if !matches!(domain.as_str(), "notes" | "secrets") {
                    return Err(journal_invalid(format!(
                        "journal.json {field} 只允许 notes/secrets，实际 {domain:?}"
                    )));
                }
                if previous.is_some_and(|previous| previous >= domain.as_str()) {
                    return Err(journal_invalid(format!(
                        "journal.json {field} 必须按名称严格升序且不重复"
                    )));
                }
                previous = Some(domain.as_str());
            }
        }
        Ok(())
    }

    /// Set the next phase after checking the transition; `updatedAt` is bumped
    /// to the current UTC time.
    pub fn advance(&mut self, next: JournalPhase) -> Result<()> {
        self.advance_at(next, &now_rfc3339())
    }

    /// Deterministic [`Self::advance`] with an explicit `updatedAt`.
    pub fn advance_at(&mut self, next: JournalPhase, updated_at: &str) -> Result<()> {
        if !self.phase.can_transition_to(next) {
            return Err(journal_invalid(format!(
                "journal.json 相位不能从 {} 推进到 {}（§5.13 相位表）",
                self.phase.as_str(),
                next.as_str()
            )));
        }
        self.phase = next;
        self.updated_at = updated_at.to_string();
        Ok(())
    }

    /// Persist the journal path inside `site_dir`.
    pub fn path_in(site_dir: &Path) -> PathBuf {
        site_dir.join(JOURNAL_FILE_NAME)
    }
}

/// Write the journal atomically and fsync it (`§5.13`); the phase becomes
/// durable before the caller runs the corresponding filesystem step.
pub fn write_journal(site_dir: &Path, journal: &RestoreJournal) -> Result<()> {
    journal.validate()?;
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| journal_invalid(format!("journal.json 序列化失败：{error}")))?;
    match platform::atomic_write(&RestoreJournal::path_in(site_dir), &bytes) {
        Ok(()) => Ok(()),
        Err(error) if error.reason().is_some() => Err(error),
        Err(error) => Err(GrainError::io_reason(
            RESTORE_SITE_IO_REASON,
            format!("写 journal.json 失败：{error}"),
        )),
    }
}

/// Read and validate the journal. `Ok(None)` means "no journal in this site";
/// a corrupt or future-version journal is an error (recovery keeps the site and
/// changes no data, `§6.13`).
pub fn read_journal(site_dir: &Path) -> Result<Option<RestoreJournal>> {
    let path = RestoreJournal::path_in(site_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(journal_invalid(format!("读取 journal.json 失败：{error}"))),
    };
    let journal: RestoreJournal = serde_json::from_slice(&bytes).map_err(|error| {
        journal_invalid(format!("journal.json 解析失败（v1 结构非法）：{error}"))
    })?;
    journal.validate()?;
    Ok(Some(journal))
}

/// Advance the journal and persist it; a failed write leaves the old durable
/// phase in place (never a partial file).
pub fn advance_journal(
    site_dir: &Path,
    journal: &mut RestoreJournal,
    next: JournalPhase,
) -> Result<()> {
    journal.advance(next)?;
    write_journal(site_dir, journal)
}

fn journal_invalid(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(RESTORE_SITE_INVALID_REASON, message)
}

fn push_domain(list: &mut Vec<String>, domain: &str) -> Result<()> {
    if !matches!(domain, "notes" | "secrets") {
        return Err(journal_invalid(format!(
            "journal 进度只允许 notes/secrets，实际 {domain:?}"
        )));
    }
    if !list.iter().any(|item| item == domain) {
        list.push(domain.to_string());
        list.sort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const RESTORE_ID: &str = "0123456789abcdef0123456789abcdef";
    const CREATED: &str = "2026-12-08T00:00:00.000Z";
    const STEP_1: &str = "2026-12-08T00:00:01.000Z";
    const STEP_2: &str = "2026-12-08T00:00:02.000Z";
    const STEP_3: &str = "2026-12-08T00:00:03.000Z";
    const STEP_4: &str = "2026-12-08T00:00:04.000Z";
    const STEP_5: &str = "2026-12-08T00:00:05.000Z";

    fn counts() -> BackupCounts {
        BackupCounts {
            notes: 2,
            secrets: 1,
            files: 3,
        }
    }

    fn site() -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir(&site).unwrap();
        (dir, site)
    }

    fn expected_bytes(journal: &RestoreJournal) -> Vec<u8> {
        serde_json::to_vec(journal).unwrap()
    }

    #[test]
    fn phases_are_the_documented_wire_values_in_order() {
        let names: Vec<&str> = JournalPhase::ALL
            .iter()
            .map(|phase| phase.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "staging",
                "validated",
                "moving-aside",
                "applying",
                "rebuilding-index",
                "completed",
                "rolling-back",
                "rolled-back",
            ]
        );
        assert!(JournalPhase::Staging.is_pre_data());
        assert!(JournalPhase::Validated.is_pre_data());
        assert!(JournalPhase::MovingAside.is_rollback_required());
        assert!(JournalPhase::Applying.is_rollback_required());
        assert!(JournalPhase::RollingBack.is_rollback_required());
        assert!(JournalPhase::RebuildingIndex.is_forward());
        assert!(JournalPhase::Completed.is_terminal());
        assert!(JournalPhase::RolledBack.is_terminal());
    }

    #[test]
    fn allowed_transitions_cover_the_state_machine_and_reject_shortcuts() {
        let forward = [
            (JournalPhase::Staging, JournalPhase::Validated),
            (JournalPhase::Validated, JournalPhase::MovingAside),
            (JournalPhase::MovingAside, JournalPhase::Applying),
            (JournalPhase::Applying, JournalPhase::RebuildingIndex),
            (JournalPhase::RebuildingIndex, JournalPhase::Completed),
            (JournalPhase::RollingBack, JournalPhase::RolledBack),
        ];
        for (from, to) in forward {
            assert!(
                from.can_transition_to(to),
                "{} -> {}",
                from.as_str(),
                to.as_str()
            );
        }
        for from in [
            JournalPhase::Staging,
            JournalPhase::Validated,
            JournalPhase::MovingAside,
            JournalPhase::Applying,
            JournalPhase::RebuildingIndex,
            JournalPhase::RollingBack,
        ] {
            assert!(
                from.can_transition_to(JournalPhase::RollingBack)
                    || from == JournalPhase::RollingBack,
                "failure path must reach rolling-back: {}",
                from.as_str()
            );
        }
        // Same-phase re-advance is idempotent.
        assert!(JournalPhase::Applying.can_transition_to(JournalPhase::Applying));
        // No skipping steps and no leaving a terminal phase.
        for (from, to) in [
            (JournalPhase::Staging, JournalPhase::Completed),
            (JournalPhase::Staging, JournalPhase::MovingAside),
            (JournalPhase::Validated, JournalPhase::Applying),
            (JournalPhase::Applying, JournalPhase::Completed),
            (JournalPhase::RollingBack, JournalPhase::Completed),
            (JournalPhase::Completed, JournalPhase::RolledBack),
            (JournalPhase::RolledBack, JournalPhase::Completed),
        ] {
            assert!(
                !from.can_transition_to(to),
                "{} -> {}",
                from.as_str(),
                to.as_str()
            );
        }
    }

    #[test]
    fn every_step_writes_the_expected_bytes_and_phase() {
        let (_dir, site) = site();
        let mut journal = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        write_journal(&site, &journal).unwrap();
        let mut expected = expected_bytes(&journal);
        assert_eq!(
            std::fs::read(RestoreJournal::path_in(&site)).unwrap(),
            expected
        );
        assert_eq!(
            read_journal(&site).unwrap().unwrap().phase,
            JournalPhase::Staging
        );

        let steps = [
            (JournalPhase::Validated, STEP_1),
            (JournalPhase::MovingAside, STEP_2),
            (JournalPhase::Applying, STEP_3),
            (JournalPhase::RebuildingIndex, STEP_4),
            (JournalPhase::Completed, STEP_5),
        ];
        for (phase, updated_at) in steps {
            journal.advance_at(phase, updated_at).unwrap();
            write_journal(&site, &journal).unwrap();
            expected = expected_bytes(&journal);
            assert_eq!(
                std::fs::read(RestoreJournal::path_in(&site)).unwrap(),
                expected,
                "phase {} bytes",
                phase.as_str()
            );
            let reloaded = read_journal(&site).unwrap().unwrap();
            assert_eq!(reloaded.phase, phase);
            assert_eq!(reloaded.updated_at, updated_at);
            assert_eq!(reloaded.created_at, CREATED, "createdAt is immutable");
        }

        // The exact documented JSON shape (fixed field order, no unknown field).
        let text = String::from_utf8(expected).unwrap();
        assert_eq!(
            text,
            format!(
                "{{\"v\":1,\"restoreId\":\"{RESTORE_ID}\",\"mode\":\"replace\",\
                 \"phase\":\"completed\",\"counts\":{{\"notes\":2,\"secrets\":1,\"files\":3}},\
                 \"createdAt\":\"{CREATED}\",\"updatedAt\":\"{STEP_5}\"}}"
            )
        );
    }

    #[test]
    fn failure_path_goes_rolling_back_then_rolled_back() {
        let (_dir, site) = site();
        let mut journal = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        write_journal(&site, &journal).unwrap();
        for (phase, updated_at) in [
            (JournalPhase::Validated, STEP_1),
            (JournalPhase::MovingAside, STEP_2),
            (JournalPhase::RollingBack, STEP_3),
            (JournalPhase::RolledBack, STEP_4),
        ] {
            journal.advance_at(phase, updated_at).unwrap();
            write_journal(&site, &journal).unwrap();
            assert_eq!(read_journal(&site).unwrap().unwrap().phase, phase);
        }
        // A conflicted transition is rejected before any write.
        let before = std::fs::read(RestoreJournal::path_in(&site)).unwrap();
        assert!(journal.advance(JournalPhase::Completed).is_err());
        assert_eq!(
            std::fs::read(RestoreJournal::path_in(&site)).unwrap(),
            before
        );
    }

    #[test]
    fn backup_dir_and_source_zip_are_optional_and_validated() {
        let (_dir, site) = site();
        let mut journal = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        journal.backup_dir = Some("backup-20261208-093015".to_string());
        journal.source_zip = Some("/backups/grain.zip".to_string());
        write_journal(&site, &journal).unwrap();
        let reloaded = read_journal(&site).unwrap().unwrap();
        assert_eq!(
            reloaded.backup_dir.as_deref(),
            Some("backup-20261208-093015")
        );
        assert_eq!(reloaded.source_zip.as_deref(), Some("/backups/grain.zip"));

        journal.backup_dir = Some("../escape".to_string());
        let error = journal.validate().unwrap_err();
        assert_eq!(error.reason(), Some(RESTORE_SITE_INVALID_REASON));
    }

    #[test]
    fn corrupt_and_future_journals_are_reported() {
        let (_dir, site) = site();
        assert!(read_journal(&site).unwrap().is_none(), "missing journal");

        std::fs::write(RestoreJournal::path_in(&site), b"{ not json").unwrap();
        let error = read_journal(&site).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(error.reason(), Some(RESTORE_SITE_INVALID_REASON));

        let mut future = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        future.v = 2;
        write_journal(&site, &future).unwrap_err();
        std::fs::write(
            RestoreJournal::path_in(&site),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();
        let error = read_journal(&site).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Unsupported);

        let mut wrong_id = RestoreJournal::new_at("not-hex", MODE_REPLACE, counts(), CREATED);
        wrong_id.restore_id = "not-hex".to_string();
        assert!(write_journal(&site, &wrong_id).is_err());
    }

    /// Atomic-write interruption simulation: the next rename fails, so the
    /// on-disk journal keeps the previous phase (no half-written file and no
    /// leftover temp file); the in-memory phase is ahead, which is safe because
    /// callers only act after a successful write and recovery reads the disk.
    #[test]
    fn interrupted_atomic_write_keeps_the_previous_durable_phase() {
        let (_dir, site) = site();
        let mut journal = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        write_journal(&site, &journal).unwrap();
        let before = std::fs::read(RestoreJournal::path_in(&site)).unwrap();

        crate::platform::fail_next_replace();
        let error = advance_journal(&site, &mut journal, JournalPhase::Validated).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(
            journal.phase,
            JournalPhase::Validated,
            "in-memory phase advanced only after a successful write in the caller contract"
        );
        assert_eq!(
            std::fs::read(RestoreJournal::path_in(&site)).unwrap(),
            before,
            "on-disk phase must stay the previous durable value"
        );
        assert_eq!(
            std::fs::read_dir(&site).unwrap().count(),
            1,
            "no temporary residue after a failed atomic write"
        );

        // A retry without injection converges.
        advance_journal(&site, &mut journal, JournalPhase::Validated).unwrap();
        assert_eq!(
            read_journal(&site).unwrap().unwrap().phase,
            JournalPhase::Validated
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_fsync_failure_is_an_io_error_with_the_documented_reason() {
        let (_dir, site) = site();
        let mut journal = RestoreJournal::new_at(RESTORE_ID, MODE_REPLACE, counts(), CREATED);
        write_journal(&site, &journal).unwrap();
        crate::platform::fail_next_dir_fsync();
        let error = advance_journal(&site, &mut journal, JournalPhase::Validated).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(
            error.reason(),
            Some(crate::platform::DIR_FSYNC_FAILED_REASON)
        );
        // The rename already published the new bytes (§5.11 power-loss window).
        assert_eq!(
            read_journal(&site).unwrap().unwrap().phase,
            JournalPhase::Validated
        );
    }
}
