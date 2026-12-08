//! Backup package reader and strict validator: the first half of
//! `grain backup import` (`docs/architecture.md` §6.8, §5.13; design D1/D2;
//! OpenSpec change `p2-backup-restore`, tasks 2.1–2.4).
//!
//! ## Boundary (stage A)
//!
//! The reader is deliberately usable without a data directory or an `Engine`:
//! it only reads the package, verifies it and writes extracted content into a
//! caller-provided directory. Nothing here touches the user's `notes/`,
//! `secrets/`, authority database or index, so every validation failure is
//! provably zero-change.
//!
//! 1. [`BackupPackage::open`] — manifest parsing/validation (task 2.1) and, for
//!    split packages, whole-volume `bytes`/sha256 verification plus the
//!    per-volume entry matrix (task 2.2). Split volumes are verified in
//!    `parts[]` (name-ascending) order **before** any extraction; the entry
//!    sets of all volumes must be non-overlapping and equal to the top-level
//!    `files[]` (plus `authority.json` in exactly the first volume).
//! 2. [`BackupPackage::extract_to`] — isolated extraction into `dir` (task 2.3)
//!    and strict post-extraction verification (task 2.4): path whitelist,
//!    zip-slip/symlink/absolute/backslash/NFC+casefold duplicate rejection, the
//!    documented limits, exact set equality with `files[]`, per-file
//!    sha256/bytes, and `authority.json` v1 consistency. A failed extraction
//!    removes the directory it created so no temporary residue survives.
//!
//! ## Stage B (tasks 2.5, 2.6, 3.1, 3.4, 6.1, 6.2)
//!
//! - [`site`] — `restoreId`/restore-site naming (incomplete name → `E_CONFLICT`,
//!   completed name → `-2` suffix), `.grain/backup-<ts>/` allocation (never
//!   overwrite) and `marker.json` v1;
//! - [`journal`] — `journal.json` v1 phases, validated transitions and
//!   atomic/fsynced phase persistence;
//! - [`secrets`] — structural validation of `secrets/*.md` ciphertext shells
//!   (no key parsing, no decryption);
//! - [`vault`] — package `secrets/.vault/**` validation and the three adoption
//!   paths (plus session invalidation).
//!
//! Stage B provides the site/journal/vault building blocks the writers consume;
//! stage C (tasks 4.1–4.5) adds the merge writer in [`merge`]; stage D (tasks
//! 5.1–5.5) adds the replace writer and the shared journal-driven
//! rollback/roll-forward algorithms in [`replace`]; stage E (tasks 7.1–7.4,
//! 8.1–8.4) adds the two-phase curation writer in [`curate`] and the exclusive
//! offline session in [`offline`]:
//!
//! - [`merge`] — full conflict pre-check (`same`/`new`/`diff`/`case-collision`)
//!   before the first write, `ours`/`theirs`/`keep-both` policies, the
//!   intent/authority/object write path with `written_by=import`, overwrite
//!   trash registration, §5.2 note validation + provenance injection, secrets
//!   ciphertext import, and the merge vault consistency/adoption pre-check.
//! - [`replace`] — `--mode replace` phase machine (`staging → validated →
//!   moving-aside → applying → rebuilding-index → completed`), whole-directory
//!   swap with bounded Windows retries, authority rebuild from the landed files
//!   (`written_by=import`, trash/intents/audit preserved), full index rebuild,
//!   the `--yes`/`confirm` guard (task 5.5), the free-space pre-check wiring
//!   (task 9.5) and **one** rollback/forward implementation shared with
//!   startup recovery. [`Engine::import_backup`] is the unified engine entry
//!   the 9.x CLI/IPC wiring calls.
//! - [`curate`] — `--curate` phase 1 (verify + pending site +
//!   `curation-pending.json`, no write lock) and `--resume` phase 2
//!   (`curation.json` schema/binding/site re-verification, `add`-never-conflict
//!   application through the shared merge write phase, cleanup).
//! - [`offline`] — `--offline` exclusive session: the same `daemon.lock` the
//!   daemon takes (`E_LOCKED` with the holder pid), corrupt-authority
//!   quarantine (`.grain/authority-corrupt-<ts>/` + `recoveredAuthority`) and
//!   merge/replace/curate/resume through the normal engine entry.

