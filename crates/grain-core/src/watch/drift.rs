//! Drift evidence storage: `.grain/drift/<ts>/<relative path>` (`§5.9`/§6.3).
//!
//! Evidence keeps the external version of a note before the authoritative bytes
//! are restored. It never enters the index, git, or backups. This module owns
//! only filesystem layout plus the durable "restore pending" bookkeeping kept in
//! `authority.db.meta` (`§6.3` retry contract); classification lives in
//! `engine::maintenance`.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::authority::Authority;
use crate::error::{GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::platform;
use crate::types::{DriftEvidence, DriftPath};

/// `meta` key holding the durable list of failed drift restorations.
const PENDING_META_KEY: &str = "drift.restore_pending";

/// One evidence batch; a whole reconciliation pass shares one `<ts>` directory
/// (`§5.9`: 同一批事件共用一个 `<ts>` 目录).
#[derive(Debug, Clone)]
pub(crate) struct EvidenceBatch {
    pub(crate) ts: String,
    pub(crate) dir: PathBuf,
}

/// Result of enumerating evidence directories. `complete = false` means the
/// scan could not read every directory; retention *must not* delete then.
#[derive(Debug, Clone, Default)]
pub(crate) struct EvidenceScan {
    pub(crate) items: Vec<DriftEvidence>,
    pub(crate) complete: bool,
}

impl EvidenceScan {
    pub(crate) fn total_bytes(&self) -> u64 {
        self.items.iter().map(|item| item.bytes).sum()
    }

    pub(crate) fn total_paths(&self) -> usize {
        self.items.iter().map(|item| item.count).sum()
    }
}

/// A drift restoration that failed and must be retried by a later recovery run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingRestore {
    pub(crate) path: String,
    pub(crate) sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) evidence_ts: Option<String>,
    pub(crate) reason: String,
    pub(crate) updated_at: String,
}

pub(crate) fn evidence_root(data_dir: &DataDir) -> PathBuf {
    data_dir.drift_dir()
}

/// Parse `<ts>` (`YYYYMMDDTHHmmssZ`) into UTC, rejecting anything else.
pub(crate) fn parse_stamp(ts: &str) -> Option<DateTime<Utc>> {
    let parsed = NaiveDateTime::parse_from_str(ts, "%Y%m%dT%H%M%SZ").ok()?;
    Some(Utc.from_utc_datetime(&parsed))
}

/// Allocate a fresh evidence directory. When two batches would collide inside
/// the same second, shift the stamp forward so earlier evidence is never
/// overwritten.
pub(crate) fn new_batch(data_dir: &DataDir) -> Result<EvidenceBatch> {
    let base = Utc::now();
    for offset in 0..600i64 {
        let ts = (base + ChronoDuration::seconds(offset))
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let dir = evidence_root(data_dir).join(&ts);
        if !dir.exists() {
            platform::ensure_private_dir(&dir)?;
            return Ok(EvidenceBatch { ts, dir });
        }
    }
    Err(GrainError::io_reason(
        "drift_batch",
        "无法分配漂移留证目录名（同一秒内批次过多）",
    ))
}

/// Validate an evidence-relative path: only managed `notes/**` and `secrets/**`
/// entries are ever evidenced, and traversal is rejected.
fn validate_evidence_path(relative: &str) -> Result<String> {
    let normalized = crate::layout::normalize_relative(relative)?;
    let managed = normalized.starts_with("notes/") || normalized.starts_with("secrets/");
    if !managed {
        return Err(
            GrainError::invalid(format!("漂移留证路径不在受管范围内: {normalized}"))
                .with_reason("drift_path"),
        );
    }
    if let Some(rest) = normalized.strip_prefix("secrets/") {
        if rest.is_empty() || rest.contains('/') || rest.starts_with('.') {
            return Err(GrainError::invalid(format!(
                "secrets 域漂移留证只允许 secrets/*.md: {normalized}"
            ))
            .with_reason("drift_path"));
        }
    }
    Ok(normalized)
}

