//! Authoritative export snapshot (`docs/architecture.md` §6.8; design D2/D6).
//!
//! The snapshot is the only phase that must run under the writer serialization
//! (daemon writer thread / offline single writer): it reads the `files` rows,
//! enumerates and hashes `secrets/.vault/**`, detects unregistered disk files
//! and registers the snapshot pins. It never reads note/secret bodies — those
//! are streamed later from the immutable object store by their recorded
//! `sha256`, so the write lock window stays milliseconds long.
//!
//! ## Call contract
//!
//! - [`take_snapshot`] MUST be called while no concurrent mutation can run: in
//!   the daemon that means from the writer thread (the same thread that
//!   executes [`crate::engine::Engine::store_note`] etc.); offline callers must
//!   own the data directory.
//! - The returned [`BackupSnapshot`] owns a [`crate::objects::PinGuard`] that
//!   keeps every referenced object `sha256` and `.vault` file pinned across the
//!   streaming phase (cleanup/GC MUST honour it, see [`crate::objects::PinSet`]).
//! - After the write lock is released the bytes are still consistent: objects
//!   are immutable and content-addressed, and `.vault` files are re-read and
//!   verified against the `sha256` captured here (a concurrent `vault` write
//!   therefore fails the export with `E_IO`/`vault_integrity` instead of mixing
//!   old and new bytes).

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::authority::{new_id, FileRecord};
use crate::engine::Engine;
use crate::error::{GrainError, Result};
use crate::layout::{normalize_relative, now_rfc3339};
use crate::objects::PinGuard;
use crate::types::Domain;

use super::manifest::BackupCounts;
use super::{SNAPSHOT_READ_REASON, VAULT_INTEGRITY_REASON};

/// Read buffer for hashing `.vault` files (bounded; design D2/§9.2 streaming).
const HASH_BUFFER_BYTES: usize = 64 * 1024;

/// A consistent export snapshot: authoritative rows, `.vault` files, counts and
/// the pin guard that protects the referenced bytes while the export streams.
///
/// Fields are `pub(crate)` so the package planner/zip writer and the module
/// tests can inspect them; the stable public surface is
/// [`Engine::export_backup`](crate::engine::Engine::export_backup) and its
/// result type.
pub struct BackupSnapshot {
    /// 32 lowercase hex characters, generated at snapshot time.
    pub(crate) backup_id: String,
    /// RFC3339 UTC (milliseconds) fixed for this package; the zip mtime source.
    pub(crate) created_at: String,
    /// Content entries sorted by `path` code point.
    pub(crate) entries: Vec<SnapshotEntry>,
    /// `{notes,secrets,files}` counts (manifest-shaped).
    pub(crate) counts: BackupCounts,
    /// Sum of the content bytes (the package's `bytes` value).
    pub(crate) content_bytes: u64,
    /// Disk files excluded from the package (unregistered content, symlinks,
    /// unsupported file names) reported as `skipped`.
    pub(crate) skipped: u64,
    /// Current authoritative rows, for `authority.json` (`§5.13`).
    pub(crate) records: Vec<FileRecord>,
    /// Pin guard: dropping it (success, failure, panic) releases the pins.
    /// Never read directly — its `Drop` is the observable effect (§6.8/D6).
    #[allow(dead_code)]
    pub(crate) pin: PinGuard,
}

impl std::fmt::Debug for BackupSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupSnapshot")
            .field("backup_id", &self.backup_id)
            .field("created_at", &self.created_at)
            .field("entries", &self.entries.len())
            .field("counts", &self.counts)
            .field("content_bytes", &self.content_bytes)
            .field("skipped", &self.skipped)
            .finish_non_exhaustive()
    }
}

/// Where the bytes of one package entry live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotSource {
    /// Immutable content object read by `sha256` from the object store.
    Object,
    /// `secrets/.vault/**` file read from disk and verified against the
    /// snapshot `sha256`/"size` while streaming.
    VaultFile(PathBuf),
}

/// One content entry of the package (path/sha256/bytes are the manifest view).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotEntry {
    /// Data-directory-relative path with `/` separators.
    pub(crate) path: String,
    pub(crate) sha256: String,
    pub(crate) size: u64,
    pub(crate) source: SnapshotSource,
}

impl BackupSnapshot {
    /// Manifest-shaped `counts` (`{notes,secrets,files}`) for logging and IPC
    /// callers; the stable surface is still [`crate::backup::BackupExportResult`].
    pub fn counts(&self) -> BackupCounts {
        self.counts
    }

