//! Backup package writer: the production side of the backup package contract
//! (`docs/architecture.md` §6.8, §5.13; OpenSpec change `p2-backup-export`).
//!
//! The module is split so the write lock window can stay milliseconds long:
//!
//! - [`snapshot`]: take the authoritative snapshot under the writer
//!   serialization (read `files` rows, enumerate/hash `secrets/.vault/**`,
//!   register snapshot pins) — the only phase that must not race a mutation;
//! - [`plan`]: single-package vs split-package decision and volume planning from
//!   the snapshot bytes (all limits checked before any file is created);
//! - [`manifest`]: `manifest.json` / `backup.json` / `authority.json` v1;
//! - [`zip_writer`]: deterministic streaming zip part writer (fixed entry order,
//!   mtime, permissions, `System::Unix`, fixed DEFLATE level, optional Zip64);
//! - [`export`]: `Engine::export_backup` / `backup_snapshot` /
//!   `export_backup_from_snapshot`, temp file + fsync + atomic replacement,
//!   `--yes` overwrite + stale part cleanup, disk-full pre-check, pin release;
//! - [`import`]: package reader and strict validator for `grain backup import`
//!   (`p2-backup-restore` tasks 2.1–2.6, 3.1/3.4, 6.1/6.2), the merge writer
//!   (tasks 4.1–4.5: conflict pre-check, `ours`/`theirs`/`keep-both`,
//!   provenance, secrets ciphertext import, vault consistency), the replace
//!   writer/rollback (5.1–5.5), the two-phase curation writer (7.1–7.4) and the
//!   `--offline` exclusive session (8.1–8.4).
//!
//! The replace writer, the two-phase curation writer and the exclusive offline
//! session live in [`import`] (stages C–E of `p2-backup-restore`).

mod export;
mod import;
mod limits;
mod manifest;
mod plan;
mod snapshot;
mod zip_writer;

#[cfg(test)]
mod tests;

pub use export::{BackupExportRequest, BackupExportResult};
/// Stage-A/B import `data.context.reason` set (`§7.5`); the export-side set
/// stays [`REASONS`] so the two surfaces stay separately single-sourced.
pub use import::REASONS as IMPORT_REASONS;
pub use import::{
    advance_journal, allocate_authority_quarantine, allocate_backup_snapshot,
    allocate_backup_snapshot_at, apply_vault_adoption, backup_snapshot_from_name,
    backup_snapshot_path, create_restore_site, find_pending_site, incomplete_backup_snapshots,
    is_backup_snapshot_name, marker_counts, plan_restore_site, plan_vault_adoption, read_curation,
    read_curation_pending, read_journal, read_replace_marker, remove_restore_site, restore_id_for,
    restore_site_dirs, site_state, source_set_sha256, validate_package_secret_shells,
    validate_package_vault, write_curation_pending, write_journal, write_replace_marker,
    BackupPackage, BackupSnapshotDir, ConflictPolicy, Curation, CurationDecision, CurationItem,
    CurationPending, CurationSecretItem, ExtractedPackage, ImportLimits, ImportMode, ImportRequest,
    ImportResult, JournalPhase, MarkerCounts, MergeCounts, MergeOutcome, OfflineSession,
    PackageFile, PackageKind, PackageSecretShell, PackageVault, ReplaceMarker, ReplaceOutcome,
    RestoreJournal, RestoreSite, SiteState, VaultAdoptionOutcome, VaultAdoptionPlan,
    AUTHORITY_CORRUPT_PREFIX, AUTHORITY_QUARANTINE_REASON, BACKUP_SNAPSHOT_PREFIX,
    BACKUP_SNAPSHOT_STAMP_FORMAT, CONFIRMATION_REQUIRED_REASON, CURATION_BINDING_REASON,
    CURATION_FILE_NAME, CURATION_INVALID_REASON, CURATION_PENDING_FILE_NAME,
    CURATION_PENDING_VERSION, CURATION_VERSION, CURATION_VERSION_REASON, IMPORT_PARAM_FIELDS,
    IMPORT_RESULT_FIELDS, JOURNAL_FILE_NAME, JOURNAL_VERSION, KEEP_BOTH_EXHAUSTED_REASON,
    MARKER_FILE_NAME, MARKER_VERSION, MERGE_CONFLICT_REASON, MODE_REPLACE, NOTE_INVALID_REASON,
    OFFLINE_VIA_IPC_REASON, PACKAGE_VAULT_RELATIVE, PROVENANCE_FIELD, PROVENANCE_SOURCE,
    RECOVERED_AUTHORITY_FIELD, RESTORE_ID_HEX_LEN, RESTORE_SITE_CONFLICT_REASON,
    RESTORE_SITE_DIR_NAME, RESTORE_SITE_INVALID_REASON, RESTORE_SITE_IO_REASON,
    RESUME_SITE_MISSING_REASON, SECRET_SHELL_INVALID_REASON, VAULT_CONFLICT_REASON,
    VAULT_INVALID_REASON, VAULT_MISMATCH_REASON,
};
/// Journal-driven replace rollback/roll-forward shared by the writer and
/// `recovery::run` step 4 (`§6.13`).
pub(crate) use import::{complete_replace_forward, rollback_replace_site};
pub use manifest::{BackupCounts, BackupPart};
pub use snapshot::BackupSnapshot;

