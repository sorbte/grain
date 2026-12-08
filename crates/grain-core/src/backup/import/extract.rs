//! Isolated extraction and strict post-extraction verification (tasks 2.3 +
//! 2.4).
//!
//! [`extract`] writes the verified package content into a caller-provided,
//! non-existing directory and then proves the result byte-for-byte:
//!
//! 1. every entry is re-checked against the `files[]` map and written with
//!    `create_new` under the validated path (no symlink following, no path
//!    escape — the path matrix ran in [`super::paths`] and again here through
//!    the manifest lookup);
//! 2. per-file streaming limits are enforced against the actual decompressed
//!    bytes (single file ≤64 MiB, total ≤`backup.maxBytes`) and the actual
//!    sha256/bytes must equal the manifest;
//! 3. the extracted tree must be **exactly** `files[]` (no extra file, no
//!    missing file) and `authority.json` must be v1 with records whose
//!    `path`/`domain`/`sha256`/`size` agree with `files[]`;
//! 4. any failure removes the directory again (no temporary residue), so a
//!    rejected package is provably zero-change for the user's data.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::storage::quota::DISK_FULL_REASON;

use super::super::limits::is_disk_full;
use super::super::manifest::AuthorityFile;
use super::super::{
    BackupCounts, AUTHORITY_FILE_NAME, AUTHORITY_FILE_VERSION, BACKUP_FILE_NAME,
    MANIFEST_FILE_NAME, MAX_CONTENT_FILE_BYTES, MAX_MANIFEST_BYTES,
};
use super::manifest::is_lower_hex;
use super::package::{
    entry_name, open_zip, read_entry_capped, reject_entry_kind, zip_read_error, BackupPackage,
    PackageFile, PackageKind, PackageSource,
};
use super::{
    manifest_version, package_extract, package_integrity, package_read, part_integrity,
    path_escape, size_limit, ImportLimits,
};

/// Bounded streaming copy buffer (never loads a file into memory).
const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Result of a successful [`BackupPackage::extract_to`](super::BackupPackage::extract_to).
#[derive(Debug, Clone)]
pub struct ExtractedPackage {
    /// Directory that now contains exactly the package content (`notes/**`,
    /// `secrets/**`); never the manifest or `authority.json`.
    pub dir: PathBuf,
    pub backup_id: String,
    pub created_at: String,
    pub kind: PackageKind,
    pub counts: BackupCounts,
    /// Verified content entries, sorted by path.
    pub files: Vec<PackageFile>,
    /// Sum of the content bytes.
    pub bytes: u64,
    /// SHA-256 of the raw manifest bytes.
    pub manifest_sha256: String,
    /// Curation binding hash of the content set (design D7).
    pub source_set_sha256: String,
}

