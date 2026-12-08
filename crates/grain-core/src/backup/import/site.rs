//! Restore-site naming and replace snapshot directories
//! (`docs/architecture.md` §5.10/§5.13/§6.8; OpenSpec change
//! `p2-backup-restore`, tasks 2.5 + 3.4).
//!
//! ## Restore sites (task 2.5)
//!
//! `restoreId` is the manifest `backupId` (32 lowercase hex), and the site lives
//! in `.grain/backup-restore/<restoreId>/` (`layout.backup_dir()`). When a site
//! with the same name already exists:
//!
//! - **incomplete** (journal phase not `completed`/`rolled-back`, a
//!   `curation-pending.json` site, a corrupt journal, or an unexpected file) →
//!   `E_CONFLICT` (`restore_site_conflict`) pointing at the site; nothing is
//!   overwritten;
//! - **completed** → the new site gets a `-2`, `-3`, … suffix; the manifest
//!   `backupId` never changes, only the directory name does.
//!
//! ## Replace snapshot directories (task 3.4)
//!
//! A replace moves the old `notes/`/`secrets/` into `.grain/backup-<ts>/` where
//! `<ts>` is the UTC stamp `YYYYMMDD-HHMMSS`; a name collision appends `-2`,
//! `-3`, … and never overwrites an existing directory. After a successful
//! replace the directory contains `marker.json` v1
//! (`{v,restoreId,completedAt,counts:{notes,secrets},sourceZip}`). These
//! directories hold the only copy of the old data: **nothing in this module
//! deletes them** (manual confirmation only).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::DataDir;
use crate::platform;

use super::journal::{read_journal, RestoreJournal};
use super::manifest::is_lower_hex;
use super::{CURATION_PENDING_FILE_NAME, RESTORE_ID_HEX_LEN, RESTORE_SITE_DIR_NAME};

/// First suffix used when the canonical restore-site name is taken (`-2`).
const SUFFIX_START: u32 = 2;
/// Upper bound for name suffixes so a hostile/looping filesystem cannot make the
/// name allocator spin forever.
const MAX_SUFFIX: u32 = 999;
/// `backup-<ts>` directory prefix under `.grain/` (`§5.10`).
pub const BACKUP_SNAPSHOT_PREFIX: &str = "backup-";
/// UTC stamp format of a `backup-<ts>` directory (`design D4`).
pub const BACKUP_SNAPSHOT_STAMP_FORMAT: &str = "%Y%m%d-%H%M%S";
/// Replace marker file inside `backup-<ts>/` (`§5.13`).
pub const MARKER_FILE_NAME: &str = "marker.json";
/// `marker.json` format version (`§5.13`).
pub const MARKER_VERSION: u32 = 1;

/// `counts` object of `marker.json`: only the two content domains (`§5.13`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerCounts {
    pub notes: u64,
    pub secrets: u64,
}

/// `backup-<ts>/marker.json` v1 (`§5.13`): proof that this directory holds the
/// pre-replace data of the named restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceMarker {
    pub v: u32,
    pub restore_id: String,
    pub completed_at: String,
    pub counts: MarkerCounts,
    pub source_zip: String,
}

impl ReplaceMarker {
    /// Build a v1 marker; the caller owns `restore_id`/`counts` from the journal
    /// and `source_zip` from the import request.
    pub fn new(
        restore_id: impl Into<String>,
        completed_at: impl Into<String>,
        counts: MarkerCounts,
        source_zip: impl Into<String>,
    ) -> Self {
        Self {
            v: MARKER_VERSION,
            restore_id: restore_id.into(),
            completed_at: completed_at.into(),
            counts,
            source_zip: source_zip.into(),
        }
    }

