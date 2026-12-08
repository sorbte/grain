//! Manifest parsing and validation (task 2.1).
//!
//! `manifest.json` (single package) and `backup.json` (split package) are
//! deserialized through the shared [`super::super::manifest`] document types the
//! exporter writes, then validated against the documented contract
//! (`docs/architecture.md` §5.13/§6.8):
//!
//! - `kind` must be `"backup"`, `v` must be `1` (`v>1` → `E_UNSUPPORTED`),
//!   `backupId` 32 lowercase hex, `createdAt` present;
//! - `files[]` must be strictly sorted by `path` code point (a duplicate or
//!   unsorted entry is `E_INVALID`), every path must pass the whitelist/safety
//!   matrix, every `sha256` is 64 lowercase hex and every `bytes` is within the
//!   per-file and total limits;
//! - `counts` must agree with `files[]` (`{notes,secrets}` for a single package,
//!   `{notes,secrets,files}` for a split package);
//! - split `parts[]` must be non-empty, name-ascending, uniquely named
//!   `part-<NNNN>.zip` volumes with valid `bytes`/sha256 and within
//!   `backup.maxParts`.

use std::collections::HashSet;

use crate::error::Result;

use super::super::limits::parse_part_file_name;
use super::super::manifest::{
    BackupPart, ManifestCounts, ManifestFile, SingleManifest, SplitManifest,
};
use super::super::{
    BackupCounts, MANIFEST_KIND, MANIFEST_VERSION, MAX_CONTENT_FILES, MAX_CONTENT_FILE_BYTES,
};
use super::package::PackageFile;
use super::paths::{self, ContentPath};
use super::{
    manifest_invalid, manifest_version, path_escape, size_limit, ImportLimits, PackageKind,
};

/// A package manifest that passed task 2.1 validation.
#[derive(Debug, Clone)]
pub(super) struct ImportManifest {
    pub(super) kind: PackageKind,
    pub(super) backup_id: String,
    pub(super) created_at: String,
    /// `{notes,secrets,files}` computed from `files[]` (validated equal to the
    /// document's own `counts`).
    pub(super) counts: BackupCounts,
    /// Content entries sorted by path.
    pub(super) files: Vec<PackageFile>,
    /// Split volumes sorted by name (`[]` for a single package).
    pub(super) parts: Vec<BackupPart>,
    /// Sum of the content bytes.
    pub(super) total_bytes: u64,
}

/// Parse and validate a single-package `manifest.json`.
pub(super) fn parse_single(bytes: &[u8], limits: &ImportLimits) -> Result<ImportManifest> {
    let document: SingleManifest = serde_json::from_slice(bytes).map_err(|error| {
        manifest_invalid(format!(
            "manifest.json 解析失败（字段缺失/类型错误）：{error}"
        ))
    })?;
    validate(
        PackageKind::Single,
        &document.kind,
        document.v,
        &document.backup_id,
        &document.created_at,
        document.counts,
        document.files,
        Vec::new(),
        limits,
    )
}

