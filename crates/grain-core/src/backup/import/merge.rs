//! Merge import (`--mode merge`, tasks 4.1–4.5).
//!
//! The package reader/validator (stage A) and the restore-site/journal/secrets/
//! vault building blocks (stage B) own reading and structural verification;
//! this module is the **first phase that writes user data**. It consumes an
//! already-verified [`BackupPackage`] and runs in three strictly ordered steps
//! (`docs/architecture.md` §6.8, design D3):
//!
//! 1. **Extract + full pre-check (read-only).** The package content is extracted
//!    into `.grain/backup-restore/<restoreId>/data/` (stage A), then every
//!    content entry is classified against the target (`same` / `new` / `diff` /
//!    `case-collision`), every ciphertext shell is validated (no unlock, no
//!    decryption), the package vault is validated and its adoption rule is
//!    planned, every note is checked against §5.2, and the package
//!    `secrets/*.md` `vault` fields must agree with the vault that will be
//!    effective after the import. **No user data is touched here**, so every
//!    rejection (conflict, invalid note, invalid shell, vault mismatch) is
//!    provably zero-change.
//! 2. **Conflict policy.** Without `--on-conflict` a single `diff`/
//!    `case-collision` in the whole package returns `E_CONFLICT` with **all**
//!    conflicting paths (`data.items`) before the first write. `ours` keeps the
//!    target, `theirs` overwrites it (previous bytes into the trash with
//!    `reason=overwrite`), `keep-both` allocates a new `-2…-999` path inside the
//!    same project. `keep-both` is only possible for notes: secret ciphertext is
//!    bound to its AAD path and merge must not decrypt it, so a conflicting
//!    secret is kept and counted as `skipped`.
//! 3. **Write.** The single-writer intent sequence of `engine/write.rs`
//!    (`intent → file → object → authority`) is reused with
//!    `written_by=import`; new notes get
//!    `provenance:{source:"backup",imported_at,original_path}` after the fixed
//!    fields (an existing provenance is preserved). The index is updated per
//!    file and committed in one batch (`§6.1` ⑥, `notes_scan` included).
//!
//! The first write is preceded by `Engine::ensure_write_space()` (§10.2; task
//! 9.5 wires the same call for replace). Write-lock/maintenance-gate acquisition
//! belongs to the 9.x wiring: this API assumes the caller already serializes
//! writers (daemon writer thread / `--offline` exclusive lock).
//!
//! On success the restore site is removed; a crash leaves at most extraction
//! residue under `.grain/backup-restore/` (cleanup only, never user data) plus
//! the import intents, which startup recovery converges with the documented
//! `write/object` rules (`§6.13`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::authority::{written_by, FileRecord};
use crate::constants::MAX_SLUG_SUFFIX;
use crate::engine::{AuthoritativeWrite, Engine};
use crate::error::{ErrorContext, ErrorItem, GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::notes;
use crate::objects::sha256_file;
use crate::types::{Domain, IndexHealthState};
use crate::vault::format;

use super::secrets::{validate_package_secret_shells, PackageSecretShell};
use super::vault::{
    apply_vault_adoption, plan_vault_adoption, validate_package_vault, PackageVault,
    VaultAdoptionOutcome, VaultAdoptionPlan,
};
use super::{
    create_restore_site, package_read, remove_restore_site, restore_id_for, BackupPackage,
    ImportLimits, ImportMode, PackageFile, RestoreSite,
};

/// Merge conflict without `--on-conflict` (or an unsupported resolution such as
/// re-pathing ciphertext secrets): `E_CONFLICT`, every path in `data.items`
/// (`§6.8`/§7.5).
pub const MERGE_CONFLICT_REASON: &str = "merge_conflict";
/// `keep-both` exhausted the documented `-2…-999` suffix range (`E_CONFLICT`).
pub const KEEP_BOTH_EXHAUSTED_REASON: &str = "keep_both_exhausted";
/// A package note does not satisfy the §5.2 document rules (`E_INVALID`).
pub const NOTE_INVALID_REASON: &str = "note_invalid";
/// A package `secrets/*.md` shell `vault` field disagrees with the target/
/// package vault (or no vault can ever open it): `E_INVALID` (task 4.5).
pub const VAULT_MISMATCH_REASON: &str = "vault_mismatch";

/// Unknown frontmatter key carrying import provenance (`§5.13`).
pub const PROVENANCE_FIELD: &str = "provenance";
/// Provenance `source` value for backup imports (`§5.13`).
pub const PROVENANCE_SOURCE: &str = "backup";

/// `--on-conflict` policy for merge (`§6.8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    /// Keep the existing target entry, skip the imported one.
    Ours,
    /// Overwrite the target, registering the previous bytes in the trash.
    Theirs,
    /// Write the imported note under a new suffixed path (notes only).
    KeepBoth,
}

