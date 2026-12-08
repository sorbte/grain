//! Index rebuild (`docs/architecture.md` §6.5): drift guard, new generation
//! build, verification and atomic pointer switch without blocking reads.
//!
//! Order (`§6.5`):
//! 1. maintenance gate (business writes get `E_BUSY`, reads keep working);
//! 2. drift guard: compare every authoritative row with the file bytes and scan
//!    the working tree for unregistered notes; without `--accept-external` any
//!    difference is `E_CONFLICT` with at most 20 sampled `data.items` and the
//!    full `data.count`;
//! 3. `--accept-external` roll-forward: keep evidence of the authoritative
//!    version, store the disk bytes as a new object, commit
//!    `written_by=accept-external`; externally deleted paths go to trash and
//!    lose their `files` row;
//! 4. build `index/<newgen>/` from the authoritative rows (streaming);
//! 5. verify `doc_count` == authority note rows and `notes_scan` row count,
//!    write `health.json`, atomically switch `index/current`;
//! 6. release the maintenance gate. On failure the new generation is deleted,
//!    the previous one stays usable and health becomes `degraded`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{Duration as ChronoDuration, Utc};

use crate::authority::{
    intent_kind, intent_source, intent_state, new_id, trash_reason, written_by, FileRecord,
    IntentRecord, TrashRecord,
};
use crate::error::{ErrorContext, ErrorItem, GrainError, Result};
use crate::index::{BuiltWith, IndexHealth};
use crate::layout::now_rfc3339;
use crate::objects::{sha256_file, sha256_hex};
use crate::types::{Domain, IndexHealthState, RebuildResult};

use super::Engine;

/// Maximum number of conflict paths echoed in one error (`§6.5` step 2).
const CONFLICT_SAMPLE_LIMIT: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriftKind {
    /// File bytes no longer match the authoritative sha256.
    Drifted,
    /// Authoritative row without a file on disk.
    Missing,
    /// File on disk without an authoritative row.
    Unregistered,
    /// Authority object missing/corrupt for a row whose file still matches.
    Corrupt,
}

impl DriftKind {
    const fn as_str(self) -> &'static str {
        match self {
            DriftKind::Drifted => "drifted",
            DriftKind::Missing => "missing",
            DriftKind::Unregistered => "unregistered",
            DriftKind::Corrupt => "corrupt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DriftItem {
    path: String,
    kind: DriftKind,
}

/// Counts of one authority rebuild from the working tree (replace apply /
/// rollback).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuthorityRebuild {
    pub notes: usize,
    pub secrets: usize,
}

impl AuthorityRebuild {
    fn count(records: &[FileRecord]) -> Self {
        Self {
            notes: records
                .iter()
                .filter(|record| record.domain == Domain::Notes)
                .count(),
            secrets: records
                .iter()
                .filter(|record| record.domain == Domain::Secrets)
                .count(),
        }
    }
}

/// Release the maintenance gate even when the rebuild panics.
struct MaintenanceGate<'a> {
    engine: &'a Engine,
}

impl Drop for MaintenanceGate<'_> {
    fn drop(&mut self) {
        self.engine.set_maintenance(false);
    }
}

impl Engine {
    /// `index rebuild [--accept-external]`: rebuild from authoritative records
    /// and switch the current pointer only after document-count verification.
    /// Unaccepted drift returns `E_CONFLICT` with the affected paths and no
    /// rebuild (`§6.5` step 2).
    pub fn rebuild_index(&self, accept_external: bool) -> Result<RebuildResult> {
        // §10.3/local-daemon: a stuck sync window freezes writes including the
        // index rebuild; reads keep using the old generation.
        self.ensure_sync_window_writable()?;
        if self.maintenance_active() {
            return Err(GrainError::busy("已有维护任务进行中，请稍后重试"));
        }
        self.set_maintenance(true);
        let _gate = MaintenanceGate { engine: self };
        self.rebuild_index_inner(accept_external)
    }

    /// Recovery-only maintenance entry (`§6.13` step 4, backup restore sites):
    /// reconcile the authoritative rows with the working tree and rebuild the
    /// index **without** acquiring the maintenance gate, because startup recovery
    /// already holds it.
    ///
    /// Used by the backup restore-site rollback/roll-forward actions so the
    /// restored bytes win over a half-written replace: rollback moves the old
    /// `notes/`/`secrets/` back and this call rebuilds the index from those files
    /// (a `rebuilding-index` forward roll does the same for the landed package
    /// content). The replace writer's `applying` phase owns the narrower
    /// authority rebuild below.
    pub(crate) fn reconcile_restored_data(&self) -> Result<RebuildResult> {
        self.rebuild_index_inner(true)
    }

