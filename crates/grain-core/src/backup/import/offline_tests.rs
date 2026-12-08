//! `--offline` session tests (tasks 8.1–8.4): exclusive data-directory lock,
//! corrupt-authority quarantine + `recoveredAuthority`, and offline merge /
//! replace / curate / resume through the same engine entry the CLI uses.
//!
//! The "daemon already owns the lock" case (E_LOCKED with pid) is covered by the
//! real-binary e2e acceptance test: inside one process the OS lock is
//! re-entrant per file handle, so a second in-process acquisition cannot model a
//! second process.

use std::fs;
use std::path::{Path, PathBuf};

use crate::authority::Authority;
use crate::backup::{
    BackupExportRequest, ImportMode, ImportRequest, OfflineSession, AUTHORITY_CORRUPT_PREFIX,
};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::ErrorCode;
use crate::layout::DataDir;
use crate::notes::{self, Frontmatter};
use crate::types::{Domain, HealthState};
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Env {
    _dir: tempfile::TempDir,
    data: DataDir,
}

impl Env {
    fn root(&self) -> &Path {
        self.data.root()
    }

    fn open(&self) -> Engine {
        let engine = Engine::open(self.data.clone()).expect("open engine");
        engine.set_lifecycle(HealthState::Ready);
        engine
    }
}

fn env() -> Env {
    let dir = tempdir().expect("temp dir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("runtime dirs");
    data.ensure_user_skeleton().expect("user skeleton");
    let settings = Settings::new();
    settings.save(&data.settings_path()).expect("settings");
    Env { _dir: dir, data }
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, bytes).expect("write file");
}

fn read_file(root: &Path, relative: &str) -> Option<Vec<u8>> {
    fs::read(root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))).ok()
}

fn seed(engine: &Engine, relative: &str, bytes: &[u8]) {
    let sha256 = engine.objects().put(bytes).expect("object");
    write_file(engine.data_dir().root(), relative, bytes);
    engine
        .authority()
        .upsert_file(&crate::authority::FileRecord {
            path: relative.to_string(),
            domain: Domain::Notes,
            sha256,
            size: bytes.len() as u64,
            written_by: "ai".to_string(),
            written_at: "2026-12-01T00:00:00.000Z".to_string(),
        })
        .expect("authority row");
}

fn note(title: &str, body: &str) -> Vec<u8> {
    let frontmatter = Frontmatter {
        title: title.to_string(),
        project: "grain".to_string(),
        note_type: None,
        tags: Vec::new(),
        keywords: vec!["demo".to_string()],
        created: "2026-12-01".to_string(),
        updated: "2026-12-01".to_string(),
        unknown: Vec::new(),
    };
    notes::render_note(&frontmatter, body)
}

/// Real exporter package built from a throw-away source data directory.
struct Fixture {
    _env: Env,
    package: PathBuf,
}

fn package_with(init: impl FnOnce(&Env, &Engine)) -> Fixture {
    let env = env();
    let engine = env.open();
    init(&env, &engine);
    let out = env.root().join("package.zip");
    engine
        .export_backup(&BackupExportRequest::new(&out))
        .expect("export package");
    Fixture {
        _env: env,
        package: out,
    }
}

fn merge_request(package: &Path) -> ImportRequest {
    ImportRequest::merge(package)
}

fn curate_request(package: &Path) -> ImportRequest {
    let mut request = ImportRequest::merge(package);
    request.curate = true;
    request.offline = true;
    request
}

fn resume_request(restore_id: &str) -> ImportRequest {
    let mut request = ImportRequest::merge("");
    request.from = None;
    request.resume = Some(restore_id.to_string());
    request.offline = true;
    request
}

fn replace_request(package: &Path) -> ImportRequest {
    ImportRequest::replace(package, true)
}

fn site_entries(engine: &Engine) -> Vec<String> {
    fs::read_dir(engine.data_dir().backup_dir())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn authority_rows(engine: &Engine) -> Vec<String> {
    engine
        .authority()
        .files()
        .expect("files")
        .into_iter()
        .map(|record| record.path)
        .collect()
}

fn corrupt_authority(env: &Env) {
    let db = env.data.authority_db_path();
    fs::create_dir_all(db.parent().expect("authority dir")).expect("authority dir");
    fs::write(&db, b"this is not a sqlite database").expect("corrupt authority");
}

fn quarantine_dirs(env: &Env) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(env.data.grain_dir())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().starts_with(AUTHORITY_CORRUPT_PREFIX))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

// ---------------------------------------------------------------------------
// 8.1 lock lifecycle / 8.4 release
// ---------------------------------------------------------------------------