impl ConflictPolicy {
    /// Wire/CLI spellings, in documentation order.
    pub const ALL: [ConflictPolicy; 3] = [
        ConflictPolicy::Ours,
        ConflictPolicy::Theirs,
        ConflictPolicy::KeepBoth,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ConflictPolicy::Ours => "ours",
            ConflictPolicy::Theirs => "theirs",
            ConflictPolicy::KeepBoth => "keep-both",
        }
    }

    /// Parse the `--on-conflict`/IPC value (`ours`/`theirs`/`keep-both`).
    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|policy| policy.as_str() == value)
            .ok_or_else(|| {
                GrainError::invalid_field(
                    "onConflict",
                    format!("onConflict 只能是 ours|theirs|keep-both，实际 {value:?}（§6.8）"),
                )
            })
    }
}

/// Per-domain merge counters (`backup.import` result `counts`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeCounts {
    /// Identical target content: skipped without writing.
    pub notes_same: u64,
    pub secrets_same: u64,
    /// New path written.
    pub notes_added: u64,
    pub secrets_added: u64,
    /// Existing target overwritten (`theirs`), previous bytes in the trash.
    pub notes_overwritten: u64,
    pub secrets_overwritten: u64,
    /// Imported note written under a new `-N` path (`keep-both`).
    pub notes_kept_both: u64,
    /// Imported entry not written by policy (`ours`, or a `keep-both` secret).
    pub notes_skipped: u64,
    pub secrets_skipped: u64,
}

impl MergeCounts {
    /// Entries the import actually wrote (`added + overwritten + kept-both`).
    pub fn written(&self) -> u64 {
        self.notes_added
            + self.secrets_added
            + self.notes_overwritten
            + self.secrets_overwritten
            + self.notes_kept_both
    }

    /// Entries not written: identical content (`same`) plus policy skips
    /// (`ours`, secrets under `keep-both`). Fits the `backup.import` result
    /// `skipped` field (`§7.4`).
    pub fn skipped_total(&self) -> u64 {
        self.notes_same + self.secrets_same + self.notes_skipped + self.secrets_skipped
    }

    fn bump(&mut self, domain: Domain, kind: CountKind) {
        if kind == CountKind::KeptBoth {
            debug_assert_eq!(domain, Domain::Notes);
            self.notes_kept_both += 1;
            return;
        }
        match (domain, kind) {
            (Domain::Notes, CountKind::Same) => self.notes_same += 1,
            (Domain::Notes, CountKind::Added) => self.notes_added += 1,
            (Domain::Notes, CountKind::Overwritten) => self.notes_overwritten += 1,
            (Domain::Notes, CountKind::Skipped) => self.notes_skipped += 1,
            (Domain::Secrets, CountKind::Same) => self.secrets_same += 1,
            (Domain::Secrets, CountKind::Added) => self.secrets_added += 1,
            (Domain::Secrets, CountKind::Overwritten) => self.secrets_overwritten += 1,
            (Domain::Secrets, CountKind::Skipped) => self.secrets_skipped += 1,
            (_, CountKind::KeptBoth) => unreachable!("keep-both is notes-only"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CountKind {
    Same,
    Added,
    Overwritten,
    KeptBoth,
    Skipped,
}

/// Successful merge result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// Manifest `backupId` of the imported package.
    pub restore_id: String,
    pub counts: MergeCounts,
    /// Package content counts as declared by the manifest (`§7.4` result
    /// `counts`); the unified `backup.import` entry reports these.
    pub package_counts: crate::backup::BackupCounts,
    /// What happened to the package vault (`§6.8` vault rules).
    pub vault: VaultAdoptionOutcome,
    /// `true` when the batch index update failed: the authority rows are
    /// committed and the `authority_committed` intents stay for startup
    /// recovery to repair the index (`§6.13`); reads may be stale until then.
    pub index_stale: bool,
}

/// Write-phase result shared by merge and curation resume (`§6.8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MergeWriteOutcome {
    pub(super) counts: MergeCounts,
    pub(super) vault: VaultAdoptionOutcome,
    pub(super) index_stale: bool,
}

/// What the import found at one package path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Classification {
    /// Same path and same sha256: skipped.
    Same,
    /// No target entry: new path.
    New,
    /// Target entry with different bytes (exact path) or a case/NFC variant.
    Present {
        case_collision: bool,
        /// Existing target path (`= package path` for a plain `diff`).
        target_path: String,
    },
}

/// One planned write (the plan is complete before the first user-data write).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlannedWrite {
    pub(super) package_path: String,
    pub(super) target_path: String,
    pub(super) domain: Domain,
    pub(super) action: WriteAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteAction {
    Add,
    Overwrite,
    KeepBoth,
}

#[derive(Debug, Default)]
pub(super) struct MergePlan {
    pub(super) writes: Vec<PlannedWrite>,
    pub(super) counts: MergeCounts,
}

/// Target-side snapshot used by the read-only pre-check: authoritative rows,
/// their NFC+casefold keys and a small cache of on-disk directory listings.
pub(super) struct TargetIndex {
    authority: HashMap<String, FileRecord>,
    /// NFC+casefold key → existing data-directory-relative path.
    keys: HashMap<String, String>,
    /// Cached `read_dir` names per parent directory (absolute path).
    dirs: HashMap<std::path::PathBuf, Vec<String>>,
}

impl TargetIndex {
    pub(super) fn build(engine: &Engine) -> Result<Self> {
        let records = engine.authority().files()?;
        let mut authority = HashMap::with_capacity(records.len());
        let mut keys = HashMap::with_capacity(records.len());
        for record in records {
            keys.entry(notes::collision_key(&record.path))
                .or_insert_with(|| record.path.clone());
            authority.insert(record.path.clone(), record);
        }
        Ok(Self {
            authority,
            keys,
            dirs: HashMap::new(),
        })
    }

