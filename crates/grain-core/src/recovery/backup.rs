//! Backup restore-site convergence during startup recovery
//! (`docs/architecture.md` §6.13 step 4, §5.10/§5.13; OpenSpec change
//! `p2-backup-restore`, task 3.2).
//!
//! Recovery scans `.grain/backup-restore/*/` before the daemon reports ready and
//! applies the documented phase table:
//!
//! | phase | action |
//! |---|---|
//! | `staging` / `validated` | clean the residual site (no user data was written) |
//! | `completed` / `rolled-back` | clean the residual site |
//! | `moving-aside` / `applying` / `rolling-back` | roll back: move old data back, delete new data |
//! | `rebuilding-index` | roll forward **after** the index rebuild (`complete_forward_sites`) |
//! | unknown/corrupt | change no data, keep the site, report/degrade |
//!
//! A `curation-pending.json` site is a legitimate pending scene and is skipped
//! entirely (`--resume`/explicit cleanup owns it). Convergence is idempotent:
//! the journal is advanced to `rolling-back` before any move, every step is
//! guarded by path existence, and a site is only removed after the action and
//! the journal write succeeded.
//!
//! ## Shared with the writers and `--offline`
//!
//! The merge/replace/curate writers (tasks 4.x/5.x/7.x) are implemented in
//! `backup::import`; their journal/site/rollback/forward-roll helpers live there
//! so this module and the writer cannot drift. This module owns the startup scan
//! and calls the shared `rollback_replace_site` / `complete_replace_forward`
//! implementations from `backup::import::replace`.
//!
//! The same convergence is reused by `--offline` import
//! (`backup::import::offline::OfflineSession::open`, verify W-1): before an
//! offline import runs, it holds the exclusive data-directory lock and converges
//! crashed restore sites exactly like a daemon start would, so the next daemon
//! start can never silently roll the new import back. Unit/e2e coverage for every
//! phase lives in `crates/grain-core` and
//! `crates/grain/tests/e2e_acceptance.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::backup::{
    complete_replace_forward, read_journal, remove_restore_site, restore_site_dirs,
    rollback_replace_site, JournalPhase, CURATION_PENDING_FILE_NAME,
};
use crate::engine::Engine;
use crate::error::Result;
use crate::watch;

/// Domain directories a replace moves aside (`§5.10`); only the restore-site
/// tests need it now that the rollback algorithm is shared with the writer.
#[cfg(test)]
const ROOT_DOMAIN_DIRS: [&str; 2] = ["notes", "secrets"];

/// Result of the step-4 scan.
#[derive(Debug, Default)]
pub(crate) struct BackupSiteConvergence {
    /// Entries seen under `.grain/backup-restore/`.
    pub seen: usize,
    /// Sites cleaned up or rolled back in this pass.
    pub converged: usize,
    /// Sites kept for manual action (unknown phase, failed rollback/cleanup).
    pub kept: usize,
    /// Pending-curation sites skipped by cleanup.
    pub curation_pending: usize,
    /// `rebuilding-index` sites to complete after the index rebuild (step 7).
    pub forward: Vec<PathBuf>,
    /// Human-actionable recovery reasons (never secrets/absolute paths).
    pub reasons: Vec<String>,
}

