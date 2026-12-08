//! Package opening and split-volume verification (tasks 2.1 + 2.2).
//!
//! [`BackupPackage::open`] never writes anything: it reads the manifest, derives
//! the content set, and verifies the package before any extraction:
//!
//! - single package (a `.zip` file): `manifest.json` must be the only manifest
//!   entry (≤8 MiB), every other entry must be either a `files[]` content entry
//!   with the declared size, the single `authority.json`, or a `manifest.json`;
//!   there is no whole-file hash in the format, so the entry matrix plus the
//!   post-extraction hash check (task 2.4) is the integrity boundary;
//! - split package (a directory): `backup.json` is read from the directory root
//!   (≤8 MiB), then every `parts[]` volume is verified in name-ascending order
//!   by streaming its whole bytes/hash (`E_IO`/`part_integrity`), and only then
//!   are the volume entry sets checked: no duplicate entry within or across
//!   volumes, no entry outside `files[]`/`authority.json`, `authority.json`
//!   exactly once in the first volume, and the union of content entries exactly
//!   equal to `files[]`.
//!
//! All failures are read-only: no user data directory is involved.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::objects::sha256_file;

use super::super::{AUTHORITY_FILE_NAME, BACKUP_FILE_NAME, MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES};
use super::extract::ExtractedPackage;
use super::manifest::{self as manifest_validation, ImportManifest};
use super::paths;
use super::{
    manifest_invalid, package_integrity, package_read, part_integrity, path_escape, size_limit,
    ImportLimits,
};

/// What kind of package the importer opened (`§6.8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    /// One `.zip` file containing `manifest.json` + content + `authority.json`.
    Single,
    /// A directory with `backup.json` + `part-<NNNN>.zip` volumes.
    Split,
}

/// One verified content entry of the package (`files[]` view + classification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageFile {
    /// Data-directory-relative path with `/` separators.
    pub path: String,
    /// Lowercase hex SHA-256 of the content bytes.
    pub sha256: String,
    /// Content size in bytes.
    pub bytes: u64,
    /// `Some(Notes|Secrets)` for authority-tracked content; `None` for
    /// `secrets/.vault/**` ciphertext files (no authority row, but still a
    /// content entry of the package).
    pub domain: Option<crate::types::Domain>,
}

/// Where the verified bytes live (kept private: later phases only need
/// [`BackupPackage::extract_to`]).
pub(super) enum PackageSource {
    /// The single package zip.
    Single { zip: PathBuf },
    /// Split volume files, in `parts[]` order.
    Split { parts: Vec<PathBuf> },
}

/// An opened and fully verified backup package, ready for isolated extraction.
pub struct BackupPackage {
    pub(super) manifest: ImportManifest,
    pub(super) source: PackageSource,
    pub(super) manifest_sha256: String,
    pub(super) package_sha256: String,
    pub(super) source_set_sha256: String,
    pub(super) limits: ImportLimits,
}

impl std::fmt::Debug for BackupPackage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupPackage")
            .field("kind", &self.kind())
            .field("backup_id", &self.manifest.backup_id)
            .field("files", &self.manifest.files.len())
            .field("bytes", &self.manifest.total_bytes)
            .finish_non_exhaustive()
    }
}