    fn exact(&self, path: &str) -> Option<&FileRecord> {
        self.authority.get(path)
    }

    /// Cached list of actual on-disk entry names in `dir` (lenient: an
    /// unreadable/missing directory is treated as empty, like
    /// `Engine::disk_target_taken`; the write path itself reports I/O errors).
    fn dir_entries(&mut self, dir: &Path) -> &[String] {
        self.dirs.entry(dir.to_path_buf()).or_insert_with(|| {
            let mut names = Vec::new();
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        names.push(name.to_string());
                    }
                }
            }
            names
        })
    }

    /// Case/NFC variant of `path` that exists on disk under the same parent
    /// directory (the exact name is checked separately).
    fn disk_case_collision(&mut self, data_dir: &DataDir, path: &str) -> Result<Option<String>> {
        let Some((parent_rel, file_name)) = path.rsplit_once('/') else {
            return Ok(None);
        };
        let parent = data_dir.absolute(parent_rel);
        let folded = notes::fold_case(file_name);
        let names = self.dir_entries(&parent);
        Ok(names
            .iter()
            .find(|candidate| {
                candidate.as_str() != file_name && notes::fold_case(candidate) == folded
            })
            .map(|candidate| format!("{parent_rel}/{candidate}")))
    }
}

/// On-disk state of one target path.
enum DiskPresence {
    Missing,
    File {
        sha256: String,
    },
    /// Existing non-regular entry (directory, symlink, device): treated as an
    /// occupied path without comparing bytes.
    Occupied,
}

fn disk_presence(engine: &Engine, target: &mut TargetIndex, path: &str) -> Result<DiskPresence> {
    // Exact entry-name comparison, not a filesystem lookup: on Windows a
    // case-insensitive lookup for `Alpha.md` would find `alpha.md`, which is a
    // `case-collision` (different path) and must not be mistaken for the same
    // path. `read_dir` always returns the actual on-disk spelling.
    let Some((parent_rel, file_name)) = path.rsplit_once('/') else {
        return Ok(DiskPresence::Missing);
    };
    let parent = engine.data_dir().absolute(parent_rel);
    if !target
        .dir_entries(&parent)
        .iter()
        .any(|name| name == file_name)
    {
        return Ok(DiskPresence::Missing);
    }
    let absolute = parent.join(file_name);
    match fs::symlink_metadata(&absolute) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DiskPresence::Missing),
        Err(error) => Err(GrainError::io(format!(
            "读取目标条目状态失败（{path}）：{error}"
        ))),
        Ok(metadata) if metadata.file_type().is_file() => Ok(DiskPresence::File {
            sha256: sha256_file(&absolute)?,
        }),
        Ok(_) => Ok(DiskPresence::Occupied),
    }
}

/// Classify one package content entry against the target (task 4.1).
///
/// The authority row is the source of truth for a registered path; an
/// unregistered on-disk file still counts as occupied (the import must never
/// silently clobber external bytes). A path whose NFC+casefold key already
/// belongs to another target path is a `case-collision` even when the exact path
/// is free.
fn classify(
    engine: &Engine,
    target: &mut TargetIndex,
    file: &PackageFile,
) -> Result<Classification> {
    if let Some(record) = target.exact(&file.path) {
        return Ok(if record.sha256 == file.sha256 {
            Classification::Same
        } else {
            Classification::Present {
                case_collision: false,
                target_path: file.path.clone(),
            }
        });
    }
    match disk_presence(engine, target, &file.path)? {
        DiskPresence::File { sha256 } => {
            return Ok(if sha256 == file.sha256 {
                Classification::Same
            } else {
                Classification::Present {
                    case_collision: false,
                    target_path: file.path.clone(),
                }
            })
        }
        DiskPresence::Occupied => {
            return Ok(Classification::Present {
                case_collision: false,
                target_path: file.path.clone(),
            })
        }
        DiskPresence::Missing => {}
    }
    let key = notes::collision_key(&file.path);
    if let Some(existing) = target.keys.get(&key) {
        return Ok(Classification::Present {
            case_collision: true,
            target_path: existing.clone(),
        });
    }
    if let Some(existing) = target.disk_case_collision(engine.data_dir(), &file.path)? {
        return Ok(Classification::Present {
            case_collision: true,
            target_path: existing,
        });
    }
    Ok(Classification::New)
}