mod extract;
mod journal;
mod manifest;
mod merge;
mod package;
mod paths;
mod replace;
mod secrets;
mod site;
mod vault;

mod curate;
mod offline;
mod seam;

pub(crate) use seam::{
    curate_crash_seam, import_hold_seam, merge_crash_seam, replace_crash_seam, replace_fail_seam,
};

#[cfg(test)]
mod tests;

pub use curate::{
    find_pending_site, read_curation, read_curation_pending, write_curation_pending, Curation,
    CurationDecision, CurationItem, CurationPending, CurationSecretItem, CURATION_FILE_NAME,
    CURATION_PENDING_VERSION, CURATION_VERSION,
};
pub use extract::ExtractedPackage;
pub use journal::{
    advance_journal, read_journal, write_journal, JournalPhase, RestoreJournal, JOURNAL_VERSION,
    MODE_REPLACE,
};
pub use merge::{
    ConflictPolicy, MergeCounts, MergeOutcome, KEEP_BOTH_EXHAUSTED_REASON, MERGE_CONFLICT_REASON,
    NOTE_INVALID_REASON, PROVENANCE_FIELD, PROVENANCE_SOURCE, VAULT_MISMATCH_REASON,
};
pub use offline::{allocate_authority_quarantine, OfflineSession, AUTHORITY_QUARANTINE_REASON};
pub use package::{source_set_sha256, BackupPackage, PackageFile, PackageKind};
pub use replace::ReplaceOutcome;
/// Shared with `recovery::run` step 4 so the writer and startup recovery run one
/// rollback/roll-forward implementation (`§6.13`; task 5.4).
pub(crate) use replace::{complete_replace_forward, rollback_replace_site};
pub use secrets::{validate_package_secret_shells, PackageSecretShell};
pub use site::{
    allocate_backup_snapshot, allocate_backup_snapshot_at, backup_snapshot_from_name,
    backup_snapshot_path, create_restore_site, incomplete_backup_snapshots,
    is_backup_snapshot_name, marker_counts, plan_restore_site, read_replace_marker,
    remove_restore_site, restore_id_for, restore_site_dirs, site_state, write_replace_marker,
    BackupSnapshotDir, MarkerCounts, ReplaceMarker, RestoreSite, SiteState, BACKUP_SNAPSHOT_PREFIX,
    BACKUP_SNAPSHOT_STAMP_FORMAT, MARKER_FILE_NAME, MARKER_VERSION,
};
pub use vault::{
    apply_vault_adoption, plan_vault_adoption, validate_package_vault, PackageVault,
    VaultAdoptionOutcome, VaultAdoptionPlan, PACKAGE_VAULT_RELATIVE,
};