    /// Rebuild the whole `files` table from the working tree: `notes/**/*.md`
    /// (recursive) and `secrets/*.md` (top level only; `secrets/.vault/**` is
    /// never a `files` row, `§5.4`/§6.8).
    ///
    /// This is the replace writer's authority step (design D4 step 4): the old
    /// rows are discarded, every landed file gets a content object and a row with
    /// `writer` (`import` on the success path). `trash`, unfinished `intents` and
    /// the audit log are untouched, so overwrite/recycle-bin history survives the
    /// replace. The caller owns the journal phase (`applying`) and therefore the
    /// rollback direction when this fails halfway (the row swap itself is one
    /// transaction, `Authority::replace_files`).
    pub(crate) fn rebuild_authority_from_files(&self, writer: &str) -> Result<AuthorityRebuild> {
        let records = self.authority_records_from_working_tree(writer)?;
        let rebuild = AuthorityRebuild::count(&records);
        self.authority.replace_files(&records)?;
        Ok(rebuild)
    }

    /// Rollback counterpart of [`Engine::rebuild_authority_from_files`]: make the
    /// `files` rows match the restored working tree **without** writing trash
    /// history or drift evidence.
    ///
    /// A half-applied replace leaves rows that describe package content that is
    /// being removed; those rows are internal artefacts of the failed import, not
    /// user history, so they are dropped instead of being registered in `trash`
    /// (`trash` history is preserved byte-for-byte). Rows whose file and bytes
    /// are unchanged keep their original `written_by`/`written_at`; only rows
    /// that actually changed are rewritten as `accept-external` (the documented
    /// "rebuilt from file bytes" writer, `§5.4`).
    pub(crate) fn reconcile_authority_after_rollback(&self) -> Result<AuthorityRebuild> {
        let existing: BTreeMap<String, FileRecord> = self
            .authority
            .files()?
            .into_iter()
            .map(|record| (record.path.clone(), record))
            .collect();
        let scanned = self.authority_records_from_working_tree(written_by::ACCEPT_EXTERNAL)?;
        let mut records = Vec::with_capacity(scanned.len());
        for record in scanned {
            match existing.get(&record.path) {
                Some(previous)
                    if previous.sha256 == record.sha256
                        && previous.size == record.size
                        && previous.domain == record.domain =>
                {
                    records.push(previous.clone());
                }
                _ => records.push(record),
            }
        }
        let rebuild = AuthorityRebuild::count(&records);
        self.authority.replace_files(&records)?;
        Ok(rebuild)
    }

    /// Scan the working tree in the `files` scope and store one object per file
    /// with a row stamped for `writer`.
    ///
    /// Uses a **strict** scan: an unreadable directory/file aborts the rebuild
    /// instead of being silently skipped, because this rebuild replaces the whole
    /// `files` table — a transient listing failure must never erase rows for the
    /// files it could not see (the replace writer then rolls the swap back).
    fn authority_records_from_working_tree(&self, writer: &str) -> Result<Vec<FileRecord>> {
        let mut records = Vec::new();
        for path in scan_working_tree_strict(&self.data_dir)? {
            let domain = domain_of(&path).ok_or_else(|| {
                GrainError::io_reason(
                    "restore_site",
                    format!("从文件重建权威时遇到不在 notes//secrets/ 下的路径：{path}"),
                )
            })?;
            let absolute = self.data_dir.absolute(&path);
            let bytes = fs::read(&absolute).map_err(|error| {
                GrainError::io_reason(
                    "restore_site",
                    format!("从文件重建权威时读取失败（{path}）：{error}"),
                )
            })?;
            let sha256 = self.objects.put(&bytes)?;
            records.push(FileRecord {
                path,
                domain,
                sha256,
                size: bytes.len() as u64,
                written_by: writer.to_string(),
                written_at: now_rfc3339(),
            });
        }
        Ok(records)
    }