fn merge_conflict(message: impl Into<String>, items: Vec<ErrorItem>) -> GrainError {
    GrainError::conflict(message)
        .with_context(ErrorContext {
            reason: Some(MERGE_CONFLICT_REASON.to_string()),
            ..Default::default()
        })
        .with_items(items)
}

fn keep_both_exhausted_error(items: Vec<ErrorItem>) -> GrainError {
    GrainError::conflict(format!(
        "keep-both 在同一 project 内已用尽 -2…-{MAX_SLUG_SUFFIX} 后缀，无法为 {} 个笔记分配新路径；\
         未写入任何数据，请清理目标目录中的同名文件或改用其它 --on-conflict（§5.2）",
        items.len()
    ))
    .with_context(ErrorContext {
        reason: Some(KEEP_BOTH_EXHAUSTED_REASON.to_string()),
        ..Default::default()
    })
    .with_items(items)
}

/// Cheap occupancy check used by the curate `add` semantics: any authoritative
/// row, exact on-disk entry or NFC+casefold variant means the path is occupied
/// and the imported entry must be skipped (never a conflict, `§6.8`). It
/// deliberately does not hash the existing bytes — `add` skips regardless of
/// whether the content is identical.
fn path_is_occupied(engine: &Engine, target: &mut TargetIndex, path: &str) -> Result<bool> {
    if target.exact(path).is_some() {
        return Ok(true);
    }
    if let Some((parent_rel, file_name)) = path.rsplit_once('/') {
        let parent = engine.data_dir().absolute(parent_rel);
        if target
            .dir_entries(&parent)
            .iter()
            .any(|name| name == file_name)
        {
            return Ok(true);
        }
    }
    if target.keys.contains_key(&notes::collision_key(path)) {
        return Ok(true);
    }
    Ok(target
        .disk_case_collision(engine.data_dir(), path)?
        .is_some())
}

/// Resolve the two-phase curation write plan (`--resume`, task 7.3).
///
/// The plan is complete before the first write, exactly like [`plan_merge`]:
///
/// - explicit `skip` → never imported (counted `skipped`);
/// - explicit `replace` on an occupied path with different bytes → overwrite
///   with the previous bytes registered in the trash (`reason=overwrite`);
///   identical bytes are a no-op counted `same`; a `case-collision` secret is
///   refused (`E_CONFLICT`) because re-encrypting would be required;
/// - `add` (explicit or the default for every unlisted file) only adds: an
///   already-occupied path — same bytes or not — is skipped and counted, so
///   `add` never produces `E_CONFLICT` (`§6.8`).
pub(super) fn plan_curation(
    engine: &Engine,
    target: &mut TargetIndex,
    files: &[PackageFile],
    decisions: &HashMap<String, super::curate::CurationDecision>,
) -> Result<MergePlan> {
    let mut plan = MergePlan::default();
    for file in files {
        let Some(domain) = file.domain else {
            // `secrets/.vault/**` is handled by the vault adoption plan.
            continue;
        };
        let decision = decisions
            .get(&file.path)
            .copied()
            .unwrap_or(super::curate::CurationDecision::Add);
        match decision {
            super::curate::CurationDecision::Skip => {
                plan.counts.bump(domain, CountKind::Skipped);
            }
            super::curate::CurationDecision::Add => {
                if path_is_occupied(engine, target, &file.path)? {
                    // Add-only: an occupied path is skipped and counted, never a
                    // conflict (§6.8 curate add semantics).
                    plan.counts.bump(domain, CountKind::Skipped);
                    continue;
                }
                plan.writes.push(PlannedWrite {
                    package_path: file.path.clone(),
                    target_path: file.path.clone(),
                    domain,
                    action: WriteAction::Add,
                });
                plan.counts.bump(domain, CountKind::Added);
            }
            super::curate::CurationDecision::Replace => match classify(engine, target, file)? {
                Classification::Same => plan.counts.bump(domain, CountKind::Same),
                Classification::New => {
                    plan.writes.push(PlannedWrite {
                        package_path: file.path.clone(),
                        target_path: file.path.clone(),
                        domain,
                        action: WriteAction::Add,
                    });
                    plan.counts.bump(domain, CountKind::Added);
                }
                Classification::Present {
                    case_collision,
                    target_path,
                } => {
                    if domain == Domain::Secrets && case_collision {
                        // Secret ciphertext AAD binds the exact relative path
                        // (§5.3); moving it to the existing casing needs
                        // re-encryption, which the import MUST NOT do.
                        return Err(merge_conflict(
                            format!(
                                "密码条目 {} 与目标已有路径只差大小写/NFC；密文 AAD 绑定精确路径，\
                                 不重加密无法覆盖，请人工处理目标文件名或改用 skip/add",
                                file.path
                            ),
                            vec![ErrorItem::new("case_collision").with_path(&file.path)],
                        ));
                    }
                    plan.writes.push(PlannedWrite {
                        package_path: file.path.clone(),
                        target_path,
                        domain,
                        action: WriteAction::Overwrite,
                    });
                    plan.counts.bump(domain, CountKind::Overwritten);
                }
            },
        }
    }
    Ok(plan)
}