impl BackupPackage {
    /// Read and verify a package from `<zip|dir>` without writing anything.
    pub fn open(from: &Path, limits: ImportLimits) -> Result<Self> {
        let metadata = match fs::symlink_metadata(from) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(GrainError::not_found(format!(
                    "备份包不存在：{}；请检查 --from 指定的路径",
                    display_name(from)
                )))
            }
            Err(error) => {
                return Err(package_read(format!(
                    "读取备份包状态失败（{}）：{error}",
                    display_name(from)
                )))
            }
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(path_escape(format!(
                "备份包路径是符号链接：{}；请使用真实文件或目录",
                display_name(from)
            )));
        }
        if file_type.is_dir() {
            open_split(from, limits)
        } else if file_type.is_file() {
            open_single(from, metadata.len(), limits)
        } else {
            Err(path_escape(format!(
                "备份包路径既不是普通文件也不是目录：{}",
                display_name(from)
            )))
        }
    }

    /// Single package or split directory (`§6.8`).
    pub fn kind(&self) -> PackageKind {
        self.manifest.kind
    }

    /// Manifest `backupId` (32 lowercase hex; the restore-id source).
    pub fn backup_id(&self) -> &str {
        &self.manifest.backup_id
    }

    /// Manifest `createdAt`.
    pub fn created_at(&self) -> &str {
        &self.manifest.created_at
    }

    /// Package content counts `{notes,secrets,files}`.
    pub fn counts(&self) -> super::super::BackupCounts {
        self.manifest.counts
    }

    /// Verified content entries, sorted by path.
    pub fn files(&self) -> &[PackageFile] {
        &self.manifest.files
    }

    /// Sum of the content bytes.
    pub fn total_bytes(&self) -> u64 {
        self.manifest.total_bytes
    }

    /// SHA-256 of the raw manifest bytes (single package: `manifest.json`,
    /// split package: `backup.json`; used by the two-phase curation binding,
    /// `§5.13`/design D7).
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }

    /// Curation `packageSha256` (`§5.13`/design D7): a hash over the package
    /// description and, for a split package, every volume hash. Single package:
    /// the SHA-256 of the raw `manifest.json` bytes. Split package: the SHA-256
    /// of the concatenation of the raw `backup.json` SHA-256 (64 lowercase hex
    /// ASCII bytes) and, in `name`-ascending order, one
    /// `name\0sha256\0bytes\n` ASCII record per `parts[]` entry (`bytes` in
    /// decimal). Binds `curation.json` to the exact package description and
    /// volume set.
    pub fn package_sha256(&self) -> &str {
        &self.package_sha256
    }

    /// Curation binding hash of the content set (design D7:
    /// `path\0sha256\0bytes` concatenated in path order, SHA-256).
    pub fn source_set_sha256(&self) -> &str {
        &self.source_set_sha256
    }

    /// Extract the verified content into `dir` and re-verify it strictly.
    ///
    /// `dir` must not exist yet (the caller owns the restore-site layout): it is
    /// created here and removed again on every failure, so a rejected package
    /// leaves no temporary content behind. On success `dir` contains exactly
    /// `notes/**` and `secrets/**` content (never the manifest or
    /// `authority.json`).
    pub fn extract_to(&self, dir: &Path) -> Result<ExtractedPackage> {
        super::extract::extract(self, dir)
    }
}

// ---------------------------------------------------------------------------
// Single package
// ---------------------------------------------------------------------------

fn open_single(zip: &Path, file_bytes: u64, limits: ImportLimits) -> Result<BackupPackage> {
    if file_bytes > limits.part_max_bytes {
        return Err(size_limit(format!(
            "单包文件 {} 字节超过 backup.partMaxBytes={} 上限（§6.8）；请改用分包或调大限额",
            file_bytes, limits.part_max_bytes
        )));
    }
    let mut archive = open_zip(zip)?;
    let manifest_index = locate_single_manifest(&mut archive)?;
    let manifest_bytes = read_entry_at(
        &mut archive,
        manifest_index,
        MAX_MANIFEST_BYTES,
        MANIFEST_FILE_NAME,
    )?;
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    let manifest = manifest_validation::parse_single(&manifest_bytes, &limits)?;

    let expected: HashMap<&str, &PackageFile> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(archive.len());
    let mut content_seen: u64 = 0;
    let mut authority_seen: u32 = 0;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_read_error)?;
        let name = entry_name(&entry)?;
        reject_entry_kind(&name, entry.is_symlink(), entry.is_dir())?;
        if !seen.insert(name.clone()) {
            return Err(package_integrity(format!("包内条目重复：{name}")));
        }
        match name.as_str() {
            MANIFEST_FILE_NAME => continue,
            AUTHORITY_FILE_NAME => {
                if entry.size() > MAX_MANIFEST_BYTES {
                    return Err(size_limit(
                        "authority.json 超过 8 MiB 上限（§6.8 防御性同限）",
                    ));
                }
                authority_seen += 1;
                if authority_seen > 1 {
                    return Err(package_integrity("单包包含多个 authority.json"));
                }
                continue;
            }
            _ => {}
        }
        let _ = paths::classify(&name)?;
        let Some(file) = expected.get(name.as_str()) else {
            return Err(package_integrity(format!(
                "包内条目不在清单 files[] 中：{name}"
            )));
        };
        if entry.size() != file.bytes {
            return Err(package_integrity(format!(
                "包内条目 {name} 声明大小 {} 与清单 {} 不符",
                entry.size(),
                file.bytes
            )));
        }
        content_seen += 1;
    }
    if content_seen as usize != manifest.files.len() {
        return Err(missing_entries_error(&manifest, &seen));
    }
    if authority_seen != 1 {
        return Err(package_integrity(
            "单包缺少 authority.json（§5.13：包内必须有一份）",
        ));
    }
    let source_set_sha256 = source_set_sha256(&manifest.files);
    let package_sha256 = compute_package_sha256(PackageKind::Single, &manifest_sha256, &[]);
    Ok(BackupPackage {
        manifest,
        source: PackageSource::Single {
            zip: zip.to_path_buf(),
        },
        manifest_sha256,
        package_sha256,
        source_set_sha256,
        limits,
    })
}