    fn rebuild_index_inner(&self, accept_external: bool) -> Result<RebuildResult> {
        let started = Instant::now();
        let mut accepted: Vec<String> = Vec::new();

        // 2. Drift guard.
        let drift = self.collect_drift()?;
        if !drift.is_empty() {
            if !accept_external {
                return Err(conflict_error(&drift));
            }
            // 3. `--accept-external` roll-forward.
            accepted = self.accept_external(&drift)?;
            let remaining = self.collect_drift()?;
            if !remaining.is_empty() {
                return Err(conflict_error(&remaining));
            }
        }

        // 4. Build the new generation from the authoritative rows (streaming).
        let files = self.authority.files()?;
        let note_files: Vec<FileRecord> = files
            .iter()
            .filter(|record| record.domain == Domain::Notes)
            .cloned()
            .collect();
        let secret_count = files
            .iter()
            .filter(|record| record.domain == Domain::Secrets)
            .count();
        let generation = self
            .index
            .current_generation()
            .unwrap_or(0)
            .saturating_add(1);
        let built_with = BuiltWith::from_settings(&self.settings);

        let docs = note_files.iter().map(|record| {
            let bytes = self.objects.get(&record.sha256)?;
            crate::search::index_doc_for(&record.path, &bytes, &self.settings)
        });
        let built =
            self.index
                .build_generation_streaming(generation, built_with, &self.settings, docs);
        let info = match built {
            Ok(info) => info,
            Err(error) => {
                self.index.discard_generation(generation);
                let _ = self
                    .index
                    .mark_health(IndexHealthState::Degraded, Some("rebuild_failed"));
                return Err(GrainError::io_reason(
                    "rebuild_failed",
                    format!("索引重建失败：{error}"),
                ));
            }
        };

        // 5. Verify against the authority row count (`§6.5` step 6).
        if info.doc_count != note_files.len() {
            self.index.discard_generation(generation);
            let _ = self
                .index
                .mark_health(IndexHealthState::Degraded, Some("rebuild_failed"));
            return Err(GrainError::io_reason(
                "rebuild_failed",
                format!(
                    "索引重建校验失败：权威 notes 行 {}，新代际文档 {}",
                    note_files.len(),
                    info.doc_count
                ),
            ));
        }
        let mut health = IndexHealth::empty(built_with);
        health.state = IndexHealthState::Ok;
        health.doc_count = info.doc_count;
        health.segments = info.segments;
        health.last_rebuild_at = Some(now_rfc3339());
        health.last_rebuild_result = Some("ok".to_string());
        health.last_rebuild_duration_ms = Some(info.duration_ms);
        health.updated_at = now_rfc3339();
        if let Err(error) = self.index.activate_generation(&info, &health) {
            self.index.discard_generation(generation);
            let _ = self
                .index
                .mark_health(IndexHealthState::Degraded, Some("rebuild_failed"));
            return Err(GrainError::io_reason(
                "rebuild_failed",
                format!("索引代际激活失败：{error}"),
            ));
        }
        self.set_index_ready(true);
        // Keep segment count under `index.maxSegments` (`§5.6` merge policy).
        if let Err(error) = self
            .index
            .maybe_merge_segments(self.settings.index_max_segments())
        {
            // Merge is a maintenance nicety, not a correctness requirement.
            self.mark_degraded(format!("index.merge_failed:{error}"));
        }

        Ok(RebuildResult {
            rows: note_files.len(),
            secrets: secret_count,
            duration_ms: started.elapsed().as_millis() as u64,
            accepted,
        })
    }

    // -----------------------------------------------------------------------------------------
    // Drift guard (`§6.5` step 2 / §6.3 classification)
    // -----------------------------------------------------------------------------------------

    fn collect_drift(&self) -> Result<Vec<DriftItem>> {
        let mut by_path: BTreeMap<String, FileRecord> = BTreeMap::new();
        for record in self.authority.files()? {
            by_path.insert(record.path.clone(), record);
        }
        let mut items: Vec<DriftItem> = Vec::new();
        for record in by_path.values() {
            if let Some(kind) = self.classify_drift_file(record) {
                items.push(DriftItem {
                    path: record.path.clone(),
                    kind,
                });
            }
        }
        for path in scan_working_tree(&self.data_dir)? {
            if !by_path.contains_key(&path) {
                items.push(DriftItem {
                    path,
                    kind: DriftKind::Unregistered,
                });
            }
        }
        items.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(items)
    }