    /// Validate the documented v1 shape before writing.
    pub fn validate(&self) -> Result<()> {
        if self.v > MARKER_VERSION {
            return Err(GrainError::unsupported(format!(
                "marker.json 版本 {} 高于当前支持的 v{MARKER_VERSION}",
                self.v
            )));
        }
        if self.v != MARKER_VERSION {
            return Err(site_invalid(format!(
                "marker.json v 必须是 {MARKER_VERSION}，实际 {}",
                self.v
            )));
        }
        if !is_lower_hex(&self.restore_id, RESTORE_ID_HEX_LEN) {
            return Err(site_invalid(format!(
                "marker.json restoreId 必须是 {RESTORE_ID_HEX_LEN} 个十六进制字符（小写）"
            )));
        }
        if self.completed_at.trim().is_empty() {
            return Err(site_invalid("marker.json completedAt 不能为空"));
        }
        if self.source_zip.trim().is_empty() {
            return Err(site_invalid("marker.json sourceZip 不能为空"));
        }
        Ok(())
    }
}

/// Where one restore site lives (`§5.10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreSite {
    name: String,
    restore_id: String,
    path: PathBuf,
}

impl RestoreSite {
    /// Rebuild a site handle from an existing directory (resume/cleanup paths
    /// locate the site by scanning `backup-restore/`; the directory name may
    /// carry a `-N` suffix).
    pub(super) fn from_directory(path: PathBuf, restore_id: &str) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| restore_id.to_string());
        Self {
            name,
            restore_id: restore_id.to_string(),
            path,
        }
    }

    /// Directory name under `backup-restore/` (may carry a `-2` suffix).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Manifest `backupId` (never carries the directory suffix).
    pub fn restore_id(&self) -> &str {
        &self.restore_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn journal_path(&self) -> PathBuf {
        self.path.join(super::JOURNAL_FILE_NAME)
    }

    pub fn curation_pending_path(&self) -> PathBuf {
        self.path.join(CURATION_PENDING_FILE_NAME)
    }

    /// Extracted package content root (`<site>/data/`, design D2).
    pub fn data_path(&self) -> PathBuf {
        self.path.join("data")
    }
}

/// State of one existing restore-site directory (`§5.10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteState {
    /// Nothing exists at the path.
    Missing,
    /// Occupied by an unfinished (or unidentifiable) site: conflicts.
    Incomplete,
    /// A finished site whose journal says `completed`/`rolled-back`.
    Completed,
}

/// Classify an existing restore-site directory.
///
/// A `curation-pending.json` site is a legitimate pending scene and therefore
/// "incomplete" for naming purposes (a second import of the same package must
/// not stomp it). Anything unexpected (corrupt journal, foreign file, symlink)
/// is conservatively treated as incomplete: the allocator never reuses it.
pub fn site_state(site_dir: &Path) -> Result<SiteState> {
    match fs::symlink_metadata(site_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SiteState::Missing)
        }
        Err(error) => return Err(site_io(format!("读取 restore 现场状态失败：{error}"))),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Ok(SiteState::Incomplete);
            }
        }
    }
    if site_dir.join(CURATION_PENDING_FILE_NAME).is_file() {
        return Ok(SiteState::Incomplete);
    }
    match read_journal(site_dir) {
        Ok(Some(journal)) if journal.phase.is_terminal() => Ok(SiteState::Completed),
        _ => Ok(SiteState::Incomplete),
    }
}

/// Derive `restoreId` from the package manifest `backupId` (`§6.8`).
pub fn restore_id_for(package: &super::BackupPackage) -> &str {
    package.backup_id()
}

