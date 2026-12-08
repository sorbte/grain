//! Package metadata files (`docs/architecture.md` §5.13):
//! `manifest.json` (single package), `backup.json` (split package) and
//! `authority.json`.
//!
//! Determinism rules: fixed struct field order, compact UTF-8 JSON, `LF` only
//! where the format allows newlines (compact JSON has none), `files[]` sorted by
//! `path` code point, `parts[]` sorted by name. Each file is capped at 8 MiB.

use serde::{Deserialize, Serialize};

use crate::authority::FileRecord;
use crate::error::Result;
use crate::types::Domain;

use super::limits::enforce_manifest_limit;
use super::snapshot::{BackupSnapshot, SnapshotEntry};
use super::{
    AUTHORITY_FILE_NAME, AUTHORITY_FILE_VERSION, BACKUP_FILE_NAME, MANIFEST_FILE_NAME,
    MANIFEST_KIND, MANIFEST_VERSION,
};

/// Stable manifest `counts` object (`§5.13`): `files` is additive for the result
/// shape and the split manifest; the single `manifest.json` writes only
/// `{notes,secrets}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCounts {
    pub notes: u64,
    pub secrets: u64,
    pub files: u64,
}

/// One `parts[]` element of `backup.json` (`§5.13`): whole-volume bytes/hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPart {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

/// One `files[]` element (`{path,sha256,bytes}`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestFile<'a> {
    pub(crate) path: &'a str,
    pub(crate) sha256: &'a str,
    pub(crate) bytes: u64,
}

impl<'a> ManifestFile<'a> {
    pub(crate) fn from_entry(entry: &'a SnapshotEntry) -> Self {
        Self {
            path: &entry.path,
            sha256: &entry.sha256,
            bytes: entry.size,
        }
    }
}

#[derive(Debug, Serialize)]
struct ManifestCounts {
    notes: u64,
    secrets: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SingleManifest<'a> {
    kind: &'static str,
    v: u32,
    backup_id: &'a str,
    created_at: &'a str,
    counts: ManifestCounts,
    files: Vec<ManifestFile<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SplitCounts {
    notes: u64,
    secrets: u64,
    files: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SplitManifest<'a> {
    kind: &'static str,
    v: u32,
    backup_id: &'a str,
    created_at: &'a str,
    counts: SplitCounts,
    files: Vec<ManifestFile<'a>>,
    parts: Vec<BackupPart>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthorityRecord<'a> {
    path: &'a str,
    domain: Domain,
    sha256: &'a str,
    size: u64,
    written_by: &'a str,
    written_at: &'a str,
}

#[derive(Debug, Serialize)]
struct AuthorityFile<'a> {
    v: u32,
    records: Vec<AuthorityRecord<'a>>,
}

/// Serialize `manifest.json` for a single package.
pub(super) fn build_single_manifest(snapshot: &BackupSnapshot) -> Result<Vec<u8>> {
    let document = SingleManifest {
        kind: MANIFEST_KIND,
        v: MANIFEST_VERSION,
        backup_id: &snapshot.backup_id,
        created_at: &snapshot.created_at,
        counts: ManifestCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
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
        kind: MANIFEST_KIND,
        v: MANIFEST_VERSION,
        backup_id: &snapshot.backup_id,
        created_at: &snapshot.created_at,
        counts: SplitCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
            files: snapshot.counts.files,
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
                path: &record.path,
                domain: record.domain,
                sha256: &record.sha256,
                size: record.size,
                written_by: &record.written_by,
                written_at: &record.written_at,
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
        kind: MANIFEST_KIND,
        v: MANIFEST_VERSION,
        backup_id: &snapshot.backup_id,
        created_at: &snapshot.created_at,
        counts: SplitCounts {
            notes: snapshot.counts.notes,
            secrets: snapshot.counts.secrets,
            files: snapshot.counts.files,
        },
        files: snapshot.manifest_files(),
        parts: Vec::new(),
    };
    let base = serde_json::to_vec(&document)?.len() as u64;
    Ok(base + part_count as u64 * 96)
}