/// Create every directory between `root` and `parent` with private permissions.
fn ensure_private_chain(root: &Path, parent: &Path) -> Result<()> {
    let relative = parent
        .strip_prefix(root)
        .map_err(|_| GrainError::invalid("漂移留证路径越界").with_reason("drift_path"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        platform::ensure_private_dir(&current)?;
    }
    Ok(())
}

/// Copy `bytes` into this batch under the original relative path.
pub(crate) fn store_evidence(batch: &EvidenceBatch, relative: &str, bytes: &[u8]) -> Result<()> {
    let relative = validate_evidence_path(relative)?;
    let target = batch
        .dir
        .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let parent = target
        .parent()
        .ok_or_else(|| GrainError::invalid("漂移留证目标没有父目录").with_reason("drift_path"))?;
    ensure_private_chain(&batch.dir, parent)?;
    platform::atomic_write(&target, bytes)
}

fn walk_files(dir: &Path, count: &mut usize, bytes: &mut u64, incomplete: &mut bool) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            *incomplete = true;
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                *incomplete = true;
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                *incomplete = true;
                continue;
            }
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            // Never follow evidence symlinks and never delete through them.
            *incomplete = true;
            continue;
        }
        if file_type.is_dir() {
            walk_files(&path, count, bytes, incomplete);
        } else if file_type.is_file() {
            *count += 1;
            *bytes = bytes.saturating_add(metadata.len());
        } else {
            *incomplete = true;
        }
    }
}

/// Enumerate every evidence directory, newest first. Never fails: an
/// unreadable/incomplete evidence tree is reported via `complete = false` so
/// retention code refuses to delete anything.
pub(crate) fn scan_evidence(data_dir: &DataDir) -> EvidenceScan {
    let root = evidence_root(data_dir);
    let mut items = Vec::new();
    let mut complete = true;
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return EvidenceScan {
                items,
                complete: true,
            }
        }
        Err(_) => {
            return EvidenceScan {
                items,
                complete: false,
            }
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if parse_stamp(&name).is_none() {
            // A stray entry is not ours; treat the scan as incomplete so purge
            // never deletes around it (§5.9 "扫描不完整时跳过").
            complete = false;
            continue;
        }
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            complete = false;
            continue;
        }
        let mut count = 0usize;
        let mut bytes = 0u64;
        walk_files(&entry.path(), &mut count, &mut bytes, &mut complete);
        items.push(DriftEvidence {
            ts: name,
            count,
            bytes,
        });
    }
    items.sort_by(|left, right| right.ts.cmp(&left.ts));
    EvidenceScan { items, complete }
}

/// `drift show <ts>`: evidenced relative paths and sizes, path ascending.
pub(crate) fn show_evidence(data_dir: &DataDir, ts: &str) -> Result<Vec<DriftPath>> {
    if parse_stamp(ts).is_none() {
        return Err(GrainError::not_found(format!("漂移留证批次不存在: {ts}"))
            .with_reason("drift_evidence_not_found"));
    }
    let root = evidence_root(data_dir).join(ts);
    if !root.is_dir() {
        return Err(GrainError::not_found(format!("漂移留证批次不存在: {ts}"))
            .with_reason("drift_evidence_not_found"));
    }
    let mut items = Vec::new();
    collect_evidence_files(&root, &root, &mut items)?;
    items.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(items)
}

fn collect_evidence_files(root: &Path, dir: &Path, out: &mut Vec<DriftPath>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|error| {
        GrainError::io_reason(
            "drift_scan",
            format!("读取漂移留证目录失败 {}: {error}", dir.display()),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason("drift_scan", format!("读取漂移留证条目失败: {error}"))
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            GrainError::io_reason("drift_scan", format!("读取留证属性失败: {error}"))
        })?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.file_type().is_dir() {
            collect_evidence_files(root, &path, out)?;
        } else if metadata.file_type().is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| GrainError::invalid("漂移留证路径越界"))?;
            let mut parts = Vec::new();
            for component in relative.components() {
                parts.push(component.as_os_str().to_string_lossy().to_string());
            }
            out.push(DriftPath {
                path: parts.join("/"),
                bytes: metadata.len(),
            });
        }
    }
    Ok(())
}

