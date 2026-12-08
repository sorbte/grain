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
//!   `--yes` overwrite + stale part cleanup, disk-full pre-check, pin release.
//!
//! Import/restore (`grain backup import`, `--offline`, `--curate`) belongs to
//! `p2-backup-restore` and is intentionally absent here.

mod export;
mod limits;
mod manifest;
mod plan;
mod snapshot;
mod zip_writer;

#[cfg(test)]
mod tests;

pub use export::{BackupExportRequest, BackupExportResult};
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