/// Resolve the merge plan for the whole package (`ours`/`theirs`/`keep-both`).
fn plan_merge(
    engine: &Engine,
    target: &mut TargetIndex,
    files: &[PackageFile],
    policy: Option<ConflictPolicy>,
) -> Result<MergePlan> {
    let mut plan = MergePlan::default();
    let mut conflicts: Vec<ErrorItem> = Vec::new();
    let mut exhausted: Vec<ErrorItem> = Vec::new();
    // Every package path claims its collision key up front: a `keep-both`
    // suffix must never land on a path another package entry is about to use.
    let mut planned_keys: HashSet<String> = files
        .iter()
        .map(|file| notes::collision_key(&file.path))
        .collect();

    for file in files {
        let Some(domain) = file.domain else {
            // `secrets/.vault/**` is handled by the vault adoption plan.
            continue;
        };
        match classify(engine, target, file)? {
            Classification::Same => plan.counts.bump(domain, CountKind::Same),
            Classification::New => {
                planned_keys.insert(notes::collision_key(&file.path));
                plan.writes.push(PlannedWrite {
                    package_path: file.path.clone(),
                    target_path: file.path.clone(),
                    domain,
                    action: WriteAction::Add,
                });
                plan.counts.bump(domain, CountKind::Added);
            }
            Classification::Present {
                case_collision,
                target_path,
            } => {
                let Some(policy) = policy else {
                    conflicts.push(
                        ErrorItem::new(if case_collision {
                            "case_collision"
                        } else {
                            "diff"
                        })
                        .with_path(&file.path),
                    );
                    continue;
                };
                match policy {
                    ConflictPolicy::Ours => plan.counts.bump(domain, CountKind::Skipped),
                    ConflictPolicy::Theirs => {
                        if domain == Domain::Secrets && case_collision {
                            // Secret ciphertext AAD binds the exact relative path
                            // (§5.3); moving it to the existing casing would need
                            // re-encryption, which merge MUST NOT do.
                            return Err(merge_conflict(
                                format!(
                                    "密码条目 {} 与目标已有路径只差大小写/NFC；密文 AAD 绑定精确路径，\
                                     不重加密无法覆盖，请人工处理目标文件名或使用 --on-conflict ours",
                                    file.path
                                ),
                                vec![ErrorItem::new("case_collision").with_path(&file.path)],
                            ));
                        }
                        planned_keys.insert(notes::collision_key(&target_path));
                        plan.writes.push(PlannedWrite {
                            package_path: file.path.clone(),
                            target_path,
                            domain,
                            action: WriteAction::Overwrite,
                        });
                        plan.counts.bump(domain, CountKind::Overwritten);
                    }
                    ConflictPolicy::KeepBoth => {
                        if domain == Domain::Secrets {
                            // §6.8: secrets are imported as ciphertext without
                            // decryption; a new path would require re-sealing under
                            // a new AAD, so the target entry is kept.
                            plan.counts.bump(domain, CountKind::Skipped);
                            continue;
                        }
                        match allocate_keep_both(engine, target, &mut planned_keys, &file.path)? {
                            Some(new_path) => {
                                plan.writes.push(PlannedWrite {
                                    package_path: file.path.clone(),
                                    target_path: new_path,
                                    domain,
                                    action: WriteAction::KeepBoth,
                                });
                                plan.counts.bump(domain, CountKind::KeptBoth);
                            }
                            None => exhausted.push(
                                ErrorItem::new(KEEP_BOTH_EXHAUSTED_REASON).with_path(&file.path),
                            ),
                        }
                    }
                }
            }
        }
    }

    if !exhausted.is_empty() {
        return Err(keep_both_exhausted_error(exhausted));
    }
    if !conflicts.is_empty() {
        let count = conflicts.len();
        return Err(merge_conflict(
            format!(
                "包内有 {count} 个路径与目标已有内容冲突；未指定 --on-conflict 时不写入任何数据。\
                 请使用 --on-conflict ours|theirs|keep-both 明确处理（§6.8）"
            ),
            conflicts,
        ));
    }
    Ok(plan)
}