    fn classify_drift_file(&self, record: &FileRecord) -> Option<DriftKind> {
        let absolute = self.data_dir.absolute(&record.path);
        match fs::symlink_metadata(&absolute) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(DriftKind::Missing);
            }
            Err(_) => return Some(DriftKind::Corrupt),
            Ok(metadata) if !metadata.is_file() => return Some(DriftKind::Corrupt),
            Ok(_) => {}
        }
        let actual = match sha256_file(&absolute) {
            Ok(actual) => actual,
            Err(_) => return Some(DriftKind::Corrupt),
        };
        if actual != record.sha256 {
            return Some(DriftKind::Drifted);
        }
        // File bytes match authority; the object must still be present. Full
        // object integrity is verified by the rebuild itself (it reads every
        // object), so the guard only needs the cheap presence check.
        if !self.objects.has(&record.sha256) {
            return Some(DriftKind::Corrupt);
        }
        None
    }

    // -----------------------------------------------------------------------------------------
    // `--accept-external` roll-forward (`§6.5` step 3)
    // -----------------------------------------------------------------------------------------

    fn accept_external(&self, drift: &[DriftItem]) -> Result<Vec<String>> {
        // One evidence batch per rebuild (`§5.9`: same batch shares one <ts>).
        // The batch directory is allocated lazily and created with private
        // permissions (0700 / per-user DACL) exactly like the watch evidence
        // directories; it only exists when an authoritative version is preserved.
        let mut evidence_batch: Option<PathBuf> = None;
        let mut accepted = Vec::with_capacity(drift.len());
        for item in drift {
            match item.kind {
                DriftKind::Missing => {
                    self.accept_external_delete(&item.path)?;
                }
                DriftKind::Drifted | DriftKind::Unregistered | DriftKind::Corrupt => {
                    self.accept_external_file(&item.path, &mut evidence_batch)?;
                }
            }
            accepted.push(item.path.clone());
        }
        Ok(accepted)
    }

    /// Externally deleted path: evidence + trash the old object, remove the
    /// `files` row (`§6.5` step 3 "缺失路径"). The file is not written back; a
    /// `trash restore` can undo it.
    fn accept_external_delete(&self, path: &str) -> Result<()> {
        let Some(record) = self.authority.file(path)? else {
            return Ok(());
        };
        let intent = self.prepare_accept_intent(path, None, Some(&record.sha256))?;
        let trash = TrashRecord {
            id: new_id(),
            path: record.path.clone(),
            domain: record.domain,
            sha256: record.sha256.clone(),
            size: record.size,
            deleted_at: now_rfc3339(),
            written_by: Some("accept-external".to_string()),
            reason: Some(trash_reason::EXTERNAL_DELETE.to_string()),
        };
        self.authority.trash_and_remove_file(&trash, &intent.id)?;
        self.authority.delete_intent(&intent.id)?;
        Ok(())
    }

    /// Externally added/changed path: leave the authoritative bytes as drift
    /// evidence, write the disk bytes into the object store and commit the
    /// authority row with `written_by=accept-external`.
    fn accept_external_file(&self, path: &str, evidence_batch: &mut Option<PathBuf>) -> Result<()> {
        let Some(domain) = domain_of(path) else {
            return Err(GrainError::invalid(format!(
                "登记路径必须位于 notes/ 或 secrets/ 下：{path}"
            ))
            .with_context(ErrorContext {
                path: Some(path.to_string()),
                ..Default::default()
            }));
        };
        let absolute = self.data_dir.absolute(path);
        let bytes = fs::read(&absolute).map_err(|error| {
            GrainError::io_reason(
                "accept_external",
                format!("读取外部文件失败 {}: {error}", absolute.display()),
            )
        })?;
        let new_sha = sha256_hex(&bytes);
        let previous = self.authority.file(path)?;
        if let Some(record) = &previous {
            // Keep the authoritative version before accepting the disk version.
            if let Ok(authoritative_bytes) = self.objects.get(&record.sha256) {
                let batch = evidence_batch_dir(&self.data_dir, evidence_batch)?;
                store_evidence(batch, path, &authoritative_bytes)?;
            }
        }
        self.objects.put(&bytes)?;
        let record = FileRecord {
            path: path.to_string(),
            domain,
            sha256: new_sha.clone(),
            size: bytes.len() as u64,
            written_by: "accept-external".to_string(),
            written_at: now_rfc3339(),
        };
        let old_sha = previous.as_ref().map(|record| record.sha256.clone());
        let intent = self.prepare_accept_intent(path, Some(&new_sha), old_sha.as_deref())?;
        self.authority.commit_write(
            &[record],
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        )?;
        self.authority.delete_intent(&intent.id)?;
        Ok(())
    }

    fn prepare_accept_intent(
        &self,
        path: &str,
        new_sha: Option<&str>,
        old_sha: Option<&str>,
    ) -> Result<IntentRecord> {
        let now = now_rfc3339();
        let intent = IntentRecord {
            id: new_id(),
            kind: intent_kind::ACCEPT_EXTERNAL.to_string(),
            source: intent_source::EXTERNAL.to_string(),
            path: path.to_string(),
            target_path: None,
            new_sha256: new_sha.map(str::to_string),
            old_sha256: old_sha.map(str::to_string),
            written_by: "accept-external".to_string(),
            state: intent_state::PREPARED.to_string(),
            reason: Some("rebuild --accept-external".to_string()),
            created_at: now.clone(),
            updated_at: now,
        };
        self.authority.insert_intent(&intent)?;
        Ok(intent)
    }
}