#[test]
fn offline_session_takes_and_releases_the_daemon_lock() {
    let env = env();
    seed(
        &env.open(),
        "notes/grain/local.md",
        &note("Local", "local body"),
    );
    // Opening a session takes the same daemon.lock the daemon takes.
    let session = OfflineSession::open(env.data.clone()).expect("offline session");
    assert!(!session.recovered_authority());
    assert!(session.quarantine_path().is_none());
    assert_eq!(session.engine().data_dir().root(), env.root());
    // The lock is held: the recorded pid is this process.
    assert_eq!(
        crate::platform::read_lock_pid(&env.data.daemon_lock_path()),
        Some(std::process::id())
    );
    drop(session);
    // Released: another exclusive acquisition succeeds and the engine can be
    // opened normally again (task 8.4: the next daemon start is not blocked).
    let lock = crate::platform::acquire_lock(&env.data.daemon_lock_path()).expect("reacquire");
    drop(lock);
    let engine = env.open();
    assert_eq!(authority_rows(&engine).len(), 1);
}

// ---------------------------------------------------------------------------
// 8.2 corrupt authority quarantine + recoveredAuthority
// ---------------------------------------------------------------------------

#[test]
fn offline_session_quarantines_corrupt_authority_and_reports_the_recovery() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/imported.md",
            &note("Imported", "imported body"),
        );
    });
    let env = env();
    {
        let engine = env.open();
        seed(
            &engine,
            "notes/grain/local.md",
            &note("Local", "local body"),
        );
    }
    corrupt_authority(&env);

    let session = OfflineSession::open(env.data.clone()).expect("offline session");
    assert!(session.recovered_authority());
    let quarantine = session
        .quarantine_path()
        .expect("quarantine dir")
        .to_path_buf();
    assert!(quarantine.is_dir(), "隔离目录保留");
    assert!(quarantine
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(AUTHORITY_CORRUPT_PREFIX));
    assert_eq!(
        fs::read(quarantine.join("authority.db")).expect("evidence preserved"),
        b"this is not a sqlite database",
        "损坏证据原样保留，不删除"
    );
    // A fresh empty authority database was initialized.
    assert!(env.data.authority_db_path().is_file());
    assert!(session
        .engine()
        .authority()
        .files()
        .expect("files")
        .is_empty());

    // The import runs normally and the result reports the recovery.
    let result = session
        .import_backup(&merge_request(&fixture.package))
        .expect("offline merge");
    assert!(result.recovered_authority);
    assert!(authority_rows(session.engine()).contains(&"notes/grain/imported.md".to_string()));
    // Local bytes were not deleted by the quarantine (they are simply not
    // registered in the fresh authority; §10.3 documents that history is lost).
    assert!(read_file(env.root(), "notes/grain/local.md").is_some());
    assert_eq!(site_entries(session.engine()), Vec::<String>::new());
    // Structured log line for doctor/log correlation (§6.8).
    let log = fs::read_to_string(env.data.daemon_log_path()).unwrap_or_default();
    assert!(
        log.contains("backup.offline_authority_quarantined") && log.contains("recoveredAuthority"),
        "log: {log}"
    );
    session.release();
    // The lock is released and a fresh engine opens the recovered directory.
    let engine = env.open();
    assert_eq!(
        authority_rows(&engine),
        vec!["notes/grain/imported.md".to_string()]
    );
}

#[test]
fn future_authority_schema_is_not_quarantined() {
    let env = env();
    {
        let authority = Authority::open(&env.data).expect("authority");
        authority
            .set_meta("schema_version", "999")
            .expect("future schema version");
    }
    let error = OfflineSession::open(env.data.clone()).expect_err("future schema must fail");
    assert_eq!(error.code, ErrorCode::Unsupported, "{error:?}");
    assert!(
        quarantine_dirs(&env).is_empty(),
        "未来版本不得被当成损坏隔离"
    );
    assert!(env.data.authority_db_path().is_file(), "原库保持原位");
}

// ---------------------------------------------------------------------------
// 8.3 offline merge / replace / curate / resume (+ index rebuild)
// ---------------------------------------------------------------------------

#[test]
fn offline_merge_and_index_rebuild_work_without_a_daemon() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/imported.md",
            &note("Imported", "imported body"),
        );
    });
    let env = env();
    let session = OfflineSession::open(env.data.clone()).expect("offline session");
    let result = session
        .import_backup(&merge_request(&fixture.package))
        .expect("offline merge");
    assert_eq!(result.mode, ImportMode::Merge);
    assert_eq!(result.counts.notes, 1);
    // Index rebuild is available offline through the same engine.
    session
        .engine()
        .rebuild_index(false)
        .expect("offline index rebuild");
    session.release();

    let engine = env.open();
    assert!(authority_rows(&engine).contains(&"notes/grain/imported.md".to_string()));
    let search = engine
        .search_notes(&crate::types::SearchQuery {
            query: "imported body".to_string(),
            ..Default::default()
        })
        .expect("search");
    assert_eq!(search.hits[0].path, "notes/grain/imported.md");
}