/// Parse and validate a split-package `backup.json`.
pub(super) fn parse_split(bytes: &[u8], limits: &ImportLimits) -> Result<ImportManifest> {
    let document: SplitManifest = serde_json::from_slice(bytes).map_err(|error| {
        manifest_invalid(format!(
            "backup.json 解析失败（字段缺失/类型错误）：{error}"
        ))
    })?;
    validate(
        PackageKind::Split,
        &document.kind,
        document.v,
        &document.backup_id,
        &document.created_at,
        document.counts,
        document.files,
        document.parts,
        limits,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate(
    kind: PackageKind,
    kind_value: &str,
    version: u32,
    backup_id: &str,
    created_at: &str,
    counts: ManifestCounts,
    files: Vec<ManifestFile>,
    parts: Vec<BackupPart>,
    limits: &ImportLimits,
) -> Result<ImportManifest> {
    if kind_value != MANIFEST_KIND {
        return Err(manifest_invalid(format!(
            "清单 kind 必须是 {MANIFEST_KIND:?}，实际 {kind_value:?}"
        )));
    }
    if version > MANIFEST_VERSION {
        return Err(manifest_version(format!(
            "备份包格式版本 {version} 高于当前支持的 v{MANIFEST_VERSION}；请升级 Grain 后重试"
        )));
    }
    if version != MANIFEST_VERSION {
        return Err(manifest_invalid(format!(
            "清单 v 必须是 {MANIFEST_VERSION}，实际 {version}"
        )));
    }
    if !is_lower_hex(backup_id, 32) {
        return Err(manifest_invalid(format!(
            "清单 backupId 必须是 32 个十六进制字符（小写），实际 {backup_id:?}"
        )));
    }
    if created_at.trim().is_empty() {
        return Err(manifest_invalid("清单 createdAt 不能为空"));
    }

    // --- files[] -----------------------------------------------------------
    if files.len() as u64 > MAX_CONTENT_FILES {
        return Err(size_limit(format!(
            "包内内容文件数 {} 超过上限 {MAX_CONTENT_FILES}（§6.8）",
            files.len()
        )));
    }
    let mut validated: Vec<PackageFile> = Vec::with_capacity(files.len());
    let mut collision_keys: HashSet<String> = HashSet::with_capacity(files.len());
    let mut notes: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut previous: Option<&str> = None;
    for file in &files {
        if let Some(previous) = previous {
            if file.path.as_str() <= previous {
                return Err(manifest_invalid(format!(
                    "manifest files[] 必须按 path 码点严格升序（实际出现乱序或重复：{} 之后是 {}）",
                    previous, file.path
                )));
            }
        }
        previous = Some(file.path.as_str());

        let classification = paths::classify(&file.path)?;
        if classification == ContentPath::Notes {
            notes += 1;
        }
        let key = paths::collision_key(&file.path);
        if !collision_keys.insert(key) {
            return Err(path_escape(format!(
                "包内条目在 NFC+casefold 后重复：{}（Windows/Linux 同一判定，拒绝导入）",
                file.path
            )));
        }
        if !is_lower_hex(&file.sha256, 64) {
            return Err(manifest_invalid(format!(
                "包内条目 {} 的 sha256 必须是 64 个十六进制字符（小写）",
                file.path
            )));
        }
        if file.bytes > MAX_CONTENT_FILE_BYTES {
            return Err(size_limit(format!(
                "包内条目 {} 大小 {} 字节超过单文件上限 {MAX_CONTENT_FILE_BYTES} 字节（§6.8）",
                file.path, file.bytes
            )));
        }
        total_bytes = total_bytes.saturating_add(file.bytes);
        if total_bytes > limits.max_bytes {
            return Err(size_limit(format!(
                "包内内容总字节超过 backup.maxBytes={} 上限（§6.8）",
                limits.max_bytes
            )));
        }
        let domain = classification.domain();
        validated.push(PackageFile {
            path: file.path.clone(),
            sha256: file.sha256.clone(),
            bytes: file.bytes,
            domain,
        });
    }

    // --- counts ------------------------------------------------------------
    let files_count = validated.len() as u64;
    let secrets = files_count - notes;
    if counts.notes != notes || counts.secrets != secrets {
        return Err(manifest_invalid(format!(
            "清单 counts 与 files[] 不符：清单 {{notes:{},secrets:{}}}，实际 {{notes:{notes},secrets:{secrets}}}",
            counts.notes, counts.secrets
        )));
    }
    match (kind, counts.files) {
        (PackageKind::Split, None) => {
            return Err(manifest_invalid(
                "分包清单 counts 缺少 files 字段（§5.13：{notes,secrets,files}）",
            ))
        }
        (_, Some(files_field)) if files_field != files_count => {
            return Err(manifest_invalid(format!(
                "清单 counts.files={files_field} 与 files[] 长度 {files_count} 不符"
            )))
        }
        _ => {}
    }

    // --- parts[] (split only) ---------------------------------------------
    if kind == PackageKind::Single {
        if !parts.is_empty() {
            return Err(manifest_invalid("单包 manifest.json 不应包含 parts[]"));
        }
    } else {
        validate_parts(&parts, limits)?;
    }

    Ok(ImportManifest {
        kind,
        backup_id: backup_id.to_string(),
        created_at: created_at.to_string(),
        counts: BackupCounts {
            notes,
            secrets,
            files: files_count,
        },
        files: validated,
        parts,
        total_bytes,
    })
}

fn validate_parts(parts: &[BackupPart], limits: &ImportLimits) -> Result<()> {
    if parts.is_empty() {
        return Err(manifest_invalid("分包清单 parts[] 不能为空"));
    }
    if parts.len() as u64 > limits.max_parts {
        return Err(size_limit(format!(
            "分包卷数 {} 超过 backup.maxParts={} 上限（§6.8）",
            parts.len(),
            limits.max_parts
        )));
    }
    let mut previous: Option<&str> = None;
    for part in parts {
        if let Some(previous) = previous {
            if part.name.as_str() <= previous {
                return Err(manifest_invalid(format!(
                    "分包 parts[] 必须按名称严格升序（实际出现乱序或重复：{} 之后是 {}）",
                    previous, part.name
                )));
            }
        }
        previous = Some(part.name.as_str());
        if parse_part_file_name(&part.name).is_none() {
            return Err(manifest_invalid(format!(
                "分包卷名必须是 part-<四位零填充序号>.zip，实际 {:?}",
                part.name
            )));
        }
        if !is_lower_hex(&part.sha256, 64) {
            return Err(manifest_invalid(format!(
                "分包卷 {} 的 sha256 必须是 64 个十六进制字符（小写）",
                part.name
            )));
        }
        if part.bytes == 0 {
            return Err(manifest_invalid(format!(
                "分包卷 {} 的字节数必须大于 0",
                part.name
            )));
        }
        if part.bytes > limits.part_max_bytes {
            return Err(size_limit(format!(
                "分包卷 {} 声明 {} 字节超过 backup.partMaxBytes={} 上限（§6.8）",
                part.name, part.bytes, limits.part_max_bytes
            )));
        }
    }
    Ok(())
}

/// `value` is `len` lowercase hex characters (ids and sha256 digests).
pub(super) fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