pub(super) fn extract(package: &BackupPackage, dir: &Path) -> Result<ExtractedPackage> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {
            return Err(GrainError::conflict(format!(
                "解包目标已存在：{}；恢复现场必须使用一个全新的空目录",
                display_name(dir)
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(package_extract(format!("读取解包目标状态失败：{error}"))),
    }
    if let Err(error) = fs::create_dir_all(dir) {
        let _ = fs::remove_dir_all(dir);
        return Err(extract_io_error("创建解包目录", &error));
    }
    match extract_inner(package, dir) {
        Ok(extracted) => Ok(extracted),
        Err(error) => {
            // `dir` was created by us and only contains extracted package
            // content (never user data), so removing it is always safe.
            match fs::remove_dir_all(dir) {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(annotate_cleanup_failure(error, &cleanup_error)),
            }
        }
    }
}

fn extract_inner(package: &BackupPackage, dir: &Path) -> Result<ExtractedPackage> {
    let expected: HashMap<&str, &PackageFile> = package
        .files()
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(expected.len());
    let mut total_written: u64 = 0;
    let mut authority_bytes: Option<Vec<u8>> = None;
    match &package.source {
        PackageSource::Single { zip } => {
            let mut archive = open_zip(zip)?;
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index).map_err(zip_read_error)?;
                let name = entry_name(&entry)?;
                reject_entry_kind(&name, entry.is_symlink(), entry.is_dir())?;
                if name == MANIFEST_FILE_NAME {
                    continue;
                }
                if name == AUTHORITY_FILE_NAME {
                    if entry.is_symlink() {
                        return Err(path_escape("authority.json 是符号链接条目"));
                    }
                    if authority_bytes.is_some() {
                        return Err(package_integrity("单包包含多个 authority.json"));
                    }
                    authority_bytes = Some(read_entry_capped(
                        &mut entry,
                        MAX_MANIFEST_BYTES,
                        AUTHORITY_FILE_NAME,
                    )?);
                    continue;
                }
                let Some(file) = expected.get(name.as_str()) else {
                    return Err(package_integrity(format!(
                        "包内条目不在清单 files[] 中：{name}"
                    )));
                };
                write_content(
                    dir,
                    &mut entry,
                    file,
                    &package.limits,
                    &mut seen,
                    &mut total_written,
                )?;
            }
        }
        PackageSource::Split { parts } => {
            for (part_index, part_path) in parts.iter().enumerate() {
                let mut archive = open_zip(part_path)?;
                for index in 0..archive.len() {
                    let mut entry = archive.by_index(index).map_err(zip_read_error)?;
                    let name = entry_name(&entry)?;
                    reject_entry_kind(&name, entry.is_symlink(), entry.is_dir())?;
                    if name == MANIFEST_FILE_NAME || name == BACKUP_FILE_NAME {
                        return Err(package_integrity(format!("分包卷内不允许清单文件：{name}")));
                    }
                    if name == AUTHORITY_FILE_NAME {
                        if part_index != 0 {
                            return Err(package_integrity("authority.json 只允许出现在第 1 卷"));
                        }
                        if authority_bytes.is_some() {
                            return Err(package_integrity("分包包包含多个 authority.json"));
                        }
                        authority_bytes = Some(read_entry_capped(
                            &mut entry,
                            MAX_MANIFEST_BYTES,
                            AUTHORITY_FILE_NAME,
                        )?);
                        continue;
                    }
                    let Some(file) = expected.get(name.as_str()) else {
                        return Err(package_integrity(format!(
                            "分包卷内条目不在清单 files[] 中：{name}"
                        )));
                    };
                    write_content(
                        dir,
                        &mut entry,
                        file,
                        &package.limits,
                        &mut seen,
                        &mut total_written,
                    )?;
                }
            }
        }
    }
    if seen.len() != expected.len() {
        return Err(package_integrity(format!(
            "解包内容与清单 files[] 不一致：声明 {} 个文件，实际解出 {} 个",
            expected.len(),
            seen.len()
        )));
    }
    let authority_bytes =
        authority_bytes.ok_or_else(|| package_integrity("包内缺少 authority.json"))?;
    verify_authority(&authority_bytes, package.files())?;
    let extracted = collect_extracted_paths(dir)?;
    verify_extracted_set(&extracted, package.files())?;
    Ok(ExtractedPackage {
        dir: dir.to_path_buf(),
        backup_id: package.backup_id().to_string(),
        created_at: package.created_at().to_string(),
        kind: package.kind(),
        counts: package.counts(),
        files: package.files().to_vec(),
        bytes: package.total_bytes(),
        manifest_sha256: package.manifest_sha256().to_string(),
        source_set_sha256: package.source_set_sha256().to_string(),
    })
}