/// Read one evidenced version (`drift restore` source / pending retry).
pub(crate) fn read_evidence(data_dir: &DataDir, ts: &str, relative: &str) -> Result<Vec<u8>> {
    let relative = validate_evidence_path(relative)?;
    if parse_stamp(ts).is_none() {
        return Err(GrainError::not_found(format!("漂移留证批次不存在: {ts}"))
            .with_reason("drift_evidence_not_found"));
    }
    let path = evidence_root(data_dir)
        .join(ts)
        .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            GrainError::not_found(format!("漂移留证不存在: {ts}/{relative}"))
                .with_reason("drift_evidence_not_found")
        } else {
            GrainError::io_reason(
                "drift_read",
                format!("读取漂移留证失败 {ts}/{relative}: {error}"),
            )
        }
    })
}

/// Retention cleanup (`drift.keepDays` + `drift.maxBytes`, oldest `<ts>` first).
/// An incomplete scan deletes nothing and returns `Ok(0)`.
pub(crate) fn purge_evidence(data_dir: &DataDir, keep_days: u64, max_bytes: u64) -> Result<u64> {
    let scan = scan_evidence(data_dir);
    if !scan.complete {
        return Ok(0);
    }
    let cutoff = Utc::now() - ChronoDuration::days(keep_days as i64);
    let mut total = scan.total_bytes();
    let mut removed = 0u64;
    // Oldest first so capacity eviction and age share the same order.
    for item in scan.items.iter().rev() {
        let Some(stamp) = parse_stamp(&item.ts) else {
            continue;
        };
        let too_old = keep_days == 0 || stamp < cutoff;
        // Appendix A: `drift.maxBytes=0` disables capacity eviction; only the
        // age policy (`keepDays`) removes evidence in that case.
        let over_capacity = max_bytes > 0 && total > max_bytes;
        if !too_old && !over_capacity {
            continue;
        }
        let dir = evidence_root(data_dir).join(&item.ts);
        fs::remove_dir_all(&dir).map_err(|error| {
            GrainError::io_reason(
                "drift_purge",
                format!("删除漂移留证失败 {}: {error}", dir.display()),
            )
        })?;
        removed += 1;
        total = total.saturating_sub(item.bytes);
    }
    Ok(removed)
}

/// Durable list of failed restorations (§6.3: retain the intent for a later run).
pub(crate) fn pending_restores(authority: &Authority) -> Result<Vec<PendingRestore>> {
    match authority.meta(PENDING_META_KEY)? {
        None => Ok(Vec::new()),
        Some(text) => serde_json::from_str(&text).map_err(|error| {
            GrainError::io_reason("drift_pending_meta", format!("漂移待还原记录损坏: {error}"))
        }),
    }
}

pub(crate) fn save_pending_restores(
    authority: &Authority,
    pending: &[PendingRestore],
) -> Result<()> {
    if pending.is_empty() {
        // Keep the key absent so a healthy vault never carries stale state.
        authority.set_meta(PENDING_META_KEY, "[]")?;
        return Ok(());
    }
    let text = serde_json::to_string(pending)
        .map_err(|error| GrainError::io_reason("drift_pending_meta", error.to_string()))?;
    authority.set_meta(PENDING_META_KEY, &text)
}

pub(crate) fn record_pending_restore(
    authority: &Authority,
    path: &str,
    sha256: &str,
    evidence_ts: Option<&str>,
    reason: &str,
) -> Result<()> {
    let mut pending = pending_restores(authority)?;
    let entry = PendingRestore {
        path: path.to_string(),
        sha256: sha256.to_string(),
        evidence_ts: evidence_ts.map(|ts| ts.to_string()),
        reason: reason.to_string(),
        updated_at: now_rfc3339(),
    };
    match pending.iter_mut().find(|item| item.path == path) {
        Some(existing) => *existing = entry,
        None => pending.push(entry),
    }
    save_pending_restores(authority, &pending)
}