    /// Number of disk entries excluded from the package (`skipped`).
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// The `files[]` view used by `manifest.json`/`backup.json` (`§5.13`); the
    /// same `ManifestFile` type is deserialized by the importer.
    pub(crate) fn manifest_files(&self) -> Vec<super::manifest::ManifestFile> {
        self.entries
            .iter()
            .map(super::manifest::ManifestFile::from_entry)
            .collect()
    }
}

/// Take the authoritative snapshot (`§6.8` consistency clause).
pub(super) fn take_snapshot(engine: &Engine) -> Result<BackupSnapshot> {
    // A maintenance gate held by rebuild/import means the writer serialization
    // this function relies on is not available (§6.8/local-daemon: E_BUSY only
    // when the snapshot itself cannot be taken).
    if engine.maintenance_active() {
        return Err(
            GrainError::busy("维护任务进行中，暂时无法生成备份快照；请稍后重试")
                .with_reason(super::MAINTENANCE_REASON),
        );
    }

    let records = engine.authority().files()?;
    let mut entries: Vec<SnapshotEntry> = Vec::with_capacity(records.len() + 8);
    let mut registered: HashSet<String> = HashSet::with_capacity(records.len());
    let mut object_tokens: Vec<String> = Vec::with_capacity(records.len());
    for record in &records {
        let path = validate_record_path(record)?;
        registered.insert(path.clone());
        object_tokens.push(record.sha256.clone());
        entries.push(SnapshotEntry {
            path,
            sha256: record.sha256.clone(),
            size: record.size,
            source: SnapshotSource::Object,
        });
    }

    // Unregistered disk content is excluded and counted; it is never embedded
    // because `manifest.files` must stay strictly equal to the package content.
    let (mut skipped, secrets_root_usable) = count_unregistered_files(engine, &registered)?;

    // `secrets/.vault/**` is only enumerated when the `secrets/` root itself is a
    // real directory: a symlinked (or otherwise irregular) root must never be
    // followed into the `.vault` of the link target (WARNING-2: that would embed
    // bytes from outside the data directory).
    let (vault_entries, vault_tokens, vault_skipped) = if secrets_root_usable {
        collect_vault_files(engine)?
    } else {
        (Vec::new(), Vec::new(), 0)
    };
    skipped += vault_skipped;
    entries.extend(vault_entries);

    entries.sort_by(|left, right| left.path.cmp(&right.path));

    let notes = entries
        .iter()
        .filter(|entry| entry.path.starts_with("notes/"))
        .count() as u64;
    let files = entries.len() as u64;
    let counts = BackupCounts {
        notes,
        secrets: files - notes,
        files,
    };
    let content_bytes = entries.iter().map(|entry| entry.size).sum();

    // Pin last: from here until the guard drops the snapshot bytes cannot be
    // deleted by cleanup/GC (§6.8; the future object GC consults this set).
    let mut tokens = object_tokens;
    tokens.extend(vault_tokens);
    let pin = engine.pins().pin(tokens);

    Ok(BackupSnapshot {
        backup_id: new_id(),
        created_at: now_rfc3339(),
        entries,
        counts,
        content_bytes,
        skipped,
        records,
        pin,
    })
}

/// Validate one authoritative row before it becomes a zip entry: every path must
/// be a normalized relative path inside the documented scope. A malformed row
/// means authority corruption, so this is `E_IO` (never a silently mangled zip).
fn validate_record_path(record: &FileRecord) -> Result<String> {
    let path = normalize_relative(&record.path).map_err(|_| {
        snapshot_error(format!(
            "权威记录路径非法：{}（domain={}）",
            record.path,
            record.domain.as_str()
        ))
    })?;
    if path != record.path {
        return Err(snapshot_error(format!(
            "权威记录路径未规范化：{}",
            record.path
        )));
    }
    match record.domain {
        Domain::Notes => {
            if !path.starts_with("notes/") || !path.ends_with(".md") {
                return Err(snapshot_error(format!(
                    "notes 记录不在 notes/**/*.md 范围内：{path}"
                )));
            }
        }
        Domain::Secrets => {
            let segments: Vec<&str> = path.split('/').collect();
            if segments.len() != 2 || !path.ends_with(".md") {
                return Err(snapshot_error(format!(
                    "secrets 记录不在 secrets/*.md 范围内：{path}"
                )));
            }
        }
    }
    Ok(path)
}