/// Stream one content entry to disk, enforcing the per-file/total limits against
/// the actual bytes and checking sha256/bytes against `files[]`.
fn write_content(
    dir: &Path,
    reader: &mut impl Read,
    file: &PackageFile,
    limits: &ImportLimits,
    seen: &mut HashSet<String>,
    total_written: &mut u64,
) -> Result<()> {
    if !seen.insert(file.path.clone()) {
        return Err(package_integrity(format!("包内条目重复：{}", file.path)));
    }
    let target = extraction_target(dir, &file.path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| extract_io_error("创建解包子目录", &error))?;
    }
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|error| extract_io_error("创建解包文件", &error))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| package_read(format!("读取包内条目 {} 失败：{error}", file.path)))?;
        if read == 0 {
            break;
        }
        written = written.saturating_add(read as u64);
        if written > file.bytes {
            return Err(part_integrity(format!(
                "包内条目 {} 解出字节多于清单声明 {}（zip 内容损坏或被篡改）",
                file.path, file.bytes
            )));
        }
        if written > MAX_CONTENT_FILE_BYTES {
            return Err(size_limit(format!(
                "包内条目 {} 超过单文件 64 MiB 上限（§6.8）",
                file.path
            )));
        }
        let next_total = total_written.saturating_add(read as u64);
        if next_total > limits.max_bytes {
            return Err(size_limit(format!(
                "解包内容总字节超过 backup.maxBytes={} 上限（§6.8）",
                limits.max_bytes
            )));
        }
        hasher.update(&buffer[..read]);
        output
            .write_all(&buffer[..read])
            .map_err(|error| extract_io_error("写出解包文件", &error))?;
        *total_written = next_total;
    }
    output
        .flush()
        .map_err(|error| extract_io_error("刷新解包文件", &error))?;
    drop(output);
    if written != file.bytes {
        return Err(part_integrity(format!(
            "包内条目 {} 解出 {} 字节与清单 {} 不符",
            file.path, written, file.bytes
        )));
    }
    let actual = hex::encode(hasher.finalize());
    if actual != file.sha256 {
        return Err(part_integrity(format!(
            "包内条目 {} 的 sha256 与清单不符；包已损坏或被篡改",
            file.path
        )));
    }
    Ok(())
}