/// Plan the restore-site name for `backup_id` without touching the filesystem
/// beyond existence checks (`§5.10`).
pub fn plan_restore_site(data_dir: &DataDir, backup_id: &str) -> Result<RestoreSite> {
    validate_restore_id(backup_id)?;
    let root = data_dir.backup_dir();
    let mut name = backup_id.to_string();
    let mut suffix = SUFFIX_START;
    loop {
        let path = root.join(&name);
        match site_state(&path)? {
            SiteState::Missing => {
                return Ok(RestoreSite {
                    name,
                    restore_id: backup_id.to_string(),
                    path,
                })
            }
            SiteState::Incomplete => {
                let name = name.clone();
                return Err(site_conflict(format!(
                    "restore 现场 {RESTORE_SITE_DIR_NAME}/{name} 已存在且未完成\
                     （journal 相位不是 completed/rolled-back，或存在 curation-pending.json）；\
                     请先用 --resume 完成/清理该现场，不得覆盖"
                ))
                .with_context(ErrorContext {
                    path: Some(format!("{RESTORE_SITE_DIR_NAME}/{name}")),
                    reason: Some(super::RESTORE_SITE_CONFLICT_REASON.to_string()),
                    ..Default::default()
                }));
            }
            SiteState::Completed => {
                if suffix > MAX_SUFFIX {
                    return Err(site_io(format!(
                        "restore 现场同名后缀已耗尽（{RESTORE_SITE_DIR_NAME}/{backup_id} 至 -{MAX_SUFFIX}）；\
                         请先清理已完成的现场"
                    )));
                }
                name = format!("{backup_id}-{suffix}");
                suffix += 1;
            }
        }
    }
}

/// Plan and create a fresh restore site (`create_dir`, never reuse an existing
/// directory). The caller writes the `staging` journal next (task 3.1).
pub fn create_restore_site(data_dir: &DataDir, backup_id: &str) -> Result<RestoreSite> {
    let site = plan_restore_site(data_dir, backup_id)?;
    match fs::create_dir(site.path()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(site_conflict(format!(
                "restore 现场 {RESTORE_SITE_DIR_NAME}/{} 在规划后被占用；请重试",
                site.name()
            ))
            .with_context(ErrorContext {
                path: Some(format!("{RESTORE_SITE_DIR_NAME}/{}", site.name())),
                reason: Some(super::RESTORE_SITE_CONFLICT_REASON.to_string()),
                ..Default::default()
            }))
        }
        Err(error) => return Err(site_io(format!("创建 restore 现场目录失败：{error}"))),
    }
    platform::persist_parent_after_rename(&site.path)?;
    Ok(site)
}

/// Remove one restore site (`§5.10` cleanup: only `.grain/backup-restore/<id>/`,
/// never user data). A missing site is already clean.
pub fn remove_restore_site(site_dir: &Path) -> Result<()> {
    match fs::remove_dir_all(site_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(site_io(format!(
            "清理 restore 现场失败（{}）：{error}；保留现场以便人工检查",
            site_dir.file_name().unwrap_or_default().to_string_lossy()
        ))),
    }
}

/// Every candidate restore-site directory under `backup-restore/` (startup
/// recovery scan, `§6.13` step 4). Symlinks are reported as entries too; the
/// caller must never follow them into user data.
pub fn restore_site_dirs(data_dir: &DataDir) -> Result<Vec<PathBuf>> {
    let root = data_dir.backup_dir();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(site_io(format!("扫描 restore 现场目录失败：{error}"))),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| site_io(format!("读取 restore 现场目录失败：{error}")))?;
        dirs.push(entry.path());
    }
    dirs.sort();
    Ok(dirs)
}

/// One allocated `.grain/backup-<ts>/` directory (`§5.10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSnapshotDir {
    name: String,
    path: PathBuf,
}

impl BackupSnapshotDir {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn marker_path(&self) -> PathBuf {
        self.path.join(MARKER_FILE_NAME)
    }

    /// Create the directory. Never overwrites: an existing entry is a conflict
    /// (the allocator already skipped existing names; a race is rejected).
    pub fn create(&self) -> Result<()> {
        match fs::create_dir(&self.path) {
            Ok(()) => platform::persist_parent_after_rename(&self.path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
                GrainError::conflict(format!("backup-<ts> 目录已存在，拒绝覆盖：{}", self.name)),
            ),
            Err(error) => Err(site_io(format!("创建 backup-<ts> 目录失败：{error}"))),
        }
    }
}