fn conflict_error(items: &[DriftItem]) -> GrainError {
    let total = items.len() as u64;
    let sample: Vec<ErrorItem> = items
        .iter()
        .take(CONFLICT_SAMPLE_LIMIT)
        .map(|item| ErrorItem::new(item.kind.as_str()).with_path(&item.path))
        .collect();
    let mut error = GrainError::conflict(
        "检测到外部修改/未登记文件；请先确认后使用 `grain index rebuild --accept-external`",
    )
    .with_items(sample);
    if let Some(data) = error.data.as_mut() {
        data.count = Some(total);
    }
    error
}

/// Allocate the `.grain/drift/<ts>/` batch directory for this rebuild.
///
/// Mirrors the watch evidence layout (`§5.9`): `<ts>` is UTC
/// `YYYYMMDDTHHmmssZ`, collisions are shifted forward, and the directory is
/// created with private permissions (0700 on Linux / current-user DACL on
/// Windows, no recursive `/T`).
fn allocate_evidence_batch(data_dir: &crate::layout::DataDir) -> Result<PathBuf> {
    let root = data_dir.drift_dir();
    let base = Utc::now();
    for offset in 0..600i64 {
        let stamp = (base + ChronoDuration::seconds(offset))
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let dir = root.join(stamp);
        if !dir.exists() {
            crate::platform::ensure_private_dir(&dir)?;
            return Ok(dir);
        }
    }
    Err(GrainError::io_reason(
        "drift_batch",
        "无法分配漂移留证目录名（同一秒内批次过多）",
    ))
}

/// Return this rebuild's evidence batch directory, creating it on first use.
fn evidence_batch_dir<'a>(
    data_dir: &crate::layout::DataDir,
    slot: &'a mut Option<PathBuf>,
) -> Result<&'a Path> {
    if slot.is_none() {
        *slot = Some(allocate_evidence_batch(data_dir)?);
    }
    Ok(slot.as_deref().expect("evidence batch just allocated"))
}

/// Create every directory between the batch root and `parent` with private
/// permissions (the batch root itself is already private, so children inherit
/// the restrictive ACL on Windows and need an explicit 0700 on Linux).
fn ensure_private_chain(batch: &Path, parent: &Path) -> Result<()> {
    let relative = parent
        .strip_prefix(batch)
        .map_err(|_| GrainError::io_reason("drift_evidence", "漂移留证路径越界"))?;
    let mut current = batch.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => current.push(part),
            _ => {
                return Err(GrainError::io_reason(
                    "drift_evidence",
                    "漂移留证路径非法（不允许绝对路径或 ..）",
                ))
            }
        }
        crate::platform::ensure_private_dir(&current)?;
    }
    Ok(())
}

/// Store one authoritative version under `.grain/drift/<ts>/<relative>` with
/// private directory (0700) and file (0600) permissions (`§5.9`).
fn store_evidence(batch: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let target = batch.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let parent = target
        .parent()
        .ok_or_else(|| GrainError::io_reason("drift_evidence", "漂移留证目标没有父目录"))?;
    ensure_private_chain(batch, parent)?;
    crate::platform::atomic_write(&target, bytes)?;
    crate::platform::set_private_perms(&target, false)?;
    Ok(())
}

fn domain_of(path: &str) -> Option<Domain> {
    if path.starts_with("notes/") {
        Some(Domain::Notes)
    } else if path.starts_with("secrets/") {
        Some(Domain::Secrets)
    } else {
        None
    }
}