/// Allocate `-2…-999` for `keep-both` inside the same project (`§5.2`).
///
/// A candidate must be free of authoritative rows, on-disk entries (case/NFC
/// folded) and every other planned target path.
fn allocate_keep_both(
    engine: &Engine,
    target: &mut TargetIndex,
    planned_keys: &mut HashSet<String>,
    base: &str,
) -> Result<Option<String>> {
    for suffix in 2..=MAX_SLUG_SUFFIX {
        let candidate = notes::with_suffix(base, suffix);
        let key = notes::collision_key(&candidate);
        if planned_keys.contains(&key) || target.keys.contains_key(&key) {
            continue;
        }
        if let Some(occupied) = target.disk_case_collision(engine.data_dir(), &candidate)? {
            planned_keys.insert(notes::collision_key(&occupied));
            continue;
        }
        if !matches!(
            disk_presence(engine, target, &candidate)?,
            DiskPresence::Missing
        ) {
            continue;
        }
        planned_keys.insert(key);
        return Ok(Some(candidate));
    }
    Ok(None)
}

/// Rebuild validated/normalized §5.2 bytes for one package note.
///
/// Unknown frontmatter fields (including an existing `provenance`) are preserved
/// in relative order after the fixed fields; `provenance` is only injected when
/// the note is written to a **new** path (new note or `keep-both`), per §5.13.
fn prepare_import_note(
    bytes: &[u8],
    package_path: &str,
    provenance: Option<(&str, &str)>,
) -> Result<Vec<u8>> {
    let parsed = notes::parse_note(bytes);
    let Some(mut frontmatter) = parsed.frontmatter else {
        return Err(note_invalid(
            package_path,
            "缺少可解析的 frontmatter（§5.2）",
        ));
    };
    frontmatter.title = notes::normalize_title(&frontmatter.title)
        .map_err(|error| note_invalid(package_path, &error.message))?;
    frontmatter.project = notes::normalize_project(&frontmatter.project)
        .map_err(|error| note_invalid(package_path, &error.message))?;
    frontmatter.note_type = notes::normalize_note_type(frontmatter.note_type.as_deref())
        .map_err(|error| note_invalid(package_path, &error.message))?;
    frontmatter.tags = notes::normalize_list_named(&frontmatter.tags, "tags")
        .map_err(|error| note_invalid(package_path, &error.message))?;
    frontmatter.keywords = notes::normalize_keywords(&frontmatter.keywords)
        .map_err(|error| note_invalid(package_path, &error.message))?;
    if frontmatter.keywords.is_empty() {
        return Err(note_invalid(package_path, "keywords 至少需要 1 项（§5.2）"));
    }
    frontmatter.created = notes::normalize_date(&frontmatter.created)
        .map_err(|error| note_invalid(package_path, &error.message))?;
    frontmatter.updated = notes::normalize_date(&frontmatter.updated)
        .map_err(|error| note_invalid(package_path, &error.message))?;
    notes::validate_body(&parsed.body, "body")
        .map_err(|error| note_invalid(package_path, &error.message))?;
    if let Some((imported_at, original_path)) = provenance {
        if !frontmatter
            .unknown
            .iter()
            .any(|(key, _)| key == PROVENANCE_FIELD)
        {
            frontmatter.unknown.push((
                PROVENANCE_FIELD.to_string(),
                json!({
                    "source": PROVENANCE_SOURCE,
                    "imported_at": imported_at,
                    "original_path": original_path,
                }),
            ));
        }
    }
    Ok(notes::render_note(&frontmatter, &parsed.body))
}

fn note_invalid(package_path: &str, message: &str) -> GrainError {
    GrainError::invalid(format!(
        "包内笔记 {package_path} 不符合 §5.2 文档规则：{message}；整包拒绝导入，用户数据不变"
    ))
    .with_context(ErrorContext {
        path: Some(package_path.to_string()),
        reason: Some(NOTE_INVALID_REASON.to_string()),
        ..Default::default()
    })
}

/// Read-only §5.2 validation pass over every package note (before any write).
pub(super) fn validate_package_notes(content_dir: &Path, files: &[PackageFile]) -> Result<()> {
    for file in files {
        if file.domain != Some(Domain::Notes) {
            continue;
        }
        let bytes = fs::read(content_path(content_dir, &file.path)).map_err(|error| {
            package_read(format!("读取解出的笔记失败（{}）：{error}", file.path))
        })?;
        prepare_import_note(&bytes, &file.path, None)?;
    }
    Ok(())
}