/// Converge every restore site that can be handled in step 4. Rolls forward are
/// only collected here; the caller completes them after the index rebuild by
/// calling [`complete_forward_sites`].
pub(crate) fn converge_sites(engine: &Engine) -> Result<BackupSiteConvergence> {
    let mut outcome = BackupSiteConvergence::default();
    for site in restore_site_dirs(engine.data_dir())? {
        outcome.seen += 1;
        let name = entry_name(&site);
        let metadata = match fs::symlink_metadata(&site) {
            Ok(metadata) => metadata,
            Err(error) => {
                outcome.kept += 1;
                outcome
                    .reasons
                    .push(format!("backup_site_unreadable:{name}"));
                engine.mark_degraded("backup.site_unrecoverable");
                log_site(
                    engine,
                    "recovery.backup_site_kept",
                    &name,
                    Some(&error.to_string()),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            // `backup-restore/` only ever contains restore sites; anything else
            // is unexpected and must not be removed automatically.
            outcome.kept += 1;
            outcome
                .reasons
                .push(format!("backup_site_unrecognized:{name}"));
            engine.mark_degraded("backup.site_unrecoverable");
            log_site(engine, "recovery.backup_site_kept", &name, None);
            continue;
        }
        if site.join(CURATION_PENDING_FILE_NAME).is_file() {
            outcome.curation_pending += 1;
            outcome
                .reasons
                .push(format!("backup_curation_site_pending:{name}"));
            log_site(engine, "recovery.backup_site_curation_pending", &name, None);
            continue;
        }

        match read_journal(&site) {
            // A directory without a journal can only be a pre-staging residue
            // (the journal is written immediately after site creation). It holds
            // extracted package content at most, never user data.
            Ok(None) => {
                if let Err(error) = remove_restore_site(&site) {
                    outcome.kept += 1;
                    outcome
                        .reasons
                        .push(format!("backup_site_cleanup_failed:{name}"));
                    engine.mark_degraded("backup.site_cleanup_failed");
                    log_site(
                        engine,
                        "recovery.backup_site_cleanup_failed",
                        &name,
                        Some(&watch::short_reason(&error)),
                    );
                } else {
                    outcome.converged += 1;
                    outcome
                        .reasons
                        .push(format!("backup_site_residual_cleaned:{name}"));
                    log_site(engine, "recovery.backup_site_cleaned", &name, None);
                }
            }
            Ok(Some(journal)) => match journal.phase {
                JournalPhase::Staging
                | JournalPhase::Validated
                | JournalPhase::Completed
                | JournalPhase::RolledBack => {
                    if let Err(error) = remove_restore_site(&site) {
                        outcome.kept += 1;
                        outcome
                            .reasons
                            .push(format!("backup_site_cleanup_failed:{name}"));
                        engine.mark_degraded("backup.site_cleanup_failed");
                        log_site(
                            engine,
                            "recovery.backup_site_cleanup_failed",
                            &name,
                            Some(&watch::short_reason(&error)),
                        );
                    } else {
                        outcome.converged += 1;
                        outcome.reasons.push(format!(
                            "backup_site_cleaned:{name}:{}",
                            journal.phase.as_str()
                        ));
                        log_site(engine, "recovery.backup_site_cleaned", &name, None);
                    }
                }
                JournalPhase::MovingAside | JournalPhase::Applying | JournalPhase::RollingBack => {
                    // The writer and startup recovery share one algorithm (`§6.13`;
                    // task 5.4): moving old directories back, deleting half-applied
                    // new data, reconciling the authority with the restored files and
                    // rebuilding the index. Idempotent, journal-driven.
                    match rollback_replace_site(engine, &site, &journal) {
                        Ok(_) => {
                            outcome.converged += 1;
                            outcome.reasons.push(format!(
                                "backup_site_rolled_back:{name}:{}",
                                journal.phase.as_str()
                            ));
                            log_site(engine, "recovery.backup_site_rolled_back", &name, None);
                        }
                        Err(error) => {
                            outcome.kept += 1;
                            outcome
                                .reasons
                                .push(format!("backup_site_rollback_failed:{name}"));
                            engine.mark_degraded("backup.site_rollback_failed");
                            log_site(
                                engine,
                                "recovery.backup_site_rollback_failed",
                                &name,
                                Some(&watch::short_reason(&error)),
                            );
                        }
                    }
                }
                JournalPhase::RebuildingIndex => {
                    outcome
                        .reasons
                        .push(format!("backup_site_forward_pending:{name}"));
                    outcome.forward.push(site);
                }
            },
            // Corrupt journal / unknown phase / future version: never guess and
            // never change data. Keep the site and let doctor surface it.
            Err(error) => {
                outcome.kept += 1;
                outcome
                    .reasons
                    .push(format!("backup_site_unrecognized:{name}"));
                engine.mark_degraded("backup.site_unrecoverable");
                log_site(
                    engine,
                    "recovery.backup_site_kept",
                    &name,
                    Some(&watch::short_reason(&error)),
                );
            }
        }
    }
    Ok(outcome)
}

/// Complete `rebuilding-index` sites after the index rebuild (`§6.13` step 4/7).
///
/// The new data is already in place and the authority was rebuilt before the
/// crash; the shared replace forward-roll rebuilds the index from those rows,
/// writes the preserved-data `marker.json`, marks the journal `completed` and
/// removes the site — exactly once. A failure keeps the journal and the site so
/// the next startup retries.
pub(crate) fn complete_forward_sites(engine: &Engine, sites: &[PathBuf]) -> (usize, Vec<String>) {
    let mut completed = 0usize;
    let mut reasons = Vec::new();
    for site in sites {
        let name = entry_name(site);
        let journal = match read_journal(site) {
            Ok(Some(journal)) => journal,
            Ok(None) => {
                reasons.push(format!("backup_site_forward_missing:{name}"));
                engine.mark_degraded("backup.site_forward_failed");
                continue;
            }
            Err(error) => {
                reasons.push(format!("backup_site_forward_failed:{name}"));
                engine.mark_degraded("backup.site_forward_failed");
                log_site(
                    engine,
                    "recovery.backup_site_forward_failed",
                    &name,
                    Some(&watch::short_reason(&error)),
                );
                continue;
            }
        };
        if journal.phase != JournalPhase::RebuildingIndex {
            // It converged through another path in this pass; nothing to do.
            continue;
        }
        // Shared with the replace writer so the two paths cannot drift (`§6.13`).
        match complete_replace_forward(engine, site, &journal) {
            Ok(()) => {
                completed += 1;
                reasons.push(format!("backup_site_forwarded:{name}"));
                log_site(engine, "recovery.backup_site_forwarded", &name, None);
            }
            Err(error) => {
                reasons.push(format!("backup_site_forward_failed:{name}"));
                engine.mark_degraded("backup.site_forward_failed");
                log_site(
                    engine,
                    "recovery.backup_site_forward_failed",
                    &name,
                    Some(&watch::short_reason(&error)),
                );
            }
        }
    }
    (completed, reasons)
}

fn entry_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "backup-restore".to_string())
}