/// Files in the `files` table's managed scan scope (`§5.4`/`§6.5`):
/// `notes/**/*.md` (recursive) and `secrets/*.md` (top level only — never
/// `secrets/**`, and `secrets/.vault/` is therefore out of scope).
fn scan_working_tree(data_dir: &crate::layout::DataDir) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    scan_markdown_recursive(&data_dir.notes_dir(), "notes", &mut paths)?;
    scan_markdown_top_level(&data_dir.secrets_dir(), "secrets", &mut paths)?;
    paths.sort();
    Ok(paths)
}

/// Strict variant of [`scan_working_tree`] for the replace authority rebuild.
///
/// Unlike the drift guard (which can tolerate an unreadable directory because it
/// only classifies known rows), the replace rebuild **replaces** the whole
/// `files` table from this scan: silently skipping an unreadable directory would
/// delete the rows of every file inside it. Any `read_dir`/entry error therefore
/// aborts the rebuild with `E_IO` and the caller rolls the replace back. Missing
/// domain roots mean "no files in this domain" (a fresh data directory).
fn scan_working_tree_strict(data_dir: &crate::layout::DataDir) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    scan_markdown_recursive_strict(&data_dir.notes_dir(), "notes", &mut paths)?;
    scan_markdown_top_level_strict(&data_dir.secrets_dir(), "secrets", &mut paths)?;
    paths.sort();
    Ok(paths)
}

fn scan_markdown_recursive_strict(
    root: &Path,
    prefix: &str,
    paths: &mut Vec<String>,
) -> Result<()> {
    scan_dir_strict(root, "", prefix, paths, true)
}

/// Recursive strict directory walk (see [`scan_working_tree_strict`]).
fn scan_dir_strict(
    dir: &Path,
    relative_prefix: &str,
    prefix: &str,
    paths: &mut Vec<String>,
    allow_missing: bool,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(())
        }
        Err(error) => {
            return Err(GrainError::io(format!(
                "重建权威时读取目录失败（{}）：{error}",
                dir.display()
            )))
        }
    };
    for entry in entries {
        let entry = entry
            .map_err(|error| GrainError::io(format!("重建权威时读取目录条目失败：{error}")))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| GrainError::io(format!("重建权威时读取条目类型失败：{error}")))?;
        if file_type.is_symlink() {
            continue;
        }
        let relative = if relative_prefix.is_empty() {
            name.clone()
        } else {
            format!("{relative_prefix}/{name}")
        };
        if file_type.is_dir() {
            scan_dir_strict(&entry.path(), &relative, prefix, paths, false)?;
            continue;
        }
        if !file_type.is_file() || !name.ends_with(".md") {
            continue;
        }
        paths.push(format!("{prefix}/{relative}"));
    }
    Ok(())
}
fn scan_markdown_top_level_strict(
    root: &Path,
    prefix: &str,
    paths: &mut Vec<String>,
) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let entries = fs::read_dir(root)
        .map_err(|error| GrainError::io(format!("重建权威时读取 {prefix}/ 失败：{error}")))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| GrainError::io(format!("重建权威时读取目录条目失败：{error}")))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| GrainError::io(format!("重建权威时读取条目类型失败：{error}")))?;
        if file_type.is_symlink() || !file_type.is_file() || !name.ends_with(".md") {
            continue;
        }
        paths.push(format!("{prefix}/{name}"));
    }
    Ok(())
}

/// Recursive scan used for the `notes/**/*.md` domain.
fn scan_markdown_recursive(root: &Path, prefix: &str, paths: &mut Vec<String>) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() || !name.ends_with(".md") {
                continue;
            }
            let entry_path = entry.path();
            let Ok(relative) = entry_path.strip_prefix(root) else {
                continue;
            };
            let relative = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            paths.push(format!("{prefix}/{relative}"));
        }
    }
    Ok(())
}