/// Locate the single `manifest.json` entry (exactly one, at the archive root).
fn locate_single_manifest(archive: &mut zip::ZipArchive<File>) -> Result<usize> {
    let mut found: Option<usize> = None;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_read_error)?;
        let name = entry_name(&entry)?;
        if name != MANIFEST_FILE_NAME {
            continue;
        }
        if entry.is_dir() {
            return Err(package_integrity("manifest.json 是目录条目"));
        }
        if entry.is_symlink() {
            return Err(path_escape("manifest.json 是符号链接条目"));
        }
        if found.is_some() {
            return Err(package_integrity("单包包含多个 manifest.json"));
        }
        found = Some(index);
    }
    found.ok_or_else(|| manifest_invalid("单包缺少 manifest.json；请确认 --from 指向完整备份包"))
}

// ---------------------------------------------------------------------------
// Split package
// ---------------------------------------------------------------------------

fn open_split(dir: &Path, limits: ImportLimits) -> Result<BackupPackage> {
    let manifest_path = dir.join(BACKUP_FILE_NAME);
    let metadata = match fs::symlink_metadata(&manifest_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(manifest_invalid(
                "分包目录缺少 backup.json；请确认 --from 指向分包的根目录",
            ))
        }
        Err(error) => {
            return Err(package_read(format!(
                "读取分包清单状态失败（{}）：{error}",
                display_name(&manifest_path)
            )))
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(path_escape("分包清单 backup.json 是符号链接；拒绝跟随"));
    }
    if !metadata.is_file() {
        return Err(manifest_invalid("分包目录的 backup.json 不是普通文件"));
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(size_limit(format!(
            "backup.json 大小 {} 字节超过 8 MiB 上限（§6.8）",
            metadata.len()
        )));
    }
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| package_read(format!("读取 backup.json 失败：{error}")))?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(size_limit("backup.json 超过 8 MiB 上限（§6.8）"));
    }
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    let manifest = manifest_validation::parse_split(&manifest_bytes, &limits)?;

    // 2.2: verify every volume's whole bytes/hash before any extraction.
    let mut part_paths: Vec<PathBuf> = Vec::with_capacity(manifest.parts.len());
    for part in &manifest.parts {
        let path = dir.join(&part.name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(part_integrity(format!(
                    "备份包缺少分包卷 {}（清单声明 {} 字节）；请确认目录完整",
                    part.name, part.bytes
                )))
            }
            Err(error) => {
                return Err(package_read(format!(
                    "读取分包卷 {} 状态失败：{error}",
                    part.name
                )))
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(path_escape(format!(
                "分包卷 {} 是符号链接；拒绝跟随",
                part.name
            )));
        }
        if !metadata.is_file() {
            return Err(part_integrity(format!("分包卷 {} 不是普通文件", part.name)));
        }
        if metadata.len() != part.bytes {
            return Err(part_integrity(format!(
                "分包卷 {} 字节数不符：清单 {}，实际 {}",
                part.name,
                part.bytes,
                metadata.len()
            )));
        }
        let actual_sha256 = sha256_file(&path)
            .map_err(|_| part_integrity(format!("读取分包卷 {} 失败", part.name)))?;
        if actual_sha256 != part.sha256 {
            return Err(part_integrity(format!(
                "分包卷 {} 的 sha256 与清单不符；请重新获取该卷",
                part.name
            )));
        }
        part_paths.push(path);
    }

    // Entry matrix: non-overlapping volumes, union == files[], authority only in
    // the first volume.
    let expected: HashMap<&str, &PackageFile> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(manifest.files.len() + 1);
    let mut content_seen: u64 = 0;
    let mut authority_seen: u32 = 0;
    for (part_index, part_path) in part_paths.iter().enumerate() {
        let part_name = &manifest.parts[part_index].name;
        let mut archive = open_zip(part_path)?;
        for index in 0..archive.len() {
            let entry = archive.by_index(index).map_err(zip_read_error)?;
            let name = entry_name(&entry)?;
            reject_entry_kind(&name, entry.is_symlink(), entry.is_dir())?;
            if !seen.insert(name.clone()) {
                return Err(package_integrity(format!(
                    "分包条目重复（{part_name}）：{name}"
                )));
            }
            if name == BACKUP_FILE_NAME || name == MANIFEST_FILE_NAME {
                return Err(package_integrity(format!(
                    "分包卷 {part_name} 内不允许清单文件：{name}"
                )));
            }
            if name == AUTHORITY_FILE_NAME {
                if part_index != 0 {
                    return Err(package_integrity(format!(
                        "authority.json 只允许出现在第 1 卷，实际出现在 {part_name}"
                    )));
                }
                if entry.size() > MAX_MANIFEST_BYTES {
                    return Err(size_limit(
                        "authority.json 超过 8 MiB 上限（§6.8 防御性同限）",
                    ));
                }
                authority_seen += 1;
                if authority_seen > 1 {
                    return Err(package_integrity("分包包包含多个 authority.json"));
                }
                continue;
            }
            let _ = paths::classify(&name)?;
            let Some(file) = expected.get(name.as_str()) else {
                return Err(package_integrity(format!(
                    "分包卷 {part_name} 内条目不在清单 files[] 中：{name}"
                )));
            };
            if entry.size() != file.bytes {
                return Err(package_integrity(format!(
                    "分包卷 {part_name} 内条目 {name} 声明大小 {} 与清单 {} 不符",
                    entry.size(),
                    file.bytes
                )));
            }
            content_seen += 1;
        }
    }
    if content_seen as usize != manifest.files.len() {
        return Err(missing_entries_error(&manifest, &seen));
    }
    if authority_seen != 1 {
        return Err(package_integrity(
            "分包包缺少 authority.json（§5.13：分包时只在第 1 卷）",
        ));
    }
    let source_set_sha256 = source_set_sha256(&manifest.files);
    let package_sha256 =
        compute_package_sha256(PackageKind::Split, &manifest_sha256, &manifest.parts);
    Ok(BackupPackage {
        manifest,
        source: PackageSource::Split { parts: part_paths },
        manifest_sha256,
        package_sha256,
        source_set_sha256,
        limits,
    })
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn missing_entries_error(manifest: &ImportManifest, seen: &HashSet<String>) -> GrainError {
    let missing: Vec<&str> = manifest
        .files
        .iter()
        .filter(|file| !seen.contains(file.path.as_str()))
        .map(|file| file.path.as_str())
        .take(3)
        .collect();
    let missing_count = manifest
        .files
        .iter()
        .filter(|file| !seen.contains(file.path.as_str()))
        .count();
    package_integrity(format!(
        "包内容与清单 files[] 不一致：声明 {} 个内容文件，实际缺少 {} 个（例如 {}）",
        manifest.files.len(),
        missing_count,
        missing.join("、")
    ))
}