fn snapshot_error(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(SNAPSHOT_READ_REASON, message)
}

fn vault_error(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(SNAPSHOT_READ_REASON, message)
}

/// Count disk content files under `notes/**/*.md` / `secrets/*.md` that are not
/// registered in `files`, plus symlinks/non-representable names in that scope.
/// They are excluded from the package and reported as `skipped` (design D2).
///
/// The content roots themselves are checked with `symlink_metadata` so a
/// symlinked `notes/` or `secrets/` directory is never traversed (task W7/S7 and
/// WARNING-2: same rule as every nested entry).
///
/// Returns `(skipped, secrets_root_usable)`: `secrets_root_usable` is false when
/// `secrets/` itself is missing or not a real directory, so `.vault/**` must not
/// be enumerated through it.
fn count_unregistered_files(engine: &Engine, registered: &HashSet<String>) -> Result<(u64, bool)> {
    let data_dir = engine.data_dir();
    let mut skipped = 0u64;
    match root_dir_kind(data_dir.notes_dir().as_path(), "notes/")? {
        RootDirKind::Missing => {}
        RootDirKind::Symlink => skipped += 1,
        RootDirKind::Directory => {
            walk_notes(
                data_dir.notes_dir().as_path(),
                "notes",
                registered,
                &mut skipped,
            )?;
        }
        RootDirKind::Other => {
            return Err(snapshot_error(
                "notes/ 存在但不是目录；请检查数据目录完整性",
            ))
        }
    }
    let mut secrets_root_usable = true;
    match root_dir_kind(data_dir.secrets_dir().as_path(), "secrets/")? {
        RootDirKind::Missing => secrets_root_usable = false,
        RootDirKind::Symlink => {
            skipped += 1;
            secrets_root_usable = false;
        }
        RootDirKind::Directory => {
            scan_secrets_top_level(data_dir.secrets_dir().as_path(), registered, &mut skipped)?;
        }
        RootDirKind::Other => {
            // Exclude the irregular root and never enumerate `.vault` through it.
            skipped += 1;
            secrets_root_usable = false;
        }
    }
    Ok((skipped, secrets_root_usable))
}

/// Classification of a content root (`notes/`, `secrets/`, `.vault`).
enum RootDirKind {
    Missing,
    Symlink,
    Directory,
    /// Exists but is neither a directory nor a symlink (e.g. a regular file).
    Other,
}

/// `symlink_metadata`-based root check: a symlinked/irregular content root is a
/// data-directory integrity problem rather than something to follow.
fn root_dir_kind(path: &Path, label: &str) -> Result<RootDirKind> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RootDirKind::Missing),
        Err(error) => Err(vault_error(format!("读取 {label} 目录状态失败：{error}"))),
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Ok(RootDirKind::Symlink);
            }
            if file_type.is_dir() {
                return Ok(RootDirKind::Directory);
            }
            Ok(RootDirKind::Other)
        }
    }
}

fn walk_notes(
    dir: &Path,
    prefix: &str,
    registered: &HashSet<String>,
    skipped: &mut u64,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(vault_error(format!(
                "读取 notes/ 目录失败（{prefix}）：{error}"
            )))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| vault_error(format!("读取 notes/ 条目失败：{error}")))?;
        let file_type = entry
            .file_type()
            .map_err(|error| vault_error(format!("读取 notes/ 条目类型失败：{error}")))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            // Not representable in a manifest: excluded and counted.
            *skipped += 1;
            continue;
        };
        let relative = format!("{prefix}/{name}");
        if file_type.is_symlink() {
            // §6.8: symbolic links are never followed; exclude and report.
            *skipped += 1;
            continue;
        }
        if file_type.is_dir() {
            walk_notes(&entry.path(), &relative, registered, skipped)?;
            continue;
        }
        if file_type.is_file() && relative.ends_with(".md") && !registered.contains(&relative) {
            *skipped += 1;
        }
    }
    Ok(())
}