/// Allocate the next free `.grain/backup-<ts>/` name for `now` (no directory is
/// created; a name collision appends `-2`, `-3`, …, never overwriting).
pub fn allocate_backup_snapshot_at(
    data_dir: &DataDir,
    now: DateTime<Utc>,
) -> Result<BackupSnapshotDir> {
    let stamp = now.format(BACKUP_SNAPSHOT_STAMP_FORMAT).to_string();
    let mut suffix = SUFFIX_START;
    let mut name = format!("{BACKUP_SNAPSHOT_PREFIX}{stamp}");
    loop {
        let path = data_dir.grain_dir().join(&name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BackupSnapshotDir { name, path })
            }
            Err(error) => return Err(site_io(format!("读取 backup-<ts> 目录状态失败：{error}"))),
            Ok(_) => {
                if suffix > MAX_SUFFIX {
                    return Err(site_io(format!(
                        "backup-<ts> 同名后缀已耗尽（{name} 至 -{MAX_SUFFIX}）；请人工清理旧的备份目录"
                    )));
                }
                name = format!("{BACKUP_SNAPSHOT_PREFIX}{stamp}-{suffix}");
                suffix += 1;
            }
        }
    }
}

/// Allocate the next free `.grain/backup-<ts>/` name using the current UTC time.
pub fn allocate_backup_snapshot(data_dir: &DataDir) -> Result<BackupSnapshotDir> {
    allocate_backup_snapshot_at(data_dir, Utc::now())
}

/// Resolve `.grain/<name>` from a validated `backup-<ts>` name.
pub fn backup_snapshot_path(data_dir: &DataDir, name: &str) -> Result<PathBuf> {
    if !is_backup_snapshot_name(name) {
        return Err(site_invalid(format!(
            "backup-<ts> 目录名非法：{name:?}（必须是 backup-YYYYMMDD-HHMMSS 或带 -N 后缀）"
        )));
    }
    Ok(data_dir.grain_dir().join(name))
}

/// Resolve an existing (or planned) `.grain/backup-<ts>/` directory by name.
pub fn backup_snapshot_from_name(data_dir: &DataDir, name: &str) -> Result<BackupSnapshotDir> {
    Ok(BackupSnapshotDir {
        name: name.to_string(),
        path: backup_snapshot_path(data_dir, name)?,
    })
}

/// `backup-YYYYMMDD-HHMMSS` with an optional `-<N>` suffix.
pub fn is_backup_snapshot_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(BACKUP_SNAPSHOT_PREFIX) else {
        return false;
    };
    let (stamp, suffix) = match rest.split_once('-').filter(|(stamp, _)| {
        // `YYYYMMDD-HHMMSS` has exactly one dash, so a second dash starts the
        // optional suffix only after the 15-byte stamp is complete.
        stamp.len() == 8
    }) {
        Some((stamp, suffix)) => (stamp, Some(suffix)),
        None => (rest, None),
    };
    if stamp.len() != 8 || !stamp.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Some(suffix) = suffix else {
        return false;
    };
    // `rest` is `YYYYMMDD-HHMMSS[-N]`; validate the time part and optional number.
    let (time, number) = match suffix.split_once('-') {
        Some((time, number)) => (time, Some(number)),
        None => (suffix, None),
    };
    if time.len() != 6 || !time.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match number {
        None => true,
        Some(number) => {
            !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && !number.starts_with('0')
        }
    }
}

/// `backup-<ts>/` directories created by an interrupted replace: present, no
/// `marker.json`. Used as a fallback association for journals written before the
/// `backupDir` field existed (and by `doctor`-style inspections).
pub fn incomplete_backup_snapshots(data_dir: &DataDir) -> Result<Vec<BackupSnapshotDir>> {
    let entries = match fs::read_dir(data_dir.grain_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(site_io(format!("扫描 .grain 目录失败：{error}"))),
    };
    let mut snapshots = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| site_io(format!("读取 .grain 目录失败：{error}")))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_backup_snapshot_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        if !path.join(MARKER_FILE_NAME).is_file() {
            snapshots.push(BackupSnapshotDir { name, path });
        }
    }
    snapshots.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(snapshots)
}