/// Curation binding hash (`design D7`): for every content file in path order,
/// append `path`, NUL, lowercase-hex `sha256`, NUL, decimal `bytes`, then hash
/// the concatenation. Used by the two-phase `--curate`/`--resume` binding.
pub fn source_set_sha256(files: &[PackageFile]) -> String {
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(file.path.as_bytes());
        hasher.update([0u8]);
        hasher.update(file.sha256.as_bytes());
        hasher.update([0u8]);
        hasher.update(file.bytes.to_string().as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Curation `packageSha256` (`§5.13`: exactly the documented definition).
///
/// Single package: SHA-256 of the raw `manifest.json` bytes. Split package:
/// SHA-256 over the raw `backup.json` SHA-256 (64 lowercase hex ASCII bytes)
/// followed by one `name\0sha256\0bytes\n` ASCII record per `parts[]` entry in
/// `name`-ascending order.
pub(super) fn compute_package_sha256(
    kind: PackageKind,
    manifest_sha256: &str,
    parts: &[super::super::manifest::BackupPart],
) -> String {
    match kind {
        PackageKind::Single => manifest_sha256.to_string(),
        PackageKind::Split => {
            let mut ordered: Vec<&super::super::manifest::BackupPart> = parts.iter().collect();
            ordered.sort_by(|left, right| left.name.cmp(&right.name));
            let mut hasher = Sha256::new();
            hasher.update(manifest_sha256.as_bytes());
            for part in ordered {
                hasher.update(part.name.as_bytes());
                hasher.update([0u8]);
                hasher.update(part.sha256.as_bytes());
                hasher.update([0u8]);
                hasher.update(part.bytes.to_string().as_bytes());
                hasher.update(b"\n");
            }
            hex::encode(hasher.finalize())
        }
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(super) fn open_zip(path: &Path) -> Result<zip::ZipArchive<File>> {
    let file = File::open(path).map_err(|error| {
        package_read(format!("打开备份包失败（{}）：{error}", display_name(path)))
    })?;
    zip::ZipArchive::new(file).map_err(|error| {
        package_read(format!(
            "备份包不是可读取的 zip（{}）：{error}",
            display_name(path)
        ))
    })
}

pub(super) fn zip_read_error(error: zip::result::ZipError) -> GrainError {
    package_read(format!("读取备份包失败：{error}"))
}

pub(super) fn entry_name<R: Read + ?Sized>(entry: &zip::read::ZipFile<'_, R>) -> Result<String> {
    entry
        .name()
        .map(|name| name.into_owned())
        .map_err(|_| path_escape("包内条目名无法解码为 UTF-8"))
}

pub(super) fn reject_entry_kind(name: &str, is_symlink: bool, is_dir: bool) -> Result<()> {
    if is_symlink {
        return Err(path_escape(format!("包内不允许符号链接条目：{name}")));
    }
    if is_dir {
        return Err(package_integrity(format!("包内不允许目录条目：{name}")));
    }
    Ok(())
}

/// Read one zip entry with an upper bound (declared and actual size), so a
/// hostile `manifest.json`/`authority.json` cannot exhaust memory.
pub(super) fn read_entry_capped<R: Read>(reader: &mut R, cap: u64, label: &str) -> Result<Vec<u8>> {
    let mut bytes: Vec<u8> = Vec::new();
    reader
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| package_read(format!("读取 {label} 失败：{error}")))?;
    if bytes.len() as u64 > cap {
        return Err(size_limit(format!("{label} 超过 8 MiB 上限（§6.8）")));
    }
    Ok(bytes)
}

fn read_entry_at(
    archive: &mut zip::ZipArchive<File>,
    index: usize,
    cap: u64,
    label: &str,
) -> Result<Vec<u8>> {
    let mut entry = archive.by_index(index).map_err(zip_read_error)?;
    if entry.is_symlink() {
        return Err(path_escape(format!("{label} 是符号链接条目")));
    }
    if entry.size() > cap {
        return Err(size_limit(format!("{label} 超过 8 MiB 上限（§6.8）")));
    }
    read_entry_capped(&mut entry, cap, label)
}

/// Host-path-free display name for error messages (§7.5: no absolute paths).
fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "备份包".to_string())
}