use crate::config::Settings;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Import mode (`§6.8`): `--mode merge` (default) or `--mode replace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Merge,
    Replace,
}

impl ImportMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ImportMode::Merge => "merge",
            ImportMode::Replace => "replace",
        }
    }

    /// Parse the `--mode`/IPC value (`merge`/`replace`, `§6.8`).
    pub fn parse(value: &str) -> crate::error::Result<Self> {
        match value {
            "merge" => Ok(ImportMode::Merge),
            "replace" => Ok(ImportMode::Replace),
            other => Err(crate::error::GrainError::invalid_field(
                "mode",
                format!("mode 只能是 merge|replace，实际 {other:?}（§6.8）"),
            )),
        }
    }
}

/// `backup.import` engine request (`§7.4`/design D1): one shape for the daemon
/// writer, the `--offline` CLI path and the engine tests.
///
/// `confirm` corresponds to CLI `--yes`/IPC `confirm:true`; `--mode replace`
/// without it returns `E_INVALID`/`confirmation_required` before any read or
/// write (task 5.5). `offline` is a CLI-only mode and therefore only advisory
/// here; `curate`/`resume` are wired by later tasks of the change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    /// `--from <zip|dir>`.
    pub from: Option<PathBuf>,
    /// `--resume <restoreId>` (curation phase).
    pub resume: Option<String>,
    pub mode: ImportMode,
    /// `--on-conflict` (merge only).
    pub on_conflict: Option<ConflictPolicy>,
    /// `--curate` (validation + pending scene only).
    pub curate: bool,
    /// `--offline` (CLI-only; the engine path is identical).
    pub offline: bool,
    /// `--yes`/IPC `confirm`.
    pub confirm: bool,
}

impl ImportRequest {
    /// A plain `backup import --from <path>` merge request.
    pub fn merge(from: impl Into<PathBuf>) -> Self {
        Self {
            from: Some(from.into()),
            resume: None,
            mode: ImportMode::Merge,
            on_conflict: None,
            curate: false,
            offline: false,
            confirm: false,
        }
    }

    /// A `backup import --mode replace --from <path>` request; pass
    /// `confirm = true` for `--yes` (the engine default is the zero-change
    /// rejection of task 5.5).
    pub fn replace(from: impl Into<PathBuf>, confirm: bool) -> Self {
        Self {
            from: Some(from.into()),
            resume: None,
            mode: ImportMode::Replace,
            on_conflict: None,
            curate: false,
            offline: false,
            confirm,
        }
    }
}

/// Result shape of `backup.import` (`§7.4`); 9.x CLI/IPC maps it to human/JSON
/// output and to the documented exit codes.
///
/// Wire shape (`§7.4`): `{restoreId,mode,counts,skipped?,curationPath?,awaiting,recoveredAuthority?}`.
/// `awaiting` is always present (`null` or `"curation"`); the three optional
/// fields are omitted when absent as documented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub restore_id: String,
    pub mode: ImportMode,
    /// Package content counts (`{notes,secrets,files}`), `§7.4`.
    pub counts: crate::backup::BackupCounts,
    /// Entries not written because they were identical or skipped by policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u64>,
    /// Curation path for `--curate` imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curation_path: Option<String>,
    /// `None` or `"curation"` (`§7.4`); serialized as `null` when absent.
    pub awaiting: Option<String>,
    /// Only `true` when `--offline` quarantined a corrupt authority database
    /// (`§6.8`); the replace/merge engine paths never set it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub recovered_authority: bool,
}

/// `serde` helper for the `recoveredAuthority?` field (`§7.4`: present only when
/// `--offline` quarantined a corrupt authority database).
fn is_false(value: &bool) -> bool {
    !*value
}

/// `backup-restore/` restore-site root under `.grain/` (`§5.10`); must match the
/// last component of [`crate::layout::DataDir::backup_dir`].
pub const RESTORE_SITE_DIR_NAME: &str = "backup-restore";
/// Restore journal file name inside a restore site (`§5.13`).
pub const JOURNAL_FILE_NAME: &str = "journal.json";
/// Pending-curation marker file name inside a restore site (`§5.13`).
pub const CURATION_PENDING_FILE_NAME: &str = "curation-pending.json";
/// `restoreId` is the manifest `backupId`: 32 lowercase hex characters (§6.8).
pub const RESTORE_ID_HEX_LEN: usize = 32;
/// A restore site with the same name is unfinished and must not be overwritten
/// (`E_CONFLICT`, §5.10).
pub const RESTORE_SITE_CONFLICT_REASON: &str = "restore_site_conflict";
/// Restore-site directory creation/cleanup/data-move failure (`E_IO`, §5.10).
pub const RESTORE_SITE_IO_REASON: &str = "restore_site";
/// Restore-site control file (`journal.json`, `marker.json`) corrupt or
/// unparsable (`E_IO`, §5.13).
pub const RESTORE_SITE_INVALID_REASON: &str = "site_invalid";
/// `journal.json` cannot be made durable (`E_IO`, §5.13/§6.13).
pub const JOURNAL_WRITE_REASON: &str = "journal_write";
/// Package `secrets/*.md` ciphertext shell structurally invalid
/// (`E_INVALID`, §6.8/design D3).
pub const SECRET_SHELL_INVALID_REASON: &str = "secret_shell_invalid";
/// Package `secrets/.vault/**` structurally invalid (`E_INVALID`, §5.13/§6.8).
pub const VAULT_INVALID_REASON: &str = "vault_invalid";
/// Merge package vault differs from the target `vaultId` (`E_CONFLICT`, §6.8).
pub const VAULT_CONFLICT_REASON: &str = "vault_conflict";
/// `--mode replace` (or IPC `confirm`) without explicit confirmation
/// (`E_INVALID`, §6.8/§7.4; task 5.5). The import entry answers this before
/// reading the package or writing anything.
pub const CONFIRMATION_REQUIRED_REASON: &str = "confirmation_required";
/// Quarantine directory prefix for a corrupt authority database during
/// `--offline` import (`§6.8`): `.grain/authority-corrupt-<ts>/`.
pub const AUTHORITY_CORRUPT_PREFIX: &str = "authority-corrupt-";
/// Import-result field reported when `--offline` quarantined a corrupt
/// authority database (`§6.8`/§7.4).
pub const RECOVERED_AUTHORITY_FIELD: &str = "recoveredAuthority";
/// `--resume <restoreId>` found no pending restore site (`E_NOT_FOUND`,
/// `§6.8`/§7.5; task 7.2).
pub const RESUME_SITE_MISSING_REASON: &str = "site_missing";
/// The daemon received `offline:true` for `backup.import` (`E_INVALID`,
/// `§6.8`/§7.4; task 9.1): `--offline` only exists in the CLI because it owns
/// the data-directory lock itself and never goes through IPC.
pub const OFFLINE_VIA_IPC_REASON: &str = "offline_required";
/// `curation.json` missing, unparsable, unsorted, or pointing outside the
/// package content set (`E_INVALID`, `§5.13`/§7.5; task 7.2).
pub const CURATION_INVALID_REASON: &str = "curation_invalid";
/// `curation.json` declares a format version above v1 (`E_UNSUPPORTED`,
/// `§5.12`/`§7.5`).
pub const CURATION_VERSION_REASON: &str = "curation_version";
/// `curation.json` parses but its `restoreId`/`packageSha256`/`sourceSetSha256`
/// binding does not match the pending site (`E_CONFLICT`, `§6.8`/§7.5; task
/// 7.2).
pub const CURATION_BINDING_REASON: &str = "curation_binding";
/// Wire names of the `backup.import` params (`§7.4`, registered by task 9.1).
pub const IMPORT_PARAM_FIELDS: &[&str] = &[
    "from",
    "resume",
    "mode",
    "onConflict",
    "curate",
    "offline",
    "confirm",
];
/// Wire names of the `backup.import` result (`§7.4`).
pub const IMPORT_RESULT_FIELDS: &[&str] = &[
    "restoreId",
    "mode",
    "counts",
    "skipped",
    "curationPath",
    "awaiting",
    "recoveredAuthority",
];

/// Every `data.context.reason` the stage-A package reader can emit (`§7.5`).
///
/// Single source for the import reason surface:
/// `backup::import::tests::import_reason_set_matches_architecture` asserts this
/// set is exactly covered by the `§7.5` backup-import paragraph and that every
/// `*_REASON` constant / inline `io_reason` literal in the module belongs to it.
/// Shared reasons are referenced through their owning module constants.
pub const REASONS: &[&str] = &[
    MANIFEST_INVALID_REASON,
    MANIFEST_VERSION_REASON,
    PATH_ESCAPE_REASON,
    PART_INTEGRITY_REASON,
    PACKAGE_INTEGRITY_REASON,
    PACKAGE_READ_REASON,
    PACKAGE_EXTRACT_REASON,
    RESTORE_SITE_CONFLICT_REASON,
    RESTORE_SITE_IO_REASON,
    RESTORE_SITE_INVALID_REASON,
    JOURNAL_WRITE_REASON,
    SECRET_SHELL_INVALID_REASON,
    VAULT_INVALID_REASON,
    VAULT_CONFLICT_REASON,
    MERGE_CONFLICT_REASON,
    KEEP_BOTH_EXHAUSTED_REASON,
    NOTE_INVALID_REASON,
    VAULT_MISMATCH_REASON,
    CONFIRMATION_REQUIRED_REASON,
    CURATION_INVALID_REASON,
    CURATION_BINDING_REASON,
    CURATION_VERSION_REASON,
    RESUME_SITE_MISSING_REASON,
    OFFLINE_VIA_IPC_REASON,
    AUTHORITY_QUARANTINE_REASON,
    super::SIZE_LIMIT_REASON,
    crate::storage::quota::DISK_FULL_REASON,
];

/// Manifest/`backup.json` missing or structurally invalid (`E_INVALID`).
pub const MANIFEST_INVALID_REASON: &str = "manifest_invalid";
/// Package format version is higher than supported (`E_UNSUPPORTED`).
pub const MANIFEST_VERSION_REASON: &str = "manifest_version";
/// Path whitelist / traversal / symlink / NFC+casefold rejection (`E_INVALID`).
pub const PATH_ESCAPE_REASON: &str = "path_escape";
/// Split volume `bytes`/sha256 or extracted file hash/size mismatch (`E_IO`).
pub const PART_INTEGRITY_REASON: &str = "part_integrity";
/// Manifest/extracted-content/`authority.json` inconsistency (`E_INVALID`).
pub const PACKAGE_INTEGRITY_REASON: &str = "package_integrity";
/// Package/zip cannot be read or decoded (`E_IO`).
pub const PACKAGE_READ_REASON: &str = "package_read";
/// Extraction write failed (`E_IO`, non-`disk_full`).
pub const PACKAGE_EXTRACT_REASON: &str = "package_extract";

/// Documented limits for one import (resolved from the effective settings,
/// appendix A). Also used by tests to exercise every limit without huge data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportLimits {
    /// `backup.maxBytes`: total content bytes of the package.
    pub max_bytes: u64,
    /// `backup.partMaxBytes`: single-package file / single split-volume limit.
    pub part_max_bytes: u64,
    /// `backup.maxParts`: split volume count limit.
    pub max_parts: u64,
}

impl ImportLimits {
    pub const fn new(max_bytes: u64, part_max_bytes: u64, max_parts: u64) -> Self {
        Self {
            max_bytes,
            part_max_bytes,
            max_parts,
        }
    }

    /// Effective limits from `settings.json` (`backup.maxBytes`,
    /// `backup.partMaxBytes`, `backup.maxParts`; appendix A).
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            max_bytes: settings.backup_max_bytes(),
            part_max_bytes: settings.backup_part_max_bytes(),
            max_parts: settings.backup_max_parts(),
        }
    }
}

/// `E_INVALID`/`manifest_invalid`.
pub(super) fn manifest_invalid(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::invalid(message).with_reason(MANIFEST_INVALID_REASON)
}

/// `E_UNSUPPORTED`/`manifest_version` (`§5.12`: `v>1` → `E_UNSUPPORTED`).
pub(super) fn manifest_version(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::unsupported(message).with_reason(MANIFEST_VERSION_REASON)
}

/// `E_INVALID`/`confirmation_required` (`§6.8`/task 5.5): replace moves the
/// whole `notes/`/`secrets/` trees aside and needs an explicit `--yes`.
pub(super) fn confirmation_required() -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::invalid(
        "replace 模式会把现有 notes/ 与 secrets/ 整体移入 .grain/backup-<ts>/ 并以备份包内容替换；\
         必须显式确认（CLI --yes / IPC confirm:true）。本次未做任何改动",
    )
    .with_reason(CONFIRMATION_REQUIRED_REASON)
}

/// `E_INVALID`/`path_escape`.
pub(super) fn path_escape(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::invalid(message).with_reason(PATH_ESCAPE_REASON)
}

/// `E_IO`/`part_integrity`.
pub(super) fn part_integrity(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::io_reason(PART_INTEGRITY_REASON, message)
}

/// `E_INVALID`/`package_integrity`.
pub(super) fn package_integrity(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::invalid(message).with_reason(PACKAGE_INTEGRITY_REASON)
}

/// `E_IO`/`package_read`.
pub(super) fn package_read(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::io_reason(PACKAGE_READ_REASON, message)
}

/// `E_IO`/`package_extract`.
pub(super) fn package_extract(message: impl Into<String>) -> crate::error::GrainError {
    use crate::error::GrainError;
    GrainError::io_reason(PACKAGE_EXTRACT_REASON, message)
}

/// `E_INVALID`/`size_limit`, sharing the exporter's limit reason (`§7.5`).
pub(super) fn size_limit(message: impl Into<String>) -> crate::error::GrainError {
    super::limits::size_limit(message)
}