/// Atomically write `backup-<ts>/marker.json` v1 (`§5.13`).
pub fn write_replace_marker(snapshot: &BackupSnapshotDir, marker: &ReplaceMarker) -> Result<()> {
    marker.validate()?;
    let bytes = serde_json::to_vec(marker)
        .map_err(|error| site_invalid(format!("marker.json 序列化失败：{error}")))?;
    platform::atomic_write(&snapshot.marker_path(), &bytes)
}

/// Read `backup-<ts>/marker.json`; a missing marker means "not a finished
/// replace backup" (`Ok(None)`), corruption is `E_IO`/`site_invalid`.
pub fn read_replace_marker(snapshot: &BackupSnapshotDir) -> Result<Option<ReplaceMarker>> {
    let path = snapshot.marker_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(site_invalid(format!("读取 marker.json 失败：{error}"))),
    };
    let marker: ReplaceMarker = serde_json::from_slice(&bytes)
        .map_err(|error| site_invalid(format!("marker.json 解析失败（v1 结构非法）：{error}")))?;
    marker.validate()?;
    Ok(Some(marker))
}

/// Convenience: `marker.counts` from a restore journal (`§5.13`).
pub fn marker_counts(journal: &RestoreJournal) -> MarkerCounts {
    MarkerCounts {
        notes: journal.counts.notes,
        secrets: journal.counts.secrets,
    }
}

fn validate_restore_id(backup_id: &str) -> Result<()> {
    if !is_lower_hex(backup_id, RESTORE_ID_HEX_LEN) {
        return Err(super::manifest_invalid(format!(
            "restoreId 必须是 {RESTORE_ID_HEX_LEN} 个十六进制字符（小写），实际 {backup_id:?}"
        )));
    }
    Ok(())
}

fn site_conflict(message: impl Into<String>) -> GrainError {
    GrainError::conflict(message).with_reason(super::RESTORE_SITE_CONFLICT_REASON)
}

fn site_io(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(super::RESTORE_SITE_IO_REASON, message)
}