fn content_path(content_dir: &Path, relative: &str) -> std::path::PathBuf {
    content_dir.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

/// Task 4.5: every package `secrets/*.md` shell `vault` field must match the
/// vault that is effective after the merge.
///
/// Effective vault: the package vault when it is adopted/kept (`Adopt`/`Keep`),
/// otherwise the existing target vault. `plan_vault_adoption` has already
/// rejected a different `vaultId` in merge (`E_CONFLICT`); this check catches
/// shells that no usable vault can ever open (`E_INVALID`, zero writes).
pub(super) fn ensure_secret_vault_consistency(
    engine: &Engine,
    shells: &[PackageSecretShell],
    package_vault: Option<&PackageVault>,
) -> Result<()> {
    if shells.is_empty() {
        return Ok(());
    }
    let target_vault_id = format::read_meta(engine.data_dir())?.map(|meta| meta.vault_id);
    let effective = package_vault
        .map(|vault| vault.vault_id.as_str())
        .or(target_vault_id.as_deref());
    let Some(effective) = effective else {
        let items: Vec<ErrorItem> = shells
            .iter()
            .map(|shell| ErrorItem::new(VAULT_MISMATCH_REASON).with_path(&shell.path))
            .collect();
        return Err(GrainError::invalid(format!(
            "包内有 {} 个密码条目，但目标目录与备份包都没有可用的密码库；\
             这些条目永远无法解密，拒绝导入（§6.8）。请先初始化 vault 或使用包含 \
             secrets/.vault/ 的备份包",
            shells.len()
        ))
        .with_context(ErrorContext {
            reason: Some(VAULT_MISMATCH_REASON.to_string()),
            ..Default::default()
        })
        .with_items(items));
    };
    let mismatched: Vec<ErrorItem> = shells
        .iter()
        .filter(|shell| shell.vault_id != effective)
        .map(|shell| ErrorItem::new(VAULT_MISMATCH_REASON).with_path(&shell.path))
        .collect();
    if mismatched.is_empty() {
        return Ok(());
    }
    Err(GrainError::invalid(format!(
        "包内 {} 个密码条目的 vault 字段与导入后生效的密码库不一致（期望 {}）；\
         导入这些条目将永远无法解密，整包拒绝导入（§6.8）",
        mismatched.len(),
        short_id(effective)
    ))
    .with_context(ErrorContext {
        reason: Some(VAULT_MISMATCH_REASON.to_string()),
        ..Default::default()
    })
    .with_items(mismatched))
}

fn short_id(id: &str) -> String {
    if id.len() <= 8 {
        id.to_string()
    } else {
        format!("{}…", &id[..8])
    }
}

/// Resolve the previous version for a `theirs` overwrite.
///
/// A registered path uses the authoritative row (the object already exists). An
/// unregistered on-disk file has no object yet, so its bytes are stored first —
/// otherwise the trash row could not be restored (`§5.4`/§6.2).
fn resolve_overwrite_source(engine: &Engine, item: &PlannedWrite) -> Result<Option<FileRecord>> {
    if item.action != WriteAction::Overwrite {
        return Ok(None);
    }
    if let Some(record) = engine.authority().file(&item.target_path)? {
        return Ok(Some(record));
    }
    let absolute = engine.data_dir().absolute(&item.target_path);
    let bytes = fs::read(&absolute).map_err(|error| {
        GrainError::io(format!(
            "读取待覆盖的目标条目失败（{}）：{error}",
            item.target_path
        ))
    })?;
    let sha256 = engine.objects().put(&bytes)?;
    Ok(Some(FileRecord {
        path: item.target_path.clone(),
        domain: item.domain,
        sha256,
        size: bytes.len() as u64,
        written_by: written_by::IMPORT.to_string(),
        written_at: now_rfc3339(),
    }))
}

impl Engine {
    /// `backup import --mode merge` over one verified package (tasks 4.1–4.5).
    ///
    /// Read the module docs for the ordering guarantee (the whole package is
    /// pre-checked before the first write). The caller owns writer
    /// serialization (write lock / maintenance gate): 9.x wires this call.
    pub fn import_merge(
        &self,
        from: &Path,
        on_conflict: Option<ConflictPolicy>,
    ) -> Result<MergeOutcome> {
        let limits = ImportLimits::from_settings(&self.effective_settings());
        let package = BackupPackage::open(from, limits)?;
        let restore_id = restore_id_for(&package).to_string();
        let site = create_restore_site(self.data_dir(), &restore_id)?;
        let result = self.import_merge_site(&package, &site, on_conflict);
        // The restore site holds extracted package bytes only (never user data):
        // a failure and a success both clean it; on success a cleanup failure is
        // logged and left to startup recovery (`§5.10`).
        match (result, remove_restore_site(site.path())) {
            (Ok(outcome), Ok(())) => Ok(outcome),
            (Ok(outcome), Err(error)) => {
                self.log_merge_event("import.merge_site_cleanup_failed", &error.to_string());
                Ok(outcome)
            }
            (Err(error), _) => Err(error),
        }
    }

    fn import_merge_site(
        &self,
        package: &BackupPackage,
        site: &RestoreSite,
        on_conflict: Option<ConflictPolicy>,
    ) -> Result<MergeOutcome> {
        let content_dir = site.data_path();
        let extracted = package.extract_to(&content_dir)?;

        // ---- read-only pre-check: nothing below may write user data ----------
        let secret_shells = validate_package_secret_shells(&content_dir, &extracted.files)?;
        let package_vault = validate_package_vault(&content_dir)?;
        let adoption =
            plan_vault_adoption(self.data_dir(), package_vault.as_ref(), ImportMode::Merge)?;
        ensure_secret_vault_consistency(self, &secret_shells, package_vault.as_ref())?;
        validate_package_notes(&content_dir, &extracted.files)?;
        let mut target = TargetIndex::build(self)?;
        let plan = plan_merge(self, &mut target, &extracted.files, on_conflict)?;

        let written = self.write_merge_plan(&content_dir, &plan, adoption)?;
        Ok(MergeOutcome {
            restore_id: site.restore_id().to_string(),
            counts: written.counts,
            package_counts: package.counts(),
            vault: written.vault,
            index_stale: written.index_stale,
        })
    }

    /// Write-phase shared by `--mode merge` and `--resume` curation: this is the
    /// first user-data mutation, so the sync-window guard, the free-space
    /// pre-check (§10.2/task 9.5) and the vault adoption all run here before the
    /// first intent. `plan` was produced by a complete read-only pre-check.
    pub(super) fn write_merge_plan(
        &self,
        content_dir: &Path,
        plan: &MergePlan,
        adoption: VaultAdoptionPlan,
    ) -> Result<MergeWriteOutcome> {
        self.ensure_sync_window_writable()?;
        // §10.2 / task 9.5: free-space pre-check before the first write (no
        // intent, no vault change, no file/object/authority row on rejection).
        self.ensure_write_space()?;
        let vault = apply_vault_adoption(self, content_dir, adoption)?;
        let imported_at = now_rfc3339();
        let mut intent_ids: Vec<String> = Vec::with_capacity(plan.writes.len());
        let mut upserts: Vec<String> = Vec::new();
        for item in &plan.writes {
            let source = content_path(content_dir, &item.package_path);
            let bytes = match item.domain {
                Domain::Notes => {
                    let raw = fs::read(&source).map_err(|error| {
                        package_read(format!(
                            "读取解出的笔记失败（{}）：{error}",
                            item.package_path
                        ))
                    })?;
                    // §5.13: new notes (new path or keep-both) carry provenance;
                    // an overwritten note keeps its own frontmatter as-is.
                    let provenance =
                        matches!(item.action, WriteAction::Add | WriteAction::KeepBoth)
                            .then_some((imported_at.as_str(), item.package_path.as_str()));
                    prepare_import_note(&raw, &item.package_path, provenance)?
                }
                // Secrets are moved as ciphertext: never decrypted, never logged.
                Domain::Secrets => fs::read(&source).map_err(|error| {
                    package_read(format!(
                        "读取解出的密码条目失败（{}）：{error}",
                        item.package_path
                    ))
                })?,
            };
            let old = resolve_overwrite_source(self, item)?;
            let intent = self.commit_authoritative_write(AuthoritativeWrite {
                path: &item.target_path,
                domain: item.domain,
                bytes: &bytes,
                old: old.as_ref(),
                written_by: written_by::IMPORT,
            })?;
            intent_ids.push(intent);
            if item.domain == Domain::Notes {
                upserts.push(item.target_path.clone());
            }
            // Debug-only crash matrix (`§11.1`, task 10.5): park after the first
            // committed file so an external kill leaves a genuine mid-merge
            // state (intents + one file/authority row) for startup recovery.
            if intent_ids.len() == 1 {
                super::merge_crash_seam();
                // Verify C1/W5: park mid-merge (maintenance gate held, reads must
                // still work) so the e2e can assert reads + no watcher drift.
                super::import_hold_seam("merge");
            }
        }

        // §6.8/§6.1 ⑥: per-file index updates with one batch commit (+`notes_scan`).
        // A secrets-only/vault-only package has nothing to index.
        let index_ok = upserts.is_empty() || self.sync_index_after_commit_batch(&upserts);
        if index_ok {
            for intent_id in &intent_ids {
                self.clear_intent(intent_id);
            }
        } else {
            // Authority rows are committed; keep the `authority_committed`
            // intents so startup recovery repairs the index exactly once
            // (`§6.13`) instead of claiming a consistent import.
            let _ = self
                .index()
                .mark_health(IndexHealthState::Pending, Some("import_index_pending"));
            self.log_merge_event("import.merge_index_pending", "index commit failed");
        }
        Ok(MergeWriteOutcome {
            counts: plan.counts,
            vault,
            index_stale: !index_ok,
        })
    }

    fn log_merge_event(&self, event: &str, detail: &str) {
        let line = json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": event,
            "reason": detail.chars().take(200).collect::<String>(),
        });
        self.emit_log_line(&line.to_string());
    }
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