/// Top-level-only scan used for `secrets/*.md` (`§5.4`); directories such as
/// `secrets/.vault/` are never entered or reported.
fn scan_markdown_top_level(root: &Path, prefix: &str, paths: &mut Vec<String>) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(root)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() || !name.ends_with(".md") {
            continue;
        }
        paths.push(format!("{prefix}/{name}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::layout::DataDir;
    use crate::types::{ListQuery, SearchQuery, StoreInput};
    use std::fs;
    use tempfile::TempDir;

    struct Harness {
        _dir: TempDir,
        engine: Engine,
    }

    fn harness() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
        Harness { _dir: dir, engine }
    }

    fn store(engine: &Engine, title: &str, body: &str) -> String {
        engine
            .store_note(StoreInput {
                title: title.to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: Some("note".to_string()),
                tags: vec!["rust".to_string()],
                body: body.to_string(),
                created: None,
            })
            .unwrap()
            .path
    }

    #[test]
    fn rebuild_builds_generation_and_status_ok() {
        let harness = harness();
        store(&harness.engine, "缓存穿透", "正文一");
        store(&harness.engine, "数据库连接", "正文二");
        let result = harness.engine.rebuild_index(false).unwrap();
        assert_eq!(result.rows, 2);
        assert_eq!(result.secrets, 0);
        assert!(result.accepted.is_empty());
        assert!(result.duration_ms < 60_000);
        let status = harness.engine.index_status().unwrap();
        assert!(status.initialized);
        assert!(status.index_ready);
        assert_eq!(status.state, IndexHealthState::Ok);
        assert_eq!(status.row_count, 2);
        assert_eq!(status.last_rebuild_result.as_deref(), Some("ok"));
        assert!(status.segments >= 1);
        // Search now uses the fresh generation.
        let found = harness
            .engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        assert!(!found.index_stale);
        let listed = harness.engine.list_notes(&ListQuery::default()).unwrap();
        assert_eq!(listed.total, 2);
        assert!(!listed.index_stale);
    }

    #[test]
    fn rebuild_conflicts_on_external_change_then_accepts() {
        let harness = harness();
        let path = store(&harness.engine, "缓存穿透", "原始正文");
        harness.engine.rebuild_index(false).unwrap();
        // External modification of the working-tree file.
        let absolute = harness.engine.data_dir().absolute(&path);
        let modified = fs::read_to_string(&absolute)
            .unwrap()
            .replace("原始正文", "外部改写的正文");
        fs::write(&absolute, modified.as_bytes()).unwrap();

        let error = harness.engine.rebuild_index(false).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        let data = error.data.as_ref().unwrap();
        assert_eq!(data.count, Some(1));
        let items = data.items.as_ref().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].reason, "drifted");
        assert_eq!(items[0].path.as_deref(), Some(path.as_str()));
        // No rebuild happened: the previous generation is still current.
        assert!(harness.engine.index_status().unwrap().index_ready);

        let result = harness.engine.rebuild_index(true).unwrap();
        assert_eq!(result.accepted, vec![path.clone()]);
        let record = harness.engine.authority.file(&path).unwrap().unwrap();
        assert_eq!(record.written_by, "accept-external");
        assert_eq!(
            record.sha256,
            sha256_hex(modified.as_bytes()),
            "authority now points at the disk bytes"
        );
        // The accepted content is searchable.
        let found = harness
            .engine
            .search_notes(&SearchQuery {
                query: "外部改写的正文".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        // Evidence of the authoritative version was kept under a private batch
        // directory (`§5.9`/`§8.3`): directory 0700, evidence file 0600.
        let batches = drift_batches(&harness.engine.data_dir().drift_dir());
        assert_eq!(batches.len(), 1, "one evidence batch per rebuild");
        crate::platform::verify_private(&batches[0], true).unwrap();
        let evidence_files = walk_files(&batches[0]);
        assert!(!evidence_files.is_empty());
        for file in &evidence_files {
            crate::platform::verify_private(file, false).unwrap();
        }
    }

    #[test]
    fn working_tree_scan_scope_is_notes_recursive_and_secrets_top_level() {
        let harness = harness();
        let data_dir = harness.engine.data_dir().clone();
        let write = |relative: &str, body: &str| {
            let path = data_dir.absolute(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write("notes/grain/a.md", "a");
        write("notes/grain/sub/b.md", "b");
        write("secrets/token.md", "c");
        // Out of the managed scope: nested secrets, `.vault/`, dot files.
        write("secrets/sub/nested.md", "d");
        write("secrets/.vault/wrap.md", "e");
        write("secrets/.hidden.md", "f");
        write("notes/grain/ignore.txt", "g");

        let scanned = scan_working_tree(&data_dir).unwrap();
        assert_eq!(
            scanned,
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/sub/b.md".to_string(),
                "secrets/token.md".to_string(),
            ],
            "notes are recursive; secrets are top-level *.md only"
        );
    }

    #[test]
    fn rebuild_conflicts_on_unregistered_file_then_accepts() {
        let harness = harness();
        harness.engine.rebuild_index(false).unwrap();
        // An external file that no `files` row knows about.
        let dir = harness.engine.data_dir().root().join("notes/grain");
        fs::create_dir_all(&dir).unwrap();
        let external = dir.join("external.md");
        fs::write(
            &external,
            "---\ntitle: 外部\nproject: grain\nkeywords: [外部]\n---\n外部文件\n",
        )
        .unwrap();
        let relative = "notes/grain/external.md";

        let error = harness.engine.rebuild_index(false).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        assert_eq!(error.data.as_ref().unwrap().count, Some(1));
        assert_eq!(
            error.data.as_ref().unwrap().items.as_ref().unwrap()[0].reason,
            "unregistered"
        );

        let result = harness.engine.rebuild_index(true).unwrap();
        assert_eq!(result.accepted, vec![relative.to_string()]);
        assert_eq!(result.rows, 1);
        let record = harness.engine.authority.file(relative).unwrap().unwrap();
        assert_eq!(record.written_by, "accept-external");
        let found = harness
            .engine
            .search_notes(&SearchQuery {
                query: "外部文件".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.hits.len(), 1);
    }

    #[test]
    fn rebuild_conflicts_on_external_delete_then_trashes() {
        let harness = harness();
        let path = store(&harness.engine, "缓存穿透", "原始正文");
        harness.engine.rebuild_index(false).unwrap();
        fs::remove_file(harness.engine.data_dir().absolute(&path)).unwrap();

        let error = harness.engine.rebuild_index(false).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        assert_eq!(
            error.data.as_ref().unwrap().items.as_ref().unwrap()[0].reason,
            "missing"
        );

        let result = harness.engine.rebuild_index(true).unwrap();
        assert_eq!(result.accepted, vec![path.clone()]);
        assert_eq!(result.rows, 0);
        assert!(harness.engine.authority.file(&path).unwrap().is_none());
        let trash = harness.engine.trash_list(10, 0).unwrap();
        assert_eq!(trash.total, 1);
        assert_eq!(trash.items[0].path, path);
        assert_eq!(
            trash.items[0].reason.as_deref(),
            Some(trash_reason::EXTERNAL_DELETE)
        );
    }

    #[test]
    fn failed_rebuild_keeps_previous_generation_and_records_degraded_health() {
        let harness = harness();
        store(&harness.engine, "缓存穿透", "正文");
        harness.engine.rebuild_index(false).unwrap();
        let current = harness.engine.index().current_generation();

        // Block the next generation directory with a file so the build fails
        // after the previous generation has been published.
        let next = harness
            .engine
            .data_dir()
            .index_generation_dir(current.unwrap() + 1);
        fs::write(&next, b"not a directory").unwrap();

        let error = harness.engine.rebuild_index(false).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(error.reason(), Some("rebuild_failed"));
        assert_eq!(harness.engine.index().current_generation(), current);
        let health = harness.engine.index().health();
        assert_eq!(health.state, IndexHealthState::Degraded);
        assert_eq!(health.reason.as_deref(), Some("rebuild_failed"));
        // Reads keep serving the previous generation.
        let found = harness
            .engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        assert!(!harness.engine.maintenance_active());
    }

    #[test]
    fn rebuild_on_empty_repository_creates_usable_generation() {
        let harness = harness();
        let result = harness.engine.rebuild_index(false).unwrap();
        assert_eq!(result.rows, 0);
        let status = harness.engine.index_status().unwrap();
        assert_eq!(status.state, IndexHealthState::Ok);
        assert!(status.index_ready);
        // Zero-hit search on a fresh index is honest: no_results, not stale.
        let error = harness
            .engine
            .search_notes(&SearchQuery {
                query: "不存在的内容".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.reason(), Some("no_results"));
    }

    #[test]
    fn conflict_error_samples_at_most_twenty_but_reports_full_count() {
        let items: Vec<DriftItem> = (0..25)
            .map(|index| DriftItem {
                path: format!("notes/grain/{index}.md"),
                kind: DriftKind::Drifted,
            })
            .collect();
        let error = conflict_error(&items);
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        let data = error.data.as_ref().unwrap();
        assert_eq!(data.count, Some(25));
        assert_eq!(data.items.as_ref().unwrap().len(), CONFLICT_SAMPLE_LIMIT);
    }

    fn drift_batches(drift_dir: &Path) -> Vec<PathBuf> {
        let mut batches: Vec<PathBuf> = fs::read_dir(drift_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        batches.sort();
        batches
    }

    fn walk_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(entry.path());
                } else if file_type.is_file() {
                    files.push(entry.path());
                }
            }
        }
        files
    }
}