fn site_invalid(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(super::RESTORE_SITE_INVALID_REASON, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::import::journal::{write_journal, RestoreJournal};
    use crate::backup::BackupCounts;
    use tempfile::tempdir;

    const BACKUP_ID: &str = "0123456789abcdef0123456789abcdef";

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data
    }

    fn counts() -> BackupCounts {
        BackupCounts {
            notes: 2,
            secrets: 1,
            files: 3,
        }
    }

    fn staging_journal(restore_id: &str) -> RestoreJournal {
        RestoreJournal::new_at(
            restore_id,
            super::super::journal::MODE_REPLACE,
            counts(),
            "2026-12-08T00:00:00.000Z",
        )
    }

    fn write_phase(site: &Path, restore_id: &str, phase: super::super::JournalPhase) {
        let mut journal = staging_journal(restore_id);
        journal.phase = phase;
        write_journal(site, &journal).unwrap();
    }

    // -----------------------------------------------------------------------
    // Task 2.5: restoreId derivation + three naming scenarios
    // -----------------------------------------------------------------------

    #[test]
    fn restore_id_is_the_manifest_backup_id() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let site = plan_restore_site(&data, BACKUP_ID).unwrap();
        assert_eq!(site.restore_id(), BACKUP_ID);
        assert_eq!(site.name(), BACKUP_ID, "首次导入使用裸 restoreId");
        assert_eq!(site.path(), data.backup_dir().join(BACKUP_ID));
        assert_eq!(
            site.path().parent().unwrap().file_name().unwrap(),
            RESTORE_SITE_DIR_NAME
        );
    }

    #[test]
    fn a_missing_name_is_free_and_an_incomplete_same_name_conflicts() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let site = create_restore_site(&data, BACKUP_ID).unwrap();
        write_phase(site.path(), BACKUP_ID, super::super::JournalPhase::Staging);

        let error = plan_restore_site(&data, BACKUP_ID).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        assert_eq!(
            error.reason(),
            Some(super::super::RESTORE_SITE_CONFLICT_REASON)
        );
        assert!(
            error.message.contains(BACKUP_ID),
            "冲突必须指出现场：{error}"
        );
        assert_eq!(
            error.context().and_then(|context| context.path.as_deref()),
            Some("backup-restore/0123456789abcdef0123456789abcdef"),
            "冲突必须带出现场相对路径"
        );
        assert!(site.path().is_dir(), "冲突不得删除/覆盖现场");
    }

    #[test]
    fn curation_pending_site_also_conflicts_even_without_journal() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let site = create_restore_site(&data, BACKUP_ID).unwrap();
        fs::write(
            site.curation_pending_path(),
            br#"{"v":1,"restoreId":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        let error = plan_restore_site(&data, BACKUP_ID).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        assert_eq!(
            error.reason(),
            Some(super::super::RESTORE_SITE_CONFLICT_REASON)
        );
    }

    #[test]
    fn a_completed_same_name_gets_the_next_free_suffix() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let first = create_restore_site(&data, BACKUP_ID).unwrap();
        write_phase(
            first.path(),
            BACKUP_ID,
            super::super::JournalPhase::Completed,
        );

        let second = create_restore_site(&data, BACKUP_ID).unwrap();
        assert_eq!(second.name(), format!("{BACKUP_ID}-2"));
        assert_eq!(second.restore_id(), BACKUP_ID, "清单 backupId 不变");
        write_phase(
            second.path(),
            BACKUP_ID,
            super::super::JournalPhase::Completed,
        );

        let third = plan_restore_site(&data, BACKUP_ID).unwrap();
        assert_eq!(third.name(), format!("{BACKUP_ID}-3"));
        assert_eq!(third.restore_id(), BACKUP_ID);
        assert_eq!(
            fs::read_dir(data.backup_dir()).unwrap().count(),
            2,
            "规划不得创建目录；只有前两次创建的现场存在"
        );
    }

    #[test]
    fn rolled_back_site_is_also_finished() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let first = create_restore_site(&data, BACKUP_ID).unwrap();
        write_phase(
            first.path(),
            BACKUP_ID,
            super::super::JournalPhase::RolledBack,
        );
        let next = plan_restore_site(&data, BACKUP_ID).unwrap();
        assert_eq!(next.name(), format!("{BACKUP_ID}-2"));
    }

    #[test]
    fn corrupt_journal_counts_as_incomplete() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let site = create_restore_site(&data, BACKUP_ID).unwrap();
        fs::write(site.journal_path(), b"{ broken").unwrap();
        let error = plan_restore_site(&data, BACKUP_ID).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
    }

    #[test]
    fn invalid_backup_id_is_rejected_before_touching_the_filesystem() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        for backup_id in ["", "xyz", &"AB".repeat(16), &"ab".repeat(15)] {
            let error = plan_restore_site(&data, backup_id).unwrap_err();
            assert_eq!(error.reason(), Some(super::super::MANIFEST_INVALID_REASON));
        }
        assert!(!data
            .backup_dir()
            .read_dir()
            .map(|mut i| i.next().is_some())
            .unwrap_or(false));
    }

    // -----------------------------------------------------------------------
    // Task 3.4: marker.json + backup-<ts> naming, collisions never overwritten
    // -----------------------------------------------------------------------

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-08T09:30:15.000Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn backup_snapshot_names_use_the_utc_stamp_and_suffix_on_collision() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let first = allocate_backup_snapshot_at(&data, now()).unwrap();
        assert_eq!(first.name(), "backup-20261208-093015");
        assert_eq!(first.path(), data.grain_dir().join(first.name()));
        first.create().unwrap();
        assert!(first.path().is_dir());

        let second = allocate_backup_snapshot_at(&data, now()).unwrap();
        assert_eq!(second.name(), "backup-20261208-093015-2");
        second.create().unwrap();
        let third = allocate_backup_snapshot_at(&data, now()).unwrap();
        assert_eq!(third.name(), "backup-20261208-093015-3");
        // Existing directories are never touched by allocation.
        assert!(first.path().is_dir() && second.path().is_dir());
        assert!(!third.path().exists());
    }

    #[test]
    fn backup_snapshot_name_matrix() {
        for name in [
            "backup-20261208-093015",
            "backup-20261208-093015-2",
            "backup-20261208-093015-12",
        ] {
            assert!(is_backup_snapshot_name(name), "{name}");
        }
        for name in [
            "backup-",
            "backup-20261208",
            "backup-20261208-0930",
            "backup-20261208-093015-0",
            "backup-20261208-093015-",
            "backup-x",
            "backup-20261208-093015x",
            "authority-corrupt-20261208-093015",
            "../backup-20261208-093015",
        ] {
            assert!(!is_backup_snapshot_name(name), "{name}");
        }
        assert!(backup_snapshot_path(
            &DataDir::resolve_with(Some(tempdir().unwrap().path()), None, None).unwrap(),
            "../escape"
        )
        .is_err());
    }

    #[test]
    fn marker_round_trips_and_validates_v1_shape() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let snapshot = allocate_backup_snapshot_at(&data, now()).unwrap();
        snapshot.create().unwrap();
        let marker = ReplaceMarker::new(
            BACKUP_ID,
            "2026-12-08T09:31:00.000Z",
            MarkerCounts {
                notes: 2,
                secrets: 1,
            },
            "/tmp/backup.zip",
        );
        assert!(
            read_replace_marker(&snapshot).unwrap().is_none(),
            "未见 marker"
        );
        write_replace_marker(&snapshot, &marker).unwrap();
        let bytes = fs::read(snapshot.marker_path()).unwrap();
        let expected = serde_json::to_vec(&marker).unwrap();
        assert_eq!(bytes, expected, "marker.json 为固定字段顺序的紧凑 JSON");
        assert_eq!(
            read_replace_marker(&snapshot).unwrap(),
            Some(marker.clone())
        );

        // A future version is refused instead of silently accepted.
        let mut future = marker.clone();
        future.v = 2;
        assert_eq!(
            future.validate().unwrap_err().code,
            crate::error::ErrorCode::Unsupported
        );
        // Corrupt marker is reported, not treated as "no marker".
        fs::write(snapshot.marker_path(), b"{").unwrap();
        assert_eq!(
            read_replace_marker(&snapshot).unwrap_err().reason(),
            Some(super::super::RESTORE_SITE_INVALID_REASON)
        );
    }

    #[test]
    fn only_unmarked_backup_dirs_count_as_incomplete() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let finished = allocate_backup_snapshot_at(&data, now()).unwrap();
        finished.create().unwrap();
        write_replace_marker(
            &finished,
            &ReplaceMarker::new(
                BACKUP_ID,
                "2026-12-08T09:31:00.000Z",
                MarkerCounts::default(),
                "b.zip",
            ),
        )
        .unwrap();
        let interrupted = allocate_backup_snapshot_at(&data, now()).unwrap();
        interrupted.create().unwrap();
        // Unrelated directories are ignored.
        fs::create_dir_all(data.grain_dir().join("backup-not-a-stamp")).unwrap();
        fs::create_dir_all(data.grain_dir().join("authority")).unwrap();

        let incomplete = incomplete_backup_snapshots(&data).unwrap();
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].name(), interrupted.name());
    }

    #[test]
    fn marker_counts_come_from_the_journal_without_the_files_field() {
        let journal = staging_journal(BACKUP_ID);
        let counts = marker_counts(&journal);
        assert_eq!(counts.notes, 2);
        assert_eq!(counts.secrets, 1);
        let json = serde_json::to_value(counts).unwrap();
        assert_eq!(json, serde_json::json!({"notes": 2, "secrets": 1}));
    }
}
