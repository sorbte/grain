//! Single-package vs split-package decision and volume planning
//! (`docs/architecture.md` §6.8; design D4).
//!
//! Planning happens entirely on the in-memory snapshot, **before** any output
//! file/directory is created, so every limit failure is a zero-write
//! `E_INVALID`/`size_limit` (or `E_CONFLICT` for an existing target, checked by
//! the caller before planning).

use std::path::{Path, PathBuf};

use crate::config::Settings;
use crate::error::Result;

use super::limits::{
    entry_upper_bound, part_file_name, resolve_limits, size_limit, validate_content_limits,
    EffectiveLimits, PART_TAIL_BYTES,
};
use super::manifest;
use super::snapshot::BackupSnapshot;
use super::{AUTHORITY_FILE_NAME, MANIFEST_FILE_NAME};

/// What the `--out` target denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackageKind {
    /// One `.zip` file containing `manifest.json`.
    Single,
    /// A directory with `backup.json` + `part-0001.zip`, `part-0002.zip`…
    Split,
}

impl PackageKind {
    /// `--out` ending in `.zip` (exact lowercase, same on both platforms) is a
    /// single package; anything else is a split package directory (`§6.8`).
    pub(super) fn from_target(target: &Path) -> Self {
        match target.file_name().and_then(|name| name.to_str()) {
            Some(name) if name.ends_with(".zip") => PackageKind::Single,
            _ => PackageKind::Split,
        }
    }
}

/// One planned volume (or the single package file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PartPlan {
    /// `part-0001.zip` for split volumes; the final file name for a single zip.
    pub(super) name: String,
    /// Indices into `BackupSnapshot::entries`, in package (path) order.
    pub(super) entry_indices: Vec<usize>,
    pub(super) includes_authority: bool,
    pub(super) includes_manifest: bool,
    /// Conservative upper bound of the finished volume bytes (design D4).
    pub(super) estimated_bytes: u64,
    /// Explicit Zip64 opt-in for this volume (`§6.8`: part limit above the
    /// classic 4 GiB threshold → `large_file(true)`).
    pub(super) large_file: bool,
}

/// Fully planned export: everything is known before the first write.
#[derive(Debug)]
pub(super) struct ExportPlan {
    pub(super) kind: PackageKind,
    /// Final single-package path or split-package directory.
    pub(super) target: PathBuf,
    pub(super) limits: EffectiveLimits,
    pub(super) parts: Vec<PartPlan>,
    pub(super) authority_bytes: Vec<u8>,
    /// `manifest.json` bytes (single package only).
    pub(super) manifest_bytes: Option<Vec<u8>>,
    /// Upper bound of the whole package (parts + the split `backup.json`).
    pub(super) estimated_total_bytes: u64,
}

impl ExportPlan {}