fn scan_secrets_top_level(
    dir: &Path,
    registered: &HashSet<String>,
    skipped: &mut u64,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(vault_error(format!("读取 secrets/ 目录失败：{error}"))),
    };
    for entry in entries {
        let entry =
            entry.map_err(|error| vault_error(format!("读取 secrets/ 条目失败：{error}")))?;
        let file_type = entry
            .file_type()
            .map_err(|error| vault_error(format!("读取 secrets/ 条目类型失败：{error}")))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            *skipped += 1;
            continue;
        };
        if file_type.is_symlink() {
            *skipped += 1;
            continue;
        }
        if file_type.is_dir() {
            // `secrets/.vault` is collected separately; other subdirectories are
            // outside the documented `secrets/*.md` scope.
            continue;
        }
        let relative = format!("secrets/{name}");
        if file_type.is_file() && relative.ends_with(".md") && !registered.contains(&relative) {
            *skipped += 1;
        }
    }
    Ok(())
}

/// Enumerate and hash `secrets/.vault/**` (design D2): every regular file is
/// included as ciphertext bytes (unknown files included; the importer validates),
/// symlinks/escapes are excluded and counted. No unlock happens here.
fn collect_vault_files(engine: &Engine) -> Result<(Vec<SnapshotEntry>, Vec<String>, u64)> {
    let vault_dir = engine.data_dir().secrets_dir().join(".vault");
    let mut entries = Vec::new();
    let mut tokens = Vec::new();
    let mut skipped = 0u64;
    match fs::symlink_metadata(&vault_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((entries, tokens, skipped))
        }
        Err(error) => {
            return Err(vault_error(format!(
                "读取 secrets/.vault 状态失败：{error}"
            )))
        }
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                // `.vault` must never be a symlink: exclude the whole subtree.
                return Ok((entries, tokens, 1));
            }
            if !metadata.is_dir() {
                return Err(vault_error(
                    "secrets/.vault 存在但不是目录；请检查数据目录完整性",
                ));
            }
        }
    }
    walk_vault(
        &vault_dir,
        "secrets/.vault",
        &mut entries,
        &mut tokens,
        &mut skipped,
    )?;
    Ok((entries, tokens, skipped))
}

fn walk_vault(
    dir: &Path,
    prefix: &str,
    entries: &mut Vec<SnapshotEntry>,
    tokens: &mut Vec<String>,
    skipped: &mut u64,
) -> Result<()> {
    let children =
        fs::read_dir(dir).map_err(|error| vault_error(format!("读取 {prefix} 失败：{error}")))?;
    for child in children {
        let child =
            child.map_err(|error| vault_error(format!("读取 {prefix} 条目失败：{error}")))?;
        let file_type = child
            .file_type()
            .map_err(|error| vault_error(format!("读取 {prefix} 条目类型失败：{error}")))?;
        let Some(name) = child.file_name().to_str().map(str::to_string) else {
            *skipped += 1;
            continue;
        };
        let relative = format!("{prefix}/{name}");
        if file_type.is_symlink() {
            *skipped += 1;
            continue;
        }
        let absolute = child.path();
        if file_type.is_dir() {
            walk_vault(&absolute, &relative, entries, tokens, skipped)?;
            continue;
        }
        if !file_type.is_file() {
            *skipped += 1;
            continue;
        }
        let (sha256, size) = hash_file(&absolute, &relative)?;
        tokens.push(absolute.to_string_lossy().into_owned());
        entries.push(SnapshotEntry {
            path: relative,
            sha256,
            size,
            source: SnapshotSource::VaultFile(absolute),
        });
    }
    Ok(())
}

/// Streaming sha256 + byte count of one file (bounded buffer; never loads the
/// whole file into memory).
fn hash_file(path: &Path, relative: &str) -> Result<(String, u64)> {
    let mut file = fs::File::open(path)
        .map_err(|error| vault_error(format!("读取 vault 文件失败（{relative}）：{error}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| vault_error(format!("读取 vault 文件失败（{relative}）：{error}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

/// Verify a `.vault` file against the snapshot hash while streaming it (kept
/// here so the zip writer and its tests share one implementation).
pub(crate) fn verify_vault_bytes(
    relative: &str,
    expected_sha256: &str,
    actual_sha256: &str,
    expected_size: u64,
    actual_size: u64,
) -> Result<()> {
    if actual_sha256 != expected_sha256 || actual_size != expected_size {
        return Err(GrainError::io_reason(
            VAULT_INTEGRITY_REASON,
            format!(
                "vault 文件在导出期间发生变化（{relative}）：快照 sha256={expected_sha256} \
                 大小={expected_size}，实际 sha256={actual_sha256} 大小={actual_size}；\
                 已删除半成品，请重试导出"
            ),
        ));
    }
    Ok(())
}