#[test]
fn offline_replace_works_without_a_daemon() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/imported.md",
            &note("Imported", "imported body"),
        );
    });
    let env = env();
    seed(&env.open(), "notes/grain/old.md", &note("Old", "old body"));
    let session = OfflineSession::open(env.data.clone()).expect("offline session");
    let result = session
        .import_backup(&replace_request(&fixture.package))
        .expect("offline replace");
    assert_eq!(result.mode, ImportMode::Replace);
    assert_eq!(result.counts.notes, 1);
    // Replace moves the old notes aside into `.grain/backup-<ts>/` (never
    // deleted) and cleans the restore site.
    assert!(!read_file(env.root(), "notes/grain/old.md").is_some());
    assert_eq!(site_entries(session.engine()), Vec::<String>::new());
    let backups: Vec<PathBuf> = fs::read_dir(env.data.grain_dir())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .map(|name| crate::backup::is_backup_snapshot_name(&name.to_string_lossy()))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(backups.len(), 1, "旧数据目录保留");
    assert!(authority_rows(session.engine()).contains(&"notes/grain/imported.md".to_string()));
    session.release();
    let engine = env.open();
    assert_eq!(
        authority_rows(&engine),
        vec!["notes/grain/imported.md".to_string()]
    );
}

#[test]
fn offline_curate_then_resume_completes_the_two_phase_import() {
    let fixture = package_with(|_env, source| {
        seed(source, "notes/grain/add.md", &note("Add", "add body"));
        seed(source, "notes/grain/skip.md", &note("Skip", "skip body"));
    });
    let env = env();
    // Phase 1 offline: pending site only, no user data.
    let (site, restore_id, pending) = {
        let session = OfflineSession::open(env.data.clone()).expect("phase 1 session");
        let result = session
            .import_backup(&curate_request(&fixture.package))
            .expect("offline curate");
        assert_eq!(result.awaiting.as_deref(), Some("curation"));
        session.release();
        let (site, pending) =
            crate::backup::find_pending_site(&env.data, &result.restore_id).expect("pending site");
        (site, result.restore_id, pending)
    };
    assert!(site.curation_pending_path().is_file());
    assert!(read_file(env.root(), "notes/grain/add.md").is_none());
    // The operator/AI writes curation.json (path returned by phase 1).
    let curation = crate::backup::Curation {
        v: crate::backup::CURATION_VERSION,
        restore_id: pending.restore_id.clone(),
        package_sha256: pending.package_sha256.clone(),
        manifest_sha256: pending.manifest_sha256.clone(),
        source_set_sha256: pending.source_set_sha256.clone(),
        generated_at: None,
        items: vec![crate::backup::CurationItem {
            source_path: "notes/grain/skip.md".to_string(),
            title: None,
            project: None,
            r#type: None,
            tags: None,
            keywords: None,
            decision: crate::backup::CurationDecision::Skip,
        }],
        secrets: Vec::new(),
    };
    fs::write(
        site.path().join(crate::backup::CURATION_FILE_NAME),
        serde_json::to_vec_pretty(&curation).expect("curation json"),
    )
    .expect("write curation");

    // Phase 2 offline: applies the plan and cleans the site.
    let session = OfflineSession::open(env.data.clone()).expect("phase 2 session");
    let result = session
        .import_backup(&resume_request(&restore_id))
        .expect("offline resume");
    assert_eq!(result.awaiting, None);
    assert_eq!(result.skipped, Some(1));
    session.release();

    let added = String::from_utf8(read_file(env.root(), "notes/grain/add.md").expect("added note"))
        .expect("utf8");
    assert!(
        added.contains("add body") && added.contains("provenance"),
        "add 导入且注入 provenance：{added}"
    );
    assert!(read_file(env.root(), "notes/grain/skip.md").is_none());
    assert!(site_entries(&env.open()).is_empty(), "现场清理");
}

// ---------------------------------------------------------------------------
// Verify W-1: offline import must converge crashed restore sites first
// ---------------------------------------------------------------------------