/// Remove `paths` from the durable pending list (after a successful restore, or
/// when the watcher re-checks the file and finds it already authoritative).
///
/// This is the production self-heal path behind `§6.3` "保留 intent...由下次恢复
/// 收敛": a later successful reconcile/recovery must not leave `doctor` reporting
/// `drift_restore_pending` forever.
pub(crate) fn remove_pending_restores(authority: &Authority, paths: &[String]) -> Result<usize> {
    if paths.is_empty() {
        return Ok(0);
    }
    let mut pending = pending_restores(authority)?;
    let before = pending.len();
    pending.retain(|item| !paths.iter().any(|path| path == &item.path));
    let removed = before - pending.len();
    if removed > 0 {
        save_pending_restores(authority, &pending)?;
    }
    Ok(removed)
}

/// Remove one path from the durable pending list.
#[cfg(test)]
pub(crate) fn remove_pending_restore(authority: &Authority, path: &str) -> Result<()> {
    remove_pending_restores(authority, &[path.to_string()]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data
    }

    fn evidence_file(data: &DataDir, ts: &str, relative: &str) -> PathBuf {
        evidence_root(data)
            .join(ts)
            .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    #[test]
    fn stamps_are_strict() {
        assert!(parse_stamp("20261205T085500Z").is_some());
        assert!(parse_stamp("20261205T085500").is_none());
        assert!(parse_stamp("../../etc").is_none());
        assert!(parse_stamp("2026-12-05").is_none());
    }

    #[test]
    fn batch_is_shared_and_never_overwrites_previous_evidence() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let first = new_batch(&data).unwrap();
        store_evidence(&first, "notes/grain/a.md", b"external-a").unwrap();
        store_evidence(&first, "notes/grain/a.md", b"external-a-2").unwrap();
        assert_eq!(
            fs::read(evidence_file(&data, &first.ts, "notes/grain/a.md")).unwrap(),
            b"external-a-2"
        );

        let second = new_batch(&data).unwrap();
        assert_ne!(first.ts, second.ts);
        store_evidence(&second, "notes/grain/a.md", b"external-b").unwrap();
        assert_eq!(
            fs::read(evidence_file(&data, &first.ts, "notes/grain/a.md")).unwrap(),
            b"external-a-2"
        );
        assert_eq!(
            fs::read(evidence_file(&data, &second.ts, "notes/grain/a.md")).unwrap(),
            b"external-b"
        );
    }

    #[test]
    fn evidence_paths_outside_the_managed_scope_are_rejected() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let batch = new_batch(&data).unwrap();
        assert!(store_evidence(&batch, "../escape.md", b"x").is_err());
        assert!(store_evidence(&batch, ".grain/authority/authority.db", b"x").is_err());
        assert!(store_evidence(&batch, "secrets/.vault/dek", b"x").is_err());
        assert!(store_evidence(&batch, "secrets/deep/x.md", b"x").is_err());
        assert!(store_evidence(&batch, "secrets/entry.md", b"x").is_ok());
    }

    #[test]
    fn scan_show_and_read_round_trip() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let batch = new_batch(&data).unwrap();
        store_evidence(&batch, "notes/grain/a.md", b"aaa").unwrap();
        store_evidence(&batch, "notes/grain/sub/b.md", b"bbbb").unwrap();

        let scan = scan_evidence(&data);
        assert!(scan.complete);
        assert_eq!(scan.items.len(), 1);
        assert_eq!(scan.items[0].ts, batch.ts);
        assert_eq!(scan.items[0].count, 2);
        assert_eq!(scan.items[0].bytes, 7);

        let show = show_evidence(&data, &batch.ts).unwrap();
        assert_eq!(
            show,
            vec![
                DriftPath {
                    path: "notes/grain/a.md".into(),
                    bytes: 3
                },
                DriftPath {
                    path: "notes/grain/sub/b.md".into(),
                    bytes: 4
                },
            ]
        );
        assert_eq!(
            read_evidence(&data, &batch.ts, "notes/grain/a.md").unwrap(),
            b"aaa"
        );
        assert_eq!(
            read_evidence(&data, &batch.ts, "notes/grain/missing.md")
                .unwrap_err()
                .code,
            crate::error::ErrorCode::NotFound
        );
        assert!(show_evidence(&data, "20200101T000000Z").is_err());
    }

    #[test]
    fn purge_respects_age_and_capacity_and_refuses_incomplete_scans() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let root = evidence_root(&data);

        // Two old batches created by hand with fixed stamps.
        for (ts, payload) in [
            ("20200101T000000Z", b"old-1".as_slice()),
            ("20200102T000000Z", b"old-2-old-2".as_slice()),
        ] {
            let target = evidence_file(&data, ts, "notes/grain/a.md");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, payload).unwrap();
        }

        // Incomplete scan (stray file at the evidence root) deletes nothing.
        fs::write(root.join("stray"), b"x").unwrap();
        assert_eq!(purge_evidence(&data, 30, u64::MAX).unwrap(), 0);
        assert!(root.join("20200101T000000Z").exists());
        fs::remove_file(root.join("stray")).unwrap();

        // Age policy removes the oldest first.
        assert_eq!(purge_evidence(&data, 30, u64::MAX).unwrap(), 2);
        assert!(!root.join("20200101T000000Z").exists());

        // Capacity: keep newest only.
        let batch_a = new_batch(&data).unwrap();
        store_evidence(&batch_a, "notes/grain/a.md", &[0u8; 64]).unwrap();
        let batch_b = new_batch(&data).unwrap();
        store_evidence(&batch_b, "notes/grain/a.md", &[0u8; 64]).unwrap();
        // Appendix A: `max_bytes = 0` disables capacity eviction; only the age
        // policy removes evidence in that case.
        assert_eq!(purge_evidence(&data, 3650, 0).unwrap(), 0);
        assert!(batch_a.dir.exists());
        assert!(batch_b.dir.exists());
        assert_eq!(purge_evidence(&data, 3650, 64).unwrap(), 1);
        assert!(batch_b.dir.exists());
        assert!(!batch_a.dir.exists());

        // keep_days = 0 clears everything.
        assert_eq!(purge_evidence(&data, 0, u64::MAX).unwrap(), 1);
        assert_eq!(scan_evidence(&data).items.len(), 0);
    }

    #[test]
    fn pending_restores_round_trip() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let authority = Authority::open(&data).unwrap();
        assert!(pending_restores(&authority).unwrap().is_empty());

        record_pending_restore(
            &authority,
            "notes/a.md",
            "sha-a",
            Some("ts-a"),
            "sharing_violation",
        )
        .unwrap();
        record_pending_restore(&authority, "notes/b.md", "sha-b", None, "io").unwrap();
        let pending = pending_restores(&authority).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].path, "notes/a.md");
        assert_eq!(pending[0].evidence_ts.as_deref(), Some("ts-a"));

        // Updating an existing path must not duplicate it.
        record_pending_restore(&authority, "notes/a.md", "sha-a", Some("ts-b"), "retry").unwrap();
        let pending = pending_restores(&authority).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].evidence_ts.as_deref(), Some("ts-b"));

        remove_pending_restore(&authority, "notes/a.md").unwrap();
        assert_eq!(pending_restores(&authority).unwrap().len(), 1);

        // Batch removal (reconcile/recovery self-heal) removes exactly the
        // healed paths and keeps unrelated pending entries.
        record_pending_restore(&authority, "notes/b.md", "sha-b", None, "io").unwrap();
        record_pending_restore(&authority, "notes/c.md", "sha-c", None, "io").unwrap();
        assert_eq!(
            remove_pending_restores(
                &authority,
                &["notes/b.md".to_string(), "notes/missing.md".to_string()]
            )
            .unwrap(),
            1
        );
        let remaining: Vec<String> = pending_restores(&authority)
            .unwrap()
            .into_iter()
            .map(|item| item.path)
            .collect();
        assert_eq!(remaining, vec!["notes/c.md".to_string()]);
    }
}