fn log_site(engine: &Engine, event: &str, name: &str, detail: Option<&str>) {
    let mut fields = serde_json::json!({ "site": name });
    if let Some(detail) = detail {
        fields["reason"] = serde_json::Value::String(detail.to_string());
    }
    watch::log_event(engine, event, fields);
}

impl BackupSiteConvergence {
    /// Convenience for tests/doctor: sites that need the step-7 forward check.
    #[cfg(test)]
    fn forward_count(&self) -> usize {
        self.forward.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::FileRecord;
    use crate::backup::{
        allocate_backup_snapshot_at, create_restore_site, write_journal, write_replace_marker,
        BackupCounts, MarkerCounts, ReplaceMarker, RestoreJournal,
    };
    use crate::config::Settings;
    use crate::layout::DataDir;
    use crate::types::{Domain, HealthState};
    use chrono::{DateTime, Utc};
    use tempfile::tempdir;

    const RESTORE_ID: &str = "0123456789abcdef0123456789abcdef";
    const SOURCE: &str = "/backups/grain.zip";
    const NOTE_OLD: &str = "---\ntitle: Old\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nold body\n";
    const NOTE_NEW: &str = "---\ntitle: New\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-08\nupdated: 2026-12-08\n---\n\nnew body\n";

    struct Harness {
        _dir: tempfile::TempDir,
        engine: Engine,
    }

    impl Harness {
        fn root(&self) -> &Path {
            self.engine.data_dir().root()
        }
    }

    fn harness() -> Harness {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let mut settings = Settings::new();
        settings
            .set("daemon.port", serde_json::json!(47821))
            .unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();
        engine.set_lifecycle(HealthState::Ready);
        Harness { _dir: dir, engine }
    }

    fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn read_file(root: &Path, relative: &str) -> Option<Vec<u8>> {
        fs::read(root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))).ok()
    }

    fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    stack.push(path);
                } else {
                    let relative = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    files.push((relative, fs::read(&path).unwrap()));
                }
            }
        }
        files.sort();
        files
    }

    /// Snapshot only the user content domains (`notes/`, `secrets/`); recovery
    /// writes logs/index/db state, which is not "user data changed".
    fn user_data(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        for domain in ROOT_DOMAIN_DIRS {
            let mut stack = vec![root.join(domain)];
            while let Some(current) = stack.pop() {
                let Ok(entries) = fs::read_dir(&current) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if entry
                        .file_type()
                        .map(|file_type| file_type.is_dir())
                        .unwrap_or(false)
                    {
                        stack.push(path);
                    } else {
                        let relative = path
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        files.push((relative, fs::read(&path).unwrap()));
                    }
                }
            }
        }
        files.sort();
        files
    }

    fn add_authority_entry(harness: &Harness, relative: &str, bytes: &[u8]) {
        let sha = harness.engine.objects().put(bytes).unwrap();
        harness
            .engine
            .authority()
            .upsert_file(&FileRecord {
                path: relative.to_string(),
                domain: Domain::Notes,
                sha256: sha,
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: "2026-12-08T00:00:00.000Z".to_string(),
            })
            .unwrap();
    }

    fn counts() -> BackupCounts {
        BackupCounts {
            notes: 1,
            secrets: 0,
            files: 1,
        }
    }

    fn new_journal(phase: JournalPhase, backup_dir: Option<&str>) -> RestoreJournal {
        let mut journal = RestoreJournal::new_at(
            RESTORE_ID,
            crate::backup::MODE_REPLACE,
            counts(),
            "2026-12-08T00:00:00.000Z",
        );
        journal.phase = phase;
        journal.backup_dir = backup_dir.map(str::to_string);
        journal.source_zip = Some(SOURCE.to_string());
        journal
    }

    fn journal_with_progress(
        phase: JournalPhase,
        backup_dir: &str,
        moved_aside: &[&str],
    ) -> RestoreJournal {
        let mut journal = new_journal(phase, Some(backup_dir));
        journal.moved_aside = Some(
            moved_aside
                .iter()
                .map(|domain| domain.to_string())
                .collect(),
        );
        journal
    }

    fn create_site(harness: &Harness, journal: &RestoreJournal) -> PathBuf {
        let site = create_restore_site(harness.engine.data_dir(), RESTORE_ID).unwrap();
        write_journal(site.path(), journal).unwrap();
        site.path().to_path_buf()
    }

    fn create_backup_dir(harness: &Harness) -> (crate::backup::BackupSnapshotDir, String) {
        let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-08T09:30:15.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let snapshot = allocate_backup_snapshot_at(harness.engine.data_dir(), now).unwrap();
        snapshot.create().unwrap();
        let name = snapshot.name().to_string();
        (snapshot, name)
    }

    fn site_entries(harness: &Harness) -> Vec<String> {
        fs::read_dir(harness.engine.data_dir().backup_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // cleanup phases
    // -----------------------------------------------------------------------

    #[test]
    fn staging_and_validated_sites_are_cleaned_without_touching_user_data() {
        for phase in [JournalPhase::Staging, JournalPhase::Validated] {
            let harness = harness();
            write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
            let before = user_data(harness.root());
            let journal = new_journal(phase, None);
            let site = create_site(&harness, &journal);

            let outcome = converge_sites(&harness.engine).unwrap();
            assert_eq!(outcome.seen, 1);
            assert_eq!(outcome.converged, 1);
            assert_eq!(outcome.kept, 0);
            assert!(!site.exists(), "{phase:?} 现场必须清理");
            assert_eq!(before, user_data(harness.root()), "{phase:?} 用户数据不变");
            // Idempotent: a second pass has nothing to do.
            let second = converge_sites(&harness.engine).unwrap();
            assert_eq!(second.seen, 0);
        }
    }

    #[test]
    fn completed_rolled_back_and_journal_less_residue_are_cleaned() {
        let harness = harness();
        for phase in [JournalPhase::Completed, JournalPhase::RolledBack] {
            let journal = new_journal(phase, None);
            let site = create_site(&harness, &journal);
            let outcome = converge_sites(&harness.engine).unwrap();
            assert_eq!(outcome.converged, 1);
            assert!(!site.exists());
        }
        // A directory without any journal is a pre-staging residue.
        let residue = harness.engine.data_dir().backup_dir().join("residue-site");
        fs::create_dir_all(residue.join("data/notes")).unwrap();
        fs::write(residue.join("data/notes/a.md"), NOTE_NEW).unwrap();
        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.seen, 1);
        assert_eq!(outcome.converged, 1);
        assert!(!residue.exists());
        assert!(site_entries(&harness).is_empty());
    }

    #[test]
    fn curation_pending_site_is_preserved() {
        let harness = harness();
        let site = create_restore_site(harness.engine.data_dir(), RESTORE_ID).unwrap();
        let pending = serde_json::json!({
            "v": 1,
            "restoreId": RESTORE_ID,
            "packageSha256": "0".repeat(64),
            "sourceSetSha256": "1".repeat(64),
            "createdAt": "2026-12-08T00:00:00.000Z",
            "fileCount": 1,
            "bytes": 10,
        });
        fs::write(
            site.curation_pending_path(),
            serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
        fs::create_dir_all(site.data_path()).unwrap();
        fs::write(site.data_path().join("marker"), b"content").unwrap();

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.seen, 1);
        assert_eq!(outcome.curation_pending, 1);
        assert_eq!(outcome.converged, 0);
        assert!(site.path().is_dir(), "待梳理现场必须保留");
        assert!(site.curation_pending_path().is_file());
        assert_eq!(outcome.forward_count(), 0);
    }

    #[test]
    fn a_corrupt_or_unknown_journal_changes_nothing_and_keeps_the_site() {
        let harness = harness();
        write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        let site = create_site(&harness, &new_journal(JournalPhase::Validated, None));
        fs::write(site.join("journal.json"), b"{ broken").unwrap();
        let before = user_data(harness.root());
        let files_in_site = snapshot(&site);

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.seen, 1);
        assert_eq!(outcome.converged, 0);
        assert_eq!(outcome.kept, 1);
        assert!(site.is_dir(), "损坏 journal 现场必须保留");
        assert_eq!(before, user_data(harness.root()), "不得改用户数据");
        assert_eq!(files_in_site, snapshot(&site), "不得清理现场内容");
        assert!(harness.engine.is_degraded());
    }

    #[test]
    fn forward_phase_is_collected_not_completed_in_step_four() {
        let harness = harness();
        let journal = new_journal(JournalPhase::RebuildingIndex, None);
        let site = create_site(&harness, &journal);
        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.forward_count(), 1);
        assert_eq!(outcome.converged, 0);
        assert!(site.is_dir(), "前滚现场在重建索引前必须保留");
        assert!(outcome
            .reasons
            .iter()
            .any(|reason| reason.starts_with("backup_site_forward_pending")));
    }

    // -----------------------------------------------------------------------
    // rollback phases
    // -----------------------------------------------------------------------

    /// `moving-aside` crash: old notes moved into backup-<ts>/, secrets not yet
    /// moved, no new data applied. Rollback moves notes back and leaves secrets.
    #[test]
    fn moving_aside_rollback_moves_old_entries_back() {
        let harness = harness();
        write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        write_file(harness.root(), "secrets/keep.md", b"old secret shell");
        let (backup, backup_name) = create_backup_dir(&harness);
        fs::rename(harness.root().join("notes"), backup.path().join("notes")).unwrap();
        let journal = journal_with_progress(JournalPhase::MovingAside, &backup_name, &["notes"]);
        let site = create_site(&harness, &journal);

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.converged, 1, "reasons: {:?}", outcome.reasons);
        assert!(!site.exists());
        assert_eq!(
            read_file(harness.root(), "notes/grain/old.md"),
            Some(NOTE_OLD.as_bytes().to_vec())
        );
        assert_eq!(
            read_file(harness.root(), "secrets/keep.md"),
            Some(b"old secret shell".to_vec()),
            "尚未搬移的 secrets 原地保留"
        );
        assert!(backup.path().is_dir(), "backup-<ts> 永不自动删除");
        assert!(!backup.path().join("notes").exists());
    }

    /// `applying` crash: old notes/secrets moved aside, new data partially in
    /// place and the authority already rebuilt for it. Rollback deletes the new
    /// bytes, moves the old ones back and rebuilds the authority from them.
    #[test]
    fn applying_rollback_deletes_new_data_and_restores_old_authority() {
        let harness = harness();
        write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        let (backup, backup_name) = create_backup_dir(&harness);
        fs::rename(harness.root().join("notes"), backup.path().join("notes")).unwrap();
        // New (half-applied) data + authority rows pointing at it.
        write_file(harness.root(), "notes/grain/new.md", NOTE_NEW.as_bytes());
        fs::write(harness.root().join("secrets/new.md"), b"new secret shell").unwrap();
        add_authority_entry(&harness, "notes/grain/new.md", NOTE_NEW.as_bytes());
        harness
            .engine
            .authority()
            .upsert_file(&FileRecord {
                path: "secrets/new.md".to_string(),
                domain: Domain::Secrets,
                sha256: harness.engine.objects().put(b"new secret shell").unwrap(),
                size: 15,
                written_by: "import".to_string(),
                written_at: "2026-12-08T00:00:00.000Z".to_string(),
            })
            .unwrap();
        let journal = journal_with_progress(JournalPhase::Applying, &backup_name, &["notes"]);
        let site = create_site(&harness, &journal);

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.converged, 1, "reasons: {:?}", outcome.reasons);
        assert!(!site.exists());
        assert_eq!(
            read_file(harness.root(), "notes/grain/old.md"),
            Some(NOTE_OLD.as_bytes().to_vec())
        );
        assert_eq!(read_file(harness.root(), "notes/grain/new.md"), None);
        assert_eq!(read_file(harness.root(), "secrets/new.md"), None);
        assert!(backup.path().is_dir(), "backup-<ts> 永不自动删除");
        // Authority was rebuilt from the restored files: the old note row is
        // back, the new row is gone.
        let rows: Vec<String> = harness
            .engine
            .authority()
            .files()
            .unwrap()
            .into_iter()
            .map(|record| record.path)
            .collect();
        assert!(
            rows.contains(&"notes/grain/old.md".to_string()),
            "rows={rows:?}"
        );
        assert!(!rows.contains(&"notes/grain/new.md".to_string()));
        // Idempotent second pass.
        let second = converge_sites(&harness.engine).unwrap();
        assert_eq!(second.seen, 0);
        assert_eq!(
            read_file(harness.root(), "notes/grain/old.md"),
            Some(NOTE_OLD.as_bytes().to_vec())
        );
    }

    /// `rolling-back` crash: rollback was already in progress (one directory
    /// moved back, the other still aside). The retry finishes it idempotently.
    #[test]
    fn rolling_back_retry_finishes_the_rollback() {
        let harness = harness();
        let (backup, backup_name) = create_backup_dir(&harness);
        // notes already moved back (previous rollback step), secrets still aside.
        write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        write_file(backup.path(), "secrets/keep.md", b"old secret shell");
        write_file(harness.root(), "secrets/new.md", b"half-written secret");
        let journal = journal_with_progress(
            JournalPhase::RollingBack,
            &backup_name,
            &["notes", "secrets"],
        );
        let site = create_site(&harness, &journal);

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.converged, 1, "reasons: {:?}", outcome.reasons);
        assert!(!site.exists());
        assert_eq!(
            read_file(harness.root(), "notes/grain/old.md"),
            Some(NOTE_OLD.as_bytes().to_vec())
        );
        assert_eq!(
            read_file(harness.root(), "secrets/keep.md"),
            Some(b"old secret shell".to_vec())
        );
        assert_eq!(read_file(harness.root(), "secrets/new.md"), None);
    }

    #[test]
    fn rollback_without_recorded_backup_dir_uses_the_single_incomplete_snapshot() {
        let harness = harness();
        let (backup, _backup_name) = create_backup_dir(&harness);
        // Old notes were moved aside before the (legacy) journal lost backupDir.
        fs::rename(harness.root().join("notes"), backup.path().join("notes")).unwrap();
        write_file(backup.path(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        let journal = new_journal(JournalPhase::MovingAside, None);
        let site = create_site(&harness, &journal);
        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.converged, 1, "reasons: {:?}", outcome.reasons);
        assert!(!site.exists());
        assert_eq!(
            read_file(harness.root(), "notes/grain/old.md"),
            Some(NOTE_OLD.as_bytes().to_vec())
        );
    }

    #[test]
    fn ambiguous_rollback_keeps_the_site_and_the_data() {
        let harness = harness();
        let (_first, _first_name) = create_backup_dir(&harness);
        let (_second, _second_name) = create_backup_dir(&harness);
        write_file(harness.root(), "notes/grain/old.md", NOTE_OLD.as_bytes());
        let journal = new_journal(JournalPhase::MovingAside, None);
        let site = create_site(&harness, &journal);
        let before = user_data(harness.root());
        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.kept, 1);
        assert_eq!(outcome.converged, 0);
        assert!(site.is_dir());
        assert_eq!(before, user_data(harness.root()));
        assert!(harness.engine.is_degraded());
    }

    // -----------------------------------------------------------------------
    // forward roll
    // -----------------------------------------------------------------------

    #[test]
    fn rebuilding_index_is_completed_once_with_marker_and_cleanup() {
        let harness = harness();
        let (_backup, backup_name) = create_backup_dir(&harness);
        // New data landed + authority rebuilt, index stale/absent (crash during
        // the index rebuild).
        write_file(harness.root(), "notes/grain/new.md", NOTE_NEW.as_bytes());
        add_authority_entry(&harness, "notes/grain/new.md", NOTE_NEW.as_bytes());
        let mut journal = new_journal(JournalPhase::RebuildingIndex, Some(&backup_name));
        journal.phase = JournalPhase::RebuildingIndex;
        let site = create_site(&harness, &journal);

        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.forward_count(), 1);
        let (completed, reasons) = complete_forward_sites(&harness.engine, &outcome.forward);
        assert_eq!(completed, 1, "reasons: {reasons:?}");
        assert!(!site.exists(), "前滚完成后清理现场");

        // The backup dir got the completion marker and is kept forever.
        let backup_dir = harness.engine.data_dir().grain_dir().join(&backup_name);
        assert!(backup_dir.is_dir());
        let marker: ReplaceMarker = serde_json::from_slice(
            &fs::read(backup_dir.join(crate::backup::MARKER_FILE_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker.v, 1);
        assert_eq!(marker.restore_id, RESTORE_ID);
        assert_eq!(
            marker.counts,
            MarkerCounts {
                notes: 1,
                secrets: 0
            }
        );
        assert_eq!(marker.source_zip, SOURCE);

        // Index/scan reflect the restored file; second pass is a no-op.
        assert!(
            harness
                .engine
                .index()
                .scan_text("notes/grain/new.md")
                .unwrap()
                .is_some(),
            "前滚必须重建索引"
        );
        let second = converge_sites(&harness.engine).unwrap();
        assert_eq!(second.seen, 0);
    }

    #[test]
    fn forward_roll_failure_keeps_the_journal_and_site() {
        let harness = harness();
        let (_backup, backup_name) = create_backup_dir(&harness);
        // Authority/object state is inconsistent: the note row points at bytes
        // that are not on disk, without drift acceptance this is repaired by the
        // rebuild; force a failure by making the *site* journal unreadable after
        // the step-4 scan (simulates a concurrent corruption).
        write_file(harness.root(), "notes/grain/new.md", NOTE_NEW.as_bytes());
        let journal = new_journal(JournalPhase::RebuildingIndex, Some(&backup_name));
        let site = create_site(&harness, &journal);
        let outcome = converge_sites(&harness.engine).unwrap();
        assert_eq!(outcome.forward_count(), 1);
        // Corrupt the journal between step 4 and step 7.
        fs::write(site.join(crate::backup::JOURNAL_FILE_NAME), b"{ broken").unwrap();
        let (completed, reasons) = complete_forward_sites(&harness.engine, &outcome.forward);
        assert_eq!(completed, 0);
        assert!(reasons.iter().any(|reason| reason.contains("failed")));
        assert!(site.is_dir(), "前滚失败保留现场");
        assert!(harness.engine.is_degraded());
    }

    #[test]
    fn forward_preserves_the_old_backup_and_rewrites_the_marker() {
        let harness = harness();
        let (backup, backup_name) = create_backup_dir(&harness);
        write_file(backup.path(), "notes/old.md", NOTE_OLD.as_bytes());
        let marker = ReplaceMarker::new(
            RESTORE_ID,
            "2026-12-08T09:00:00.000Z",
            MarkerCounts::default(),
            "earlier.zip",
        );
        write_replace_marker(&backup, &marker).unwrap();
        // `backupDir` is explicit, so a pre-existing marker does not prevent the
        // completion write (the directory itself is never deleted).
        write_file(harness.root(), "notes/grain/new.md", NOTE_NEW.as_bytes());
        let journal = new_journal(JournalPhase::RebuildingIndex, Some(&backup_name));
        let site = create_site(&harness, &journal);
        let outcome = converge_sites(&harness.engine).unwrap();
        let (completed, reasons) = complete_forward_sites(&harness.engine, &outcome.forward);
        assert_eq!(completed, 1, "reasons: {reasons:?}");
        assert!(!site.exists());
        assert!(backup.path().join("notes/old.md").is_file(), "旧数据保留");
        let marker: ReplaceMarker =
            serde_json::from_slice(&fs::read(backup.marker_path()).unwrap()).unwrap();
        assert_eq!(marker.source_zip, SOURCE);
        assert_eq!(marker.restore_id, RESTORE_ID);
        // Idempotent: no second completion.
        let second = converge_sites(&harness.engine).unwrap();
        assert_eq!(second.seen, 0);
    }
}