/// Resolve limits and plan the package from the snapshot.
pub(super) fn plan_export(
    snapshot: &BackupSnapshot,
    settings: &Settings,
    part_max_override: Option<u64>,
    target: &Path,
) -> Result<ExportPlan> {
    let limits = resolve_limits(settings, part_max_override)?;
    validate_content_limits(&snapshot.entries)?;
    let authority_bytes = manifest::build_authority_file(snapshot)?;
    let kind = PackageKind::from_target(target);

    let authority_bound = entry_upper_bound(AUTHORITY_FILE_NAME, authority_bytes.len() as u64);

    let (parts, manifest_bytes, estimated_total_bytes) = match kind {
        PackageKind::Single => {
            let manifest_bytes = manifest::build_single_manifest(snapshot)?;
            let manifest_bound = entry_upper_bound(MANIFEST_FILE_NAME, manifest_bytes.len() as u64);
            let mut estimated = PART_TAIL_BYTES + authority_bound + manifest_bound;
            for entry in &snapshot.entries {
                estimated = estimated.saturating_add(entry_upper_bound(&entry.path, entry.size));
            }
            if estimated > limits.part_max_bytes {
                return Err(size_limit(format!(
                    "计划包大小 {estimated} 字节超过单包上限 backup.partMaxBytes={} 字节；\
                     请改用目录输出（分包）或增大 --part-max-bytes",
                    limits.part_max_bytes
                )));
            }
            let parts = vec![PartPlan {
                name: target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(MANIFEST_FILE_NAME)
                    .to_string(),
                entry_indices: (0..snapshot.entries.len()).collect(),
                includes_authority: true,
                includes_manifest: true,
                estimated_bytes: estimated,
                large_file: limits.zip64,
            }];
            (parts, Some(manifest_bytes), estimated)
        }
        PackageKind::Split => {
            let parts = plan_split(snapshot, &limits, authority_bound)?;
            let root_manifest = manifest::estimate_split_manifest_len(snapshot, parts.len())?;
            let estimated_total = parts.iter().fold(root_manifest, |total, part| {
                total.saturating_add(part.estimated_bytes)
            });
            (parts, None, estimated_total)
        }
    };

    if estimated_total_bytes > limits.max_bytes {
        return Err(size_limit(format!(
            "计划包大小 {estimated_total_bytes} 字节超过 backup.maxBytes={} 字节上限；\
             请拆分数据或调大 backup.maxBytes",
            limits.max_bytes
        )));
    }
    if parts.len() as u64 > limits.max_parts {
        return Err(size_limit(format!(
            "分包卷数 {} 超过 backup.maxParts={} 上限；请增大 --part-max-bytes",
            parts.len(),
            limits.max_parts
        )));
    }

    Ok(ExportPlan {
        kind,
        target: target.to_path_buf(),
        limits,
        parts,
        authority_bytes,
        manifest_bytes,
        estimated_total_bytes,
    })
}

/// Greedy volume packing with conservative per-entry upper bounds.
///
/// The first volume additionally carries `authority.json`, so its content
/// capacity is reduced by that entry's bound. Empty content still produces one
/// volume (which then contains only `authority.json`) so the split package is
/// always a valid volume directory.
fn plan_split(
    snapshot: &BackupSnapshot,
    limits: &EffectiveLimits,
    authority_bound: u64,
) -> Result<Vec<PartPlan>> {
    let mut parts: Vec<PartPlan> = Vec::new();
    let mut entry_indices: Vec<usize> = Vec::new();
    // Current volume estimate, always including the central-directory tail.
    let mut part_bytes = PART_TAIL_BYTES;

    for (index, entry) in snapshot.entries.iter().enumerate() {
        let bound = entry_upper_bound(&entry.path, entry.size);
        let first_volume = parts.is_empty();
        let authority_extra = if first_volume { authority_bound } else { 0 };

        // A single entry must always fit in one empty volume (otherwise the
        // package is unrepresentable; actionable E_INVALID/size_limit).
        if bound
            .saturating_add(authority_extra)
            .saturating_add(PART_TAIL_BYTES)
            > limits.part_max_bytes
        {
            return Err(size_limit(format!(
                "文件 {} 过大（{bound} 字节 + zip 开销），无法放入单卷上限 {} 字节；\
                 请增大 --part-max-bytes 或拆小该文件",
                entry.path, limits.part_max_bytes
            )));
        }

        let would_be = part_bytes
            .saturating_add(authority_extra)
            .saturating_add(bound);
        if !entry_indices.is_empty() && would_be > limits.part_max_bytes {
            // Close the current volume (add the authority entry to the first).
            parts.push(PartPlan {
                name: part_file_name(parts.len() + 1),
                entry_indices: std::mem::take(&mut entry_indices),
                includes_authority: first_volume,
                includes_manifest: false,
                estimated_bytes: part_bytes.saturating_add(authority_extra),
                large_file: limits.zip64,
            });
            part_bytes = PART_TAIL_BYTES;
        }
        entry_indices.push(index);
        part_bytes = part_bytes.saturating_add(bound);
    }

    let first_volume = parts.is_empty();
    parts.push(PartPlan {
        name: part_file_name(parts.len() + 1),
        entry_indices,
        includes_authority: first_volume,
        includes_manifest: false,
        estimated_bytes: part_bytes.saturating_add(if first_volume { authority_bound } else { 0 }),
        large_file: limits.zip64,
    });
    Ok(parts)
}