/// Build the on-disk state of a replace killed at `applying`: old notes tree in
/// `backup-<ts>/`, new package note landed live, authority rebuilt for the new
/// file, journal phase `applying`.
fn write_applying_crash_site(engine: &Engine) -> (PathBuf, String) {
    use crate::backup::{
        allocate_backup_snapshot, create_restore_site, write_journal, BackupCounts, JournalPhase,
        RestoreJournal, MODE_REPLACE,
    };
    let old = note("Crashed Old", "old crashed body");
    seed(engine, "notes/grain/old.md", &old);
    let backup = allocate_backup_snapshot(engine.data_dir()).expect("snapshot");
    backup.create().expect("backup dir");
    fs::rename(
        engine.data_dir().root().join("notes"),
        backup.path().join("notes"),
    )
    .expect("move notes aside");
    // New package content landed (applying) + authority rebuilt for it.
    seed(
        engine,
        "notes/grain/new.md",
        &note("Crashed New", "new crashed body"),
    );
    let restore_id = "c".repeat(32);
    let site = create_restore_site(engine.data_dir(), &restore_id).expect("restore site");
    let mut journal = RestoreJournal::new(&restore_id, MODE_REPLACE, BackupCounts::default());
    journal.backup_dir = Some(backup.name().to_string());
    journal.mark_moved_aside("notes").expect("moved notes");
    journal.phase = JournalPhase::Applying;
    write_journal(site.path(), &journal).expect("write journal");
    (site.path().to_path_buf(), backup.name().to_string())
}

#[test]
fn offline_session_converges_crashed_restore_site_before_import() {
    let env = env();
    let engine = env.open();
    let (site, _backup_name) = write_applying_crash_site(&engine);
    assert!(site.is_dir());
    assert!(env.root().join("notes/grain/new.md").is_file());
    drop(engine);

    // A second package the operator wants to import offline.
    let fixture = package_with(|_, source| {
        seed(
            source,
            "notes/grain/replacement.md",
            &note("Replacement", "replacement body"),
        );
    });

    // Verify W-1: opening the offline session converges the crashed site first
    // (rollback), so the import below cannot be silently rolled back later.
    let session = OfflineSession::open(env.data.clone()).expect("offline session");
    assert!(
        site_entries(session.engine()).is_empty(),
        "crashed restore site converged and cleaned"
    );
    assert_eq!(
        read_file(env.root(), "notes/grain/old.md").as_deref(),
        Some(note("Crashed Old", "old crashed body").as_slice()),
        "rollback restores the pre-crash tree"
    );
    assert!(
        read_file(env.root(), "notes/grain/new.md").is_none(),
        "half-applied new data is removed by convergence"
    );
    let result = session
        .import_backup(&replace_request(&fixture.package))
        .expect("offline replace after convergence");
    assert_eq!(result.mode, ImportMode::Replace);
    drop(session);

    // Simulate the next daemon start: startup recovery must NOT roll the new
    // import back (this is the failure verify reproduced before the fix). The
    // offline convergence above legitimately logged one rollback for the crashed
    // site; the daemon-start portion must add none.
    let rollback_events_before = fs::read_to_string(env.data.daemon_log_path())
        .unwrap_or_default()
        .matches("recovery.backup_site_rolled_back")
        .count();
    let engine = env.open();
    engine
        .run_recovery()
        .expect("daemon-style startup recovery");
    assert_eq!(
        read_file(env.root(), "notes/grain/replacement.md").as_deref(),
        Some(note("Replacement", "replacement body").as_slice()),
        "the offline import must survive the next daemon start"
    );
    assert!(
        read_file(env.root(), "notes/grain/old.md").is_none(),
        "the crashed old tree must not be resurrected over the new import"
    );
    assert_eq!(site_entries(&engine), Vec::<String>::new());
    let log = fs::read_to_string(engine.data_dir().daemon_log_path()).unwrap_or_default();
    assert_eq!(
        log.matches("recovery.backup_site_rolled_back").count(),
        rollback_events_before,
        "next daemon start must not roll the new import back; offline convergence is allowed to log the crashed site once:\n{log}"
    );
}

#[test]
fn offline_session_refuses_unconverged_restore_site_without_data_change() {
    let env = env();
    let engine = env.open();
    seed(
        &engine,
        "notes/grain/local.md",
        &note("Local", "local body"),
    );
    // A site with a corrupt journal cannot be converged safely: recovery keeps it
    // and reports it; the offline session must refuse instead of importing on top.
    let site = crate::backup::create_restore_site(&env.data, &"d".repeat(32)).expect("site");
    fs::write(site.path().join("journal.json"), b"{not a journal").expect("corrupt journal");
    drop(engine);

    let error = OfflineSession::open(env.data.clone())
        .expect_err("unconverged site must refuse the offline import");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("restore_site"));
    assert!(
        error.message.contains("daemon start") || error.message.contains("grain daemon"),
        "actionable hint expected: {}",
        error.message
    );
    // Zero change: the corrupt site is kept for manual action and the import did
    // not run; the exclusive lock was released (a second acquisition succeeds).
    assert!(site.path().is_dir());
    assert_eq!(
        read_file(env.root(), "notes/grain/pkg.md"),
        None,
        "refused import must not write any file"
    );
    let lock = crate::platform::acquire_lock(&env.data.daemon_lock_path())
        .expect("lock released after refusal");
    drop(lock);
}