/// `backup.json` / `manifest.json` `kind` value (`§5.13`).
pub const MANIFEST_KIND: &str = "backup";
/// Backup manifest format version (`§5.13`).
pub const MANIFEST_VERSION: u32 = 1;
/// `authority.json` format version (`§5.13`).
pub const AUTHORITY_FILE_VERSION: u32 = 1;
/// Single-package manifest file name (`§5.13`).
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
/// Split-package manifest file name (`§5.13`).
pub const BACKUP_FILE_NAME: &str = "backup.json";
/// Authority projection inside the package (`§5.13`).
pub const AUTHORITY_FILE_NAME: &str = "authority.json";
/// Split package volume name prefix (`part-0001.zip`, `§6.8`).
pub const PART_FILE_PREFIX: &str = "part-";
/// Split package volume name suffix.
pub const PART_FILE_SUFFIX: &str = ".zip";
/// Zip64 is enabled explicitly when the configured part limit needs it: a part
/// limit above `4 GiB − 1 MiB` can no longer fit in classic 32-bit offsets
/// (`§6.8`, design D3/D4).
pub const ZIP64_THRESHOLD_BYTES: u64 = (4 * 1024 * 1024 * 1024) - 1024 * 1024;
/// `settings.json` range minimum of `backup.partMaxBytes` (appendix A).
pub const MIN_PART_MAX_BYTES: u64 = 1024 * 1024;
/// `settings.json` range maximum of `backup.partMaxBytes` (appendix A).
pub const MAX_PART_MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum number of content files in one package (`§6.8`: 20000).
pub const MAX_CONTENT_FILES: u64 = 20_000;
/// Maximum uncompressed size of one content file (`§6.8`: 64 MiB).
pub const MAX_CONTENT_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum serialized size of `manifest.json` / `backup.json` (and the same cap
/// is applied defensively to `authority.json`) (`§6.8`: 8 MiB).
pub const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;

/// Stable `data.context.reason` for an existing target without `--yes`
/// (`§6.8`/§7.5).
pub const TARGET_EXISTS_REASON: &str = "target_exists";
/// Stable `data.context.reason` for a limit violation (`§6.8`/§7.5).
pub const SIZE_LIMIT_REASON: &str = "size_limit";
/// Stable `data.context.reason` for an object whose bytes no longer match the
/// authoritative `sha256` (`§5.5` object read path reused by the export).
pub const OBJECT_INTEGRITY_REASON: &str = "object_integrity";
/// Integrity reason for `secrets/.vault/**` bytes that changed between the
/// snapshot and the stream (`§6.8`).
pub const VAULT_INTEGRITY_REASON: &str = "vault_integrity";
/// Snapshot-phase read failure reason (never contains absolute host paths).
pub const SNAPSHOT_READ_REASON: &str = "backup_snapshot";
/// Output-target/`fs` boundary failure reason (paths are never echoed; §7.5).
pub const BACKUP_TARGET_REASON: &str = "backup_target";
/// Planning/metadata build failure reason (`§7.5`).
pub const BACKUP_PLAN_REASON: &str = "backup_plan";
/// Streaming write failure reason (non-disk-full) (`§7.5`).
pub const BACKUP_WRITE_REASON: &str = "backup_write";
/// Zip encoder failure reason (`§7.5`).
pub const BACKUP_ZIP_REASON: &str = "backup_zip";
/// A written volume exceeded its planned upper bound (an internal estimate
/// failure): the partial output is removed instead of shipping an oversized
/// part (design D4).
pub const PART_OVERFLOW_REASON: &str = "part_overflow";
/// Stale split-package volume deletion failed after a successful export.
pub const CLEANUP_FAILED_REASON: &str = "cleanup_failed";
/// `E_BUSY` reason when the snapshot cannot be taken because a maintenance
/// operation owns the writer (`§6.8`/§7.5; the daemon writer raises the same
/// reason for the same condition).
pub const MAINTENANCE_REASON: &str = "maintenance";

/// Every `data.context.reason` the backup export can emit (`§7.5`).
///
/// Single source for the reason surface: `backup::tests::
/// backup_reason_set_matches_architecture` asserts this set is exactly covered by
/// the `§7.5` backup paragraph and that every `io_reason`/`with_reason` literal
/// in the backup module belongs to it. Shared reasons are referenced through
/// their owning module constants instead of duplicated literals.
pub const REASONS: &[&str] = &[
    TARGET_EXISTS_REASON,
    SIZE_LIMIT_REASON,
    OBJECT_INTEGRITY_REASON,
    VAULT_INTEGRITY_REASON,
    SNAPSHOT_READ_REASON,
    BACKUP_TARGET_REASON,
    BACKUP_PLAN_REASON,
    BACKUP_WRITE_REASON,
    BACKUP_ZIP_REASON,
    PART_OVERFLOW_REASON,
    CLEANUP_FAILED_REASON,
    MAINTENANCE_REASON,
    crate::platform::DIR_FSYNC_FAILED_REASON,
    crate::storage::quota::DISK_FULL_REASON,
];