fn extraction_target(dir: &Path, relative: &str) -> PathBuf {
    dir.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

/// Walk the extracted tree and collect every regular-file path (`/`-separated).
pub(super) fn collect_extracted_paths(root: &Path) -> Result<Vec<String>> {
    let mut files: Vec<String> = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|error| extract_io_error("读取解包目录", &error))?;
        for entry in entries {
            let entry = entry.map_err(|error| extract_io_error("读取解包目录条目", &error))?;
            let file_type = entry
                .file_type()
                .map_err(|error| extract_io_error("读取解包目录条目类型", &error))?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(package_integrity("解包目录出现非 UTF-8 文件名"));
            };
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if file_type.is_symlink() {
                return Err(path_escape(format!("解包目录出现符号链接：{relative}")));
            }
            if file_type.is_dir() {
                stack.push((entry.path(), relative));
            } else if file_type.is_file() {
                files.push(relative);
            } else {
                return Err(package_integrity(format!(
                    "解包目录出现非普通文件：{relative}"
                )));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Strict set equality between the extracted files and `files[]` (task 2.4).
pub(super) fn verify_extracted_set(extracted: &[String], files: &[PackageFile]) -> Result<()> {
    let extracted_set: BTreeSet<&str> = extracted.iter().map(String::as_str).collect();
    let expected_set: BTreeSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    if extracted_set == expected_set {
        return Ok(());
    }
    let extra: Vec<&str> = extracted_set.difference(&expected_set).copied().collect();
    let missing: Vec<&str> = expected_set.difference(&extracted_set).copied().collect();
    Err(package_integrity(format!(
        "解包内容与清单 files[] 不严格相等：多出 {} 个（例如 {}），缺少 {} 个（例如 {}）",
        extra.len(),
        extra.iter().take(3).copied().collect::<Vec<_>>().join("、"),
        missing.len(),
        missing
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join("、")
    )))
}

/// Validate `authority.json` v1 against `files[]` (task 2.4).
///
/// The authority projection is only used for validation (`§6.8`: the authority
/// is rebuilt from the files after a replace), so an inconsistent record is a
/// hard `E_INVALID` and is never trusted.
fn verify_authority(bytes: &[u8], files: &[PackageFile]) -> Result<()> {
    let document: AuthorityFile = serde_json::from_slice(bytes).map_err(|error| {
        package_integrity(format!("authority.json 解析失败（v1 结构非法）：{error}"))
    })?;
    if document.v > AUTHORITY_FILE_VERSION {
        return Err(manifest_version(format!(
            "authority.json 版本 {} 高于当前支持的 v{AUTHORITY_FILE_VERSION}；请升级 Grain 后重试",
            document.v
        )));
    }
    if document.v != AUTHORITY_FILE_VERSION {
        return Err(package_integrity(format!(
            "authority.json v 必须是 {AUTHORITY_FILE_VERSION}，实际 {}",
            document.v
        )));
    }
    let expected: HashMap<&str, &PackageFile> = files
        .iter()
        .filter(|file| file.domain.is_some())
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(document.records.len());
    for record in &document.records {
        let Some(file) = expected.get(record.path.as_str()) else {
            return Err(package_integrity(format!(
                "authority.json 记录不在 files[] 的内容集合（或指向 .vault 文件）：{}",
                record.path
            )));
        };
        if !seen.insert(record.path.as_str()) {
            return Err(package_integrity(format!(
                "authority.json 记录重复：{}",
                record.path
            )));
        }
        let Some(domain) = file.domain else {
            return Err(package_integrity(format!(
                "authority.json 记录指向非内容条目：{}",
                record.path
            )));
        };
        if record.domain != domain {
            return Err(package_integrity(format!(
                "authority.json 记录 {} 的 domain 与路径不一致",
                record.path
            )));
        }
        if record.sha256 != file.sha256 || record.size != file.bytes {
            return Err(package_integrity(format!(
                "authority.json 记录 {} 的 sha256/size 与 files[] 不符",
                record.path
            )));
        }
        if !is_lower_hex(&record.sha256, 64) {
            return Err(package_integrity(format!(
                "authority.json 记录 {} 的 sha256 必须是 64 个十六进制字符（小写）",
                record.path
            )));
        }
        if record.written_by.trim().is_empty() || record.written_at.trim().is_empty() {
            return Err(package_integrity(format!(
                "authority.json 记录 {} 缺少 written_by/written_at（v1 必填）",
                record.path
            )));
        }
    }
    if seen.len() != expected.len() {
        return Err(package_integrity(format!(
            "authority.json 记录集合与 files[] 内容集合不一致：记录 {} 条，内容 {} 条",
            seen.len(),
            expected.len()
        )));
    }
    Ok(())
}

/// Map an extraction write error: `ENOSPC` keeps the documented `disk_full`
/// reason, everything else is `E_IO`/`package_extract`.
fn extract_io_error(action: &str, error: &std::io::Error) -> GrainError {
    if is_disk_full(error) {
        return GrainError::io_reason(
            DISK_FULL_REASON,
            format!("{action}失败：磁盘空间不足（{error}）；解包已中止并清理临时目录"),
        );
    }
    package_extract(format!("{action}失败：{error}"))
}

/// Keep the original error code/reason and append the cleanup problem, so a
/// failed import never claims success and never hides the residue.
fn annotate_cleanup_failure(error: GrainError, cleanup_error: &std::io::Error) -> GrainError {
    let reason = error.reason().map(str::to_string);
    let mut annotated = GrainError::new(
        error.code,
        format!(
            "{}；清理临时解包目录失败（{cleanup_error}）；请手动检查 .grain/backup-restore 下的残留",
            error.message
        ),
    );
    if let Some(reason) = reason {
        annotated = annotated.with_reason(reason);
    }
    annotated
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "解包目标".to_string())
}
