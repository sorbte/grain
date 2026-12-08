//! Package metadata files (`docs/architecture.md` §5.13):
//! `manifest.json` (single package), `backup.json` (split package) and
//! `authority.json`.
//!
//! The document types are shared by the writer (`p2-backup-export`) and the
//! reader (`p2-backup-restore`): there is exactly one field definition per
//! on-disk format, so the two sides cannot drift. They serialize in the fixed
//! documented field order and deserialize strictly (a missing required field is
//! a format error; unknown fields are ignored as §5.13 requires).
//!
//! Determinism rules: fixed struct field order, compact UTF-8 JSON, `LF` only
//! where the format allows newlines (compact JSON has none), `files[]` sorted by
//! `path` code point, `parts[]` sorted by name. Each file is capped at 8 MiB.

use serde::{Deserialize, Serialize};

use crate::authority::FileRecord;
use crate::error::Result;
use crate::types::Domain;

use super::limits::enforce_manifest_limit;
use super::snapshot::BackupSnapshot;
use super::{
    AUTHORITY_FILE_NAME, AUTHORITY_FILE_VERSION, BACKUP_FILE_NAME, MANIFEST_FILE_NAME,
    MANIFEST_KIND, MANIFEST_VERSION,
};

/// Stable public `counts` object of the export result (`§7.4` return shape):
/// `{notes,secrets,files}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCounts {
    pub notes: u64,
    pub secrets: u64,
    pub files: u64,
}

/// `counts` object written into `manifest.json` / `backup.json` (`§5.13`).
///
/// The single package writes only `{notes,secrets}`; the split manifest adds
/// `{files}`. One definition for both directions: `files` is absent for the
/// single package and required for the split package (the importer validates
/// the split-specific presence).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestCounts {
    pub notes: u64,
    pub secrets: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
}

/// One `parts[]` element of `backup.json` (`§5.13`): whole-volume bytes/hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPart {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

/// One `files[]` element (`{path,sha256,bytes}`), shared by both directions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// `manifest.json` v1 of a single package (`§5.13`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SingleManifest {
    pub kind: String,
    pub v: u32,
    pub backup_id: String,
    pub created_at: String,
    pub counts: ManifestCounts,
    pub files: Vec<ManifestFile>,
}

/// `backup.json` v1 of a split package (`§5.13`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SplitManifest {
    pub kind: String,
    pub v: u32,
    pub backup_id: String,
    pub created_at: String,
    pub counts: ManifestCounts,
    pub files: Vec<ManifestFile>,
    pub parts: Vec<BackupPart>,
}

/// One `authority.json` record (`§5.13`); no object bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuthorityRecord {
    pub path: String,
    pub domain: Domain,
    pub sha256: String,
    pub size: u64,
    pub written_by: String,
    pub written_at: String,
}

/// `authority.json` v1 of a package (`§5.13`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AuthorityFile {
    pub v: u32,
    pub records: Vec<AuthorityRecord>,
}

impl ManifestFile {
    /// Manifest view of one snapshot entry.
    pub(crate) fn from_entry(entry: &super::snapshot::SnapshotEntry) -> Self {
        Self {
            path: entry.path.clone(),
            sha256: entry.sha256.clone(),
            bytes: entry.size,
        }
    }
}

/// Serialize `manifest.json` for a single package.
pub(super) fn build_single_manifest(snapshot: &BackupSnapshot) -> Result<Vec<u8>> {
    let document = SingleManifest {
        kind: MANIFEST_KIND.to_string(),
        v: MANIFEST_VERSION,
        backup_id: snapshot.backup_id.clone(),
        created_at: snapshot.created_at.clone(),
        counts: ManifestCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
            files: None,
        },
        files: snapshot.manifest_files(),
    };
    let bytes = serde_json::to_vec(&document)?;
    enforce_manifest_limit(MANIFEST_FILE_NAME, bytes.len())?;
    Ok(bytes)
}

/// Serialize `backup.json` for a split package (`parts` sorted by name).
pub(super) fn build_split_manifest(
    snapshot: &BackupSnapshot,
    parts: &[BackupPart],
) -> Result<Vec<u8>> {
    let mut sorted = parts.to_vec();
    sorted.sort_by(|left, right| left.name.cmp(&right.name));
    let document = SplitManifest {
        kind: MANIFEST_KIND.to_string(),
        v: MANIFEST_VERSION,
        backup_id: snapshot.backup_id.clone(),
        created_at: snapshot.created_at.clone(),
        counts: ManifestCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
            files: Some(snapshot.counts.files),
        },
        files: snapshot.manifest_files(),
        parts: sorted,
    };
    let bytes = serde_json::to_vec(&document)?;
    enforce_manifest_limit(BACKUP_FILE_NAME, bytes.len())?;
    Ok(bytes)
}

/// Serialize `authority.json`: only the current `files` rows, no object bytes,
/// sorted by `path` code point.
pub(super) fn build_authority_file(snapshot: &BackupSnapshot) -> Result<Vec<u8>> {
    let mut records: Vec<&FileRecord> = snapshot.records.iter().collect();
    records.sort_by(|left, right| left.path.cmp(&right.path));
    let document = AuthorityFile {
        v: AUTHORITY_FILE_VERSION,
        records: records
            .into_iter()
            .map(|record| AuthorityRecord {
                path: record.path.clone(),
                domain: record.domain,
                sha256: record.sha256.clone(),
                size: record.size,
                written_by: record.written_by.clone(),
                written_at: record.written_at.clone(),
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&document)?;
    enforce_manifest_limit(AUTHORITY_FILE_NAME, bytes.len())?;
    Ok(bytes)
}

/// Estimated serialized size of the split `backup.json` before the real parts
/// exist (disk-space pre-check only; the real file is serialized and re-checked
/// against the 8 MiB cap before it is written). The per-part allowance covers
/// `{name,bytes,sha256}` JSON plus separators with a safety margin.
pub(super) fn estimate_split_manifest_len(
    snapshot: &BackupSnapshot,
    part_count: usize,
) -> Result<u64> {
    let document = SplitManifest {
        kind: MANIFEST_KIND.to_string(),
        v: MANIFEST_VERSION,
        backup_id: snapshot.backup_id.clone(),
        created_at: snapshot.created_at.clone(),
        counts: ManifestCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
            files: Some(snapshot.counts.files),
        },
        files: snapshot.manifest_files(),
        parts: Vec::new(),
    };
    let base = serde_json::to_vec(&document)?.len() as u64;
    Ok(base + part_count as u64 * 96)
}
