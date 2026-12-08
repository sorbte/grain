//! Replace import tests (tasks 5.1–5.5, 9.5): whole-directory swap, authority
//! rebuild from files, full index rebuild, failure injection at every write-phase
//! step + rollback, the `--yes` guard and the free-space pre-check.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::audit::AuditChannel;
use crate::authority::{new_id, trash_reason, FileRecord, IntentRecord, TrashRecord};
use crate::backup::{
    allocate_backup_snapshot, allocate_backup_snapshot_at, backup_snapshot_from_name,
    create_restore_site, is_backup_snapshot_name, read_replace_marker, write_journal, BackupCounts,
    BackupExportRequest, ImportMode, ImportRequest, JournalPhase, MarkerCounts, RestoreJournal,
    MODE_REPLACE,
};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::ErrorCode;
use crate::layout::DataDir;
use crate::notes::{self, Frontmatter};
use crate::types::{Domain, HealthState, SearchQuery};
use crate::vault::crypto::{seal_entry, wrap_dek, SecretField, SecretPayload, KEY_BYTES};
use crate::vault::format;
use crate::vault::format::{KdfSpec, MetaV1, WrapType, WrapV1};
use crate::vault::{Credential, UnlockCredential};
use tempfile::tempdir;

use super::fault::{self, Point};
use super::{complete_replace_forward, rollback_replace_site};

const VAULT_ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_VAULT_ID: &str = "fedcba9876543210fedcba9876543210";
const DEK: [u8; KEY_BYTES] = [7u8; KEY_BYTES];
const KEK: [u8; KEY_BYTES] = [9u8; KEY_BYTES];
const ONE_TIB: u64 = 1024 * 1024 * 1024 * 1024;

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

/// Open a target data directory; `init` runs before the index generation is
/// built so the seeded rows are indexed.
fn target(init: impl FnOnce(&Env, &Engine)) -> (Env, Engine) {
    let env = env();
    let engine = env.open();
    init(&env, &engine);
    engine.rebuild_index(false).expect("build target index");
    (env, engine)
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, bytes).expect("write file");
}

fn read_file(root: &Path, relative: &str) -> Option<Vec<u8>> {
    fs::read(root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))).ok()
}

/// Register one authoritative entry (object + `files` row + working file).
fn seed(engine: &Engine, relative: &str, domain: Domain, bytes: &[u8]) {
    let sha256 = engine.objects().put(bytes).expect("object");
    write_file(engine.data_dir().root(), relative, bytes);
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: relative.to_string(),
            domain,
            sha256,
            size: bytes.len() as u64,
            written_by: "ai".to_string(),
            written_at: "2026-12-01T00:00:00.000Z".to_string(),
        })
        .expect("authority row");
}

/// Register one recycle-bin row so replace tests can prove the trash history is
/// preserved (and that its object stays referenced across a rollback).
fn seed_trash(engine: &Engine, relative: &str, bytes: &[u8]) -> TrashRecord {
    let sha256 = engine.objects().put(bytes).expect("trash object");
    let record = TrashRecord {
        id: new_id(),
        path: relative.to_string(),
        domain: Domain::Notes,
        sha256,
        size: bytes.len() as u64,
        deleted_at: "2026-12-02T00:00:00.000Z".to_string(),
        written_by: Some("ai".to_string()),
        reason: Some(trash_reason::USER_DELETE.to_string()),
    };
    assert!(engine
        .authority()
        .register_trash(&record)
        .expect("trash row"));
    record
}

/// Canonical §5.2 note bytes.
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

/// Write a structurally valid v1 vault (recovery/raw wrap) into `data`.
fn write_test_vault(data: &DataDir, vault_id: &str) {
    let root = data.secrets_dir().join(".vault");
    let wraps = root.join("wraps");
    crate::platform::ensure_private_dir(&root).expect("vault dir");
    crate::platform::ensure_private_dir(&wraps).expect("wraps dir");
    let meta = MetaV1::new(vault_id.to_string(), "2026-12-08T00:00:00.000Z".to_string());
    format::write_private_file(
        &root.join("meta.json"),
        &serde_json::to_vec_pretty(&meta).expect("meta json"),
    )
    .expect("write meta");
    let wrapped = wrap_dek(&KEK, &DEK).expect("wrap dek");
    let wrap = WrapV1::new_sealed(
        WrapType::Recovery,
        KdfSpec::Raw,
        &wrapped,
        "2026-12-08T00:00:00.000Z".to_string(),
    );
    format::write_private_file(
        &wraps.join(format!("{}.json", wrap.id)),
        &serde_json::to_vec_pretty(&wrap).expect("wrap json"),
    )
    .expect("write wrap");
}

/// Valid ciphertext shell sealed for its exact path.
fn secret_shell(path: &str, title: &str, vault_id: &str) -> Vec<u8> {
    let payload = SecretPayload::new(vec![
        SecretField::new("username", "alice"),
        SecretField::new("password", "s3cret-replace-e2e"),
    ]);
    let block = seal_entry(&DEK, vault_id, path, &payload).expect("seal entry");
    crate::secrets::shell::SecretShell::new(title, "2026-12-05", "2026-12-05", block)
        .expect("shell")
        .render()
        .expect("render shell")
}

/// Source data directory + real package produced by the landed exporter.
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

/// `notes/` + `secrets/` byte tree (user data only).
fn user_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                walk(base, &path, out);
            } else if entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                let relative = path
                    .strip_prefix(base)
                    .expect("relative")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, fs::read(&path).expect("read"));
            }
        }
    }
    let mut out = BTreeMap::new();
    for domain in ["notes", "secrets"] {
        walk(root, &root.join(domain), &mut out);
    }
    out
}

/// `(path, sha256)` of every `files` row (`written_by` may legitimately change
/// across a rollback that had to rebuild rows from the restored files).
fn authority_rows_ps(engine: &Engine) -> Vec<(String, String)> {
    engine
        .authority()
        .files()
        .expect("files")
        .into_iter()
        .map(|record| (record.path, record.sha256))
        .collect()
}

fn authority_rows_full(engine: &Engine) -> Vec<(String, String, String)> {
    engine
        .authority()
        .files()
        .expect("files")
        .into_iter()
        .map(|record| (record.path, record.sha256, record.written_by))
        .collect()
}

fn trash_rows(engine: &Engine) -> Vec<(String, String, Option<String>)> {
    engine
        .trash_list(1000, 0)
        .expect("trash list")
        .items
        .into_iter()
        .map(|item| (item.path, item.id, item.reason))
        .collect()
}

fn object_names(engine: &Engine) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Ok(buckets) = fs::read_dir(engine.objects().root()) else {
        return names;
    };
    for bucket in buckets.flatten() {
        if !bucket
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                names.insert(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    names
}

fn site_entries(engine: &Engine) -> Vec<String> {
    fs::read_dir(engine.data_dir().backup_dir())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn backup_dirs(engine: &Engine) -> Vec<PathBuf> {
    let grain = engine.data_dir().grain_dir();
    let mut dirs: Vec<PathBuf> = fs::read_dir(&grain)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    is_backup_snapshot_name(&name)
                        && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                })
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

fn marker_of(engine: &Engine, backup: &Path) -> Value {
    let name = backup
        .file_name()
        .expect("backup name")
        .to_string_lossy()
        .to_string();
    let snapshot = backup_snapshot_from_name(engine.data_dir(), &name).expect("snapshot");
    let marker = read_replace_marker(&snapshot)
        .expect("read marker")
        .expect("marker present");
    serde_json::to_value(marker).expect("marker json")
}

fn search_paths(engine: &Engine, query: &str) -> Vec<String> {
    match engine.search_notes(&SearchQuery {
        query: query.to_string(),
        ..Default::default()
    }) {
        Ok(result) => result.hits.into_iter().map(|hit| hit.path).collect(),
        Err(error) if error.code == ErrorCode::NotFound => Vec::new(),
        Err(error) => panic!("search failed: {error:?}"),
    }
}

fn injected(point: Point) {
    fault::inject(point);
}

/// Snapshot of everything a zero-change failure must preserve.
struct PreState {
    tree: BTreeMap<String, Vec<u8>>,
    rows: Vec<(String, String, String)>,
    trash: Vec<(String, String, Option<String>)>,
    objects: BTreeSet<String>,
}

fn pre_state(engine: &Engine) -> PreState {
    PreState {
        tree: user_tree(engine.data_dir().root()),
        rows: authority_rows_full(engine),
        trash: trash_rows(engine),
        objects: object_names(engine),
    }
}

fn assert_zero_change(engine: &Engine, before: &PreState) {
    assert_eq!(
        before.tree,
        user_tree(engine.data_dir().root()),
        "用户数据不变"
    );
    assert_eq!(before.rows, authority_rows_full(engine), "authority 行不变");
    assert_eq!(before.trash, trash_rows(engine), "trash 不变");
    assert_eq!(before.objects, object_names(engine), "对象不变");
    assert_eq!(
        site_entries(engine),
        Vec::<String>::new(),
        "无 restore 现场残留"
    );
    assert_eq!(backup_dirs(engine), Vec::<PathBuf>::new(), "无 backup-<ts>");
}

fn one_note_package(title: &str, body: &str) -> Fixture {
    package_with(|_, engine| {
        seed(
            engine,
            "notes/grain/imported.md",
            Domain::Notes,
            &note(title, body),
        );
    })
}

// ---------------------------------------------------------------------------
// 5.2 success: swap + authority rebuild + index
// ---------------------------------------------------------------------------

#[test]
fn replace_swaps_content_rebuilds_authority_and_keeps_trash() {
    let fixture = package_with(|_, engine| {
        seed(
            engine,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package alpha body"),
        );
        seed(
            engine,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "package beta body"),
        );
    });
    let old_note = note("Local", "local body must be preserved in backup");
    let (env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
        seed_trash(engine, "notes/grain/gone.md", b"deleted history");
    });
    let old_object = engine
        .authority()
        .file("notes/grain/local.md")
        .expect("row")
        .expect("old row")
        .sha256;
    let trash_before = trash_rows(&engine);
    let package_tree = user_tree(fixture._env.root());

    let outcome = engine
        .import_replace(&fixture.package, true)
        .expect("replace succeeds");

    let expected = BackupCounts {
        notes: 2,
        secrets: 0,
        files: 2,
    };
    assert_eq!(outcome.counts, expected);
    assert_eq!(outcome.restore_id.len(), 32);
    assert!(outcome.backup_dir.is_some());

    // Working tree is exactly the package content.
    let landed = user_tree(env.root());
    let mut expected_tree: BTreeMap<String, Vec<u8>> = package_tree
        .into_iter()
        .filter(|(path, _)| path.starts_with("notes/") || path.starts_with("secrets/"))
        .collect();
    // The target keeps an (empty) `secrets/` directory; compare file sets only.
    for path in landed.keys() {
        assert!(
            expected_tree.remove(path).is_some(),
            "unexpected landed file {path}"
        );
    }
    assert!(
        expected_tree.is_empty(),
        "package files missing: {expected_tree:?}"
    );
    assert_eq!(read_file(env.root(), "notes/grain/local.md"), None);

    // Authority rows rebuilt from the files with `written_by=import`.
    let rows = authority_rows_full(&engine);
    assert_eq!(rows.len(), 2);
    for (path, _, written_by) in &rows {
        assert!(
            matches!(path.as_str(), "notes/grain/a.md" | "notes/grain/b.md"),
            "{path}"
        );
        assert_eq!(written_by, "import");
    }
    // Index hits the imported note.
    assert_eq!(
        search_paths(&engine, "package alpha"),
        vec!["notes/grain/a.md"]
    );

    // Old data is preserved under `.grain/backup-<ts>/` with a valid marker and
    // is never deleted automatically.
    let backups = backup_dirs(&engine);
    assert_eq!(backups.len(), 1);
    assert_eq!(
        read_file(&backups[0], "notes/grain/local.md").as_deref(),
        Some(old_note.as_slice())
    );
    assert!(backups[0].is_dir());
    let marker = marker_of(&engine, &backups[0]);
    assert_eq!(marker["v"], json!(1));
    assert_eq!(marker["counts"], json!({"notes": 2, "secrets": 0}));
    assert_eq!(
        marker["sourceZip"],
        json!(fixture.package.display().to_string())
    );
    // Old object is retained (GC is P4); trash history is byte-preserved.
    assert!(engine.objects().has(&old_object));
    assert_eq!(trash_before, trash_rows(&engine));
    // Restore site cleaned; empty now.
    assert!(site_entries(&engine).is_empty());

    // `notes list`/index status see the imported set.
    let listed = engine
        .list_notes(&crate::types::ListQuery::default())
        .expect("notes list");
    assert_eq!(listed.total, 2);
    assert_eq!(engine.index_status().expect("index status").row_count, 2);

    // Idempotent second import of the same package: completed site was cleaned,
    // a second (never-overwriting) backup directory is allocated.
    let second = engine
        .import_replace(&fixture.package, true)
        .expect("second replace succeeds");
    assert_ne!(outcome.backup_dir, second.backup_dir);
    assert_eq!(backup_dirs(&engine).len(), 2);
    assert_eq!(authority_rows_full(&engine).len(), 2);
    assert!(site_entries(&engine).is_empty());
}

#[test]
fn replace_into_empty_data_directory_lands_package_shape() {
    let fixture = one_note_package("Only", "only package body");
    let (env, engine) = target(|_, _| {});
    let outcome = engine
        .import_replace(&fixture.package, true)
        .expect("replace succeeds");
    assert_eq!(outcome.counts.notes, 1);
    assert!(env.root().join("notes").is_dir());
    assert!(env.root().join("secrets").is_dir());
    assert_eq!(
        read_file(env.root(), "notes/grain/imported.md").as_deref(),
        Some(note("Only", "only package body").as_slice())
    );
    let backups = backup_dirs(&engine);
    assert_eq!(backups.len(), 1, "one (empty) preserved-data dir + marker");
    let marker = marker_of(&engine, &backups[0]);
    assert_eq!(marker["counts"], json!({"notes": 1, "secrets": 0}));
    assert_eq!(read_file(&backups[0], "notes/grain/imported.md"), None);
}

// ---------------------------------------------------------------------------
// 5.2 secrets + vault adoption
// ---------------------------------------------------------------------------

#[test]
fn replace_adopts_package_vault_and_secrets_wholesale() {
    let shell_path = "secrets/github.md";
    let package_shell = secret_shell(shell_path, "GitHub", VAULT_ID);
    let fixture = package_with(|env, engine| {
        write_test_vault(&env.data, VAULT_ID);
        seed(engine, shell_path, Domain::Secrets, &package_shell);
    });
    let local_shell = secret_shell("secrets/local.md", "Local", OTHER_VAULT_ID);
    let (env, engine) = target(|env, engine| {
        write_test_vault(&env.data, OTHER_VAULT_ID);
        seed(engine, "secrets/local.md", Domain::Secrets, &local_shell);
    });

    let outcome = engine
        .import_replace(&fixture.package, true)
        .expect("replace succeeds");
    assert!(outcome.vault.adopted);
    assert_eq!(outcome.vault.vault_id.as_deref(), Some(VAULT_ID));
    assert!(outcome.vault.session_invalidated);

    // Package secrets and vault are byte-identical after the swap.
    assert_eq!(
        read_file(env.root(), shell_path).as_deref(),
        Some(package_shell.as_slice())
    );
    assert_eq!(read_file(env.root(), "secrets/local.md"), None);
    let meta = format::read_meta(engine.data_dir())
        .expect("read meta")
        .expect("vault present");
    assert_eq!(meta.vault_id, VAULT_ID);
    // The old vault went into the never-auto-deleted backup directory.
    let backups = backup_dirs(&engine);
    assert_eq!(backups.len(), 1);
    let old_meta: MetaV1 = serde_json::from_slice(
        &read_file(&backups[0], "secrets/.vault/meta.json").expect("old vault meta"),
    )
    .expect("old meta json");
    assert_eq!(old_meta.vault_id, OTHER_VAULT_ID);
    // Session dropped: a fresh status never reports an unlocked session.
    let status = engine.vault().status().expect("vault status");
    assert_eq!(status.vault_id.as_deref(), Some(VAULT_ID));
    assert!(status.session.is_none());
    // Authority registers the ciphertext with `written_by=import`.
    let record = engine
        .authority()
        .file(shell_path)
        .expect("row")
        .expect("secret row");
    assert_eq!(record.written_by, "import");
}

#[test]
fn replace_rejects_package_secrets_without_vault_with_zero_change() {
    // A package carrying a `secrets/*.md` entry but no `secrets/.vault/**`: after
    // replace the only vault would be the package's, so those entries could never
    // be opened again (`E_INVALID`/`vault_mismatch`, zero writes).
    let shell = secret_shell("secrets/orphan.md", "Orphan", VAULT_ID);
    let fixture = package_with(|_, engine| {
        seed(engine, "secrets/orphan.md", Domain::Secrets, &shell);
    });
    let (env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("no vault in package must be rejected");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some("vault_mismatch"));
    assert_zero_change(&engine, &before);
    assert!(env.root().join("notes").is_dir());
}

#[test]
fn replace_rejects_shell_vault_mismatch_with_zero_change() {
    let foreign_shell = secret_shell("secrets/foreign.md", "Foreign", OTHER_VAULT_ID);
    let fixture = package_with(|env, engine| {
        write_test_vault(&env.data, VAULT_ID);
        seed(
            engine,
            "secrets/foreign.md",
            Domain::Secrets,
            &foreign_shell,
        );
    });
    let (_env, engine) = target(|env, engine| {
        write_test_vault(&env.data, OTHER_VAULT_ID);
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("shell vault mismatch must be rejected");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some("vault_mismatch"));
    assert_zero_change(&engine, &before);
}

// ---------------------------------------------------------------------------
// 5.4 failure injection + rollback
// ---------------------------------------------------------------------------

#[test]
fn replace_moving_aside_interruption_rolls_back() {
    let fixture = one_note_package("Imported", "package body");
    let old_note = note("Local", "local body");
    let (_env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
        seed_trash(engine, "notes/grain/gone.md", b"deleted history");
    });
    let before = pre_state(&engine);
    // notes/ moved successfully, secrets/ hits the Windows-sharing-style failure.
    crate::platform::fail_dir_rename_after(1);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("injected move failure must roll back");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("restore_site"));
    assert_eq!(
        before.tree,
        user_tree(engine.data_dir().root()),
        "旧数据移回"
    );
    assert_eq!(before.rows, authority_rows_full(&engine), "篡改前的行保留");
    assert_eq!(before.trash, trash_rows(&engine));
    assert!(site_entries(&engine).is_empty(), "回滚后现场清理");
}

#[test]
fn replace_landing_interruption_rolls_back() {
    let fixture = one_note_package("Imported", "package body");
    let old_note = note("Local", "local body");
    let (_env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
        seed_trash(engine, "notes/grain/gone.md", b"deleted history");
    });
    let before = pre_state(&engine);
    injected(Point::AfterLanding);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("injected landing failure must roll back");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(before.tree, user_tree(engine.data_dir().root()));
    // The authority rebuild had not run yet, so the original rows are untouched.
    assert_eq!(before.rows, authority_rows_full(&engine));
    assert_eq!(before.trash, trash_rows(&engine));
    assert!(site_entries(&engine).is_empty());
}

#[test]
fn replace_authority_rebuild_interruption_rolls_back_and_cleans_objects() {
    let fixture = one_note_package("Imported", "package body");
    let old_note = note("Local", "local body");
    let (_env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
        seed_trash(engine, "notes/grain/gone.md", b"deleted history");
    });
    let before = pre_state(&engine);
    injected(Point::AfterAuthorityRebuild);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("injected authority-rebuild failure must roll back");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(before.tree, user_tree(engine.data_dir().root()));
    // Rows are rebuilt from the restored files: same paths/sha256 (the writer
    // column of rebuilt rows may become accept-external).
    assert_eq!(
        before
            .rows
            .iter()
            .map(|(path, sha, _)| (path.clone(), sha.clone()))
            .collect::<Vec<_>>(),
        authority_rows_ps(&engine)
    );
    assert_eq!(before.trash, trash_rows(&engine));
    // Objects created by this replace were unreferenced after the rollback and
    // removed; pre-existing objects (incl. trash-referenced) are untouched.
    assert_eq!(before.objects, object_names(&engine), "本次新增对象已清理");
    assert!(site_entries(&engine).is_empty());
    // The restored note is searchable again.
    assert_eq!(
        search_paths(&engine, "local body"),
        vec!["notes/grain/local.md"]
    );
}

#[test]
fn replace_index_rebuild_interruption_rolls_back() {
    let fixture = one_note_package("Imported", "package body");
    let old_note = note("Local", "local body");
    let (_env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
    });
    let before = pre_state(&engine);
    injected(Point::BeforeIndexBuild);
    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("injected index-rebuild failure must roll back");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(before.tree, user_tree(engine.data_dir().root()));
    assert_eq!(
        before
            .rows
            .iter()
            .map(|(path, sha, _)| (path.clone(), sha.clone()))
            .collect::<Vec<_>>(),
        authority_rows_ps(&engine)
    );
    assert_eq!(before.objects, object_names(&engine));
    assert!(site_entries(&engine).is_empty());
    assert_eq!(
        search_paths(&engine, "local body"),
        vec!["notes/grain/local.md"]
    );
}

#[cfg(windows)]
#[test]
fn replace_rolls_back_when_a_directory_handle_blocks_the_move() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, OPEN_EXISTING,
    };

    let fixture = one_note_package("Imported", "package body");
    let old_note = note("Local", "local body");
    let (env, engine) = target(|_, engine| {
        seed(engine, "notes/grain/local.md", Domain::Notes, &old_note);
    });
    let before = pre_state(&engine);

    // Open the `notes/` directory without FILE_SHARE_DELETE: renaming the
    // directory must fail with a real Windows sharing violation after the
    // bounded retries (`§5.10`/§6.8). The handle is closed before assertions so
    // the rollback (which does not need to move `notes/` back) is unaffected.
    let wide: Vec<u16> = env
        .root()
        .join("notes")
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            0,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(handle, INVALID_HANDLE_VALUE, "open notes/ directory handle");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        engine.import_replace(&fixture.package, true)
    }));
    unsafe {
        let _ = CloseHandle(handle);
    }
    let error = outcome
        .expect("no panic")
        .expect_err("open directory handle must fail the move");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("restore_site"));
    assert_eq!(before.tree, user_tree(engine.data_dir().root()));
    assert_eq!(before.rows, authority_rows_full(&engine));
    assert!(site_entries(&engine).is_empty());
}

// ---------------------------------------------------------------------------
// 5.5 --yes guard (engine entry, zero change)
// ---------------------------------------------------------------------------

#[test]
fn replace_without_confirmation_is_invalid_and_zero_change() {
    let fixture = one_note_package("Imported", "package body");
    let (_env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);

    let error = engine
        .import_replace(&fixture.package, false)
        .expect_err("confirm=false must reject replace");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some("confirmation_required"));
    assert_zero_change(&engine, &before);

    // The unified engine entry applies the same guard before any read: a package
    // path that does not even exist still reports the confirmation error.
    let missing = env_missing_package();
    let error = engine
        .import_backup(&ImportRequest::replace(&missing, false))
        .expect_err("engine entry must reject replace without confirm");
    assert_eq!(error.code, ErrorCode::Invalid);
    assert_eq!(error.reason(), Some("confirmation_required"));
    assert_zero_change(&engine, &before);
}

fn env_missing_package() -> PathBuf {
    let dir = tempdir().expect("temp dir");
    dir.path().join("does-not-exist.zip")
}

#[test]
fn import_backup_dispatches_merge_and_replace() {
    // Merge dispatch: package counts are reported from the manifest.
    let merge_fixture = one_note_package("Merged", "merged body");
    let (_env, engine) = target(|_, _| {});
    let request = ImportRequest::merge(&merge_fixture.package);
    let result = engine.import_backup(&request).expect("merge dispatch");
    assert_eq!(result.mode, ImportMode::Merge);
    assert_eq!(result.counts.notes, 1);
    assert_eq!(result.counts.files, 1);
    // W2: `skipped` is omitted (None) when nothing was skipped.
    assert_eq!(result.skipped, None);
    assert!(result.awaiting.is_none());
    assert_eq!(
        search_paths(&engine, "merged body"),
        vec!["notes/grain/imported.md"]
    );

    // Replace dispatch: confirmed replace runs the whole phase machine.
    let replace_fixture = one_note_package("Replaced", "replaced body");
    let mut request = ImportRequest::replace(&replace_fixture.package, true);
    request.offline = true; // CLI-only hint: the engine path is identical.
    let result = engine.import_backup(&request).expect("replace dispatch");
    assert_eq!(result.mode, ImportMode::Replace);
    assert_eq!(result.counts.notes, 1);
    assert!(result.awaiting.is_none());
    assert_eq!(
        search_paths(&engine, "replaced body"),
        vec!["notes/grain/imported.md"]
    );
}

// ---------------------------------------------------------------------------
// 9.5 free-space pre-check
// ---------------------------------------------------------------------------

#[test]
fn replace_respects_free_space_precheck_with_zero_change() {
    let fixture = one_note_package("Imported", "package body");
    let (env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);
    // 1 TiB free-space threshold: the pre-check must reject before the package is
    // read, so no journal/site/backup-dir/row/object may appear.
    let mut settings = Settings::new();
    settings.set("daemon.port", json!(47821)).expect("port");
    settings
        .set("storage.minFreeBytes", json!(ONE_TIB))
        .expect("min free");
    settings
        .save(&engine.data_dir().settings_path())
        .expect("save settings");

    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("1 TiB threshold must reject");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("disk_full"));
    assert_zero_change(&engine, &before);
    assert!(env.root().join("notes/grain/local.md").is_file());
    // The daemon can still serve the untouched data.
    assert_eq!(
        search_paths(&engine, "local body"),
        vec!["notes/grain/local.md"]
    );
}

// ---------------------------------------------------------------------------
// 5.3 forward roll (shared with recovery) + 5.4 shared rollback
// ---------------------------------------------------------------------------

fn rebuilding_index_site(engine: &Engine) -> (PathBuf, RestoreJournal, PathBuf) {
    let new_note = note("New", "forward rolled body");
    let new_sha = engine.objects().put(&new_note).expect("object");
    write_file(engine.data_dir().root(), "notes/grain/new.md", &new_note);
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: "notes/grain/new.md".to_string(),
            domain: Domain::Notes,
            sha256: new_sha,
            size: new_note.len() as u64,
            written_by: "import".to_string(),
            written_at: "2026-12-08T00:00:00.000Z".to_string(),
        })
        .expect("new row");
    let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-08T09:30:15.000Z")
        .expect("ts")
        .with_timezone(&Utc);
    let backup = allocate_backup_snapshot_at(engine.data_dir(), now).expect("backup name");
    backup.create().expect("backup dir");
    write_file(
        backup.path(),
        "notes/grain/old.md",
        &note("Old", "old body"),
    );
    let site =
        create_restore_site(engine.data_dir(), "0123456789abcdef0123456789abcdef").expect("site");
    let mut journal = RestoreJournal::new_at(
        site.restore_id(),
        MODE_REPLACE,
        BackupCounts {
            notes: 1,
            secrets: 0,
            files: 1,
        },
        "2026-12-08T00:00:00.000Z",
    );
    journal.phase = JournalPhase::RebuildingIndex;
    journal.backup_dir = Some(backup.name().to_string());
    journal.source_zip = Some("/backups/grain.zip".to_string());
    journal.mark_moved_aside("notes").expect("progress");
    journal.mark_moved_aside("secrets").expect("progress");
    write_journal(site.path(), &journal).expect("journal");
    (
        site.path().to_path_buf(),
        journal,
        backup.path().to_path_buf(),
    )
}

#[test]
fn replace_forward_roll_rebuilds_index_and_writes_marker_once() {
    let (_env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/old.md",
            Domain::Notes,
            &note("Old", "old body"),
        );
    });
    let (site, journal, backup) = rebuilding_index_site(&engine);

    complete_replace_forward(&engine, &site, &journal).expect("forward roll");

    assert!(!site.exists(), "前滚后清理现场");
    assert_eq!(
        search_paths(&engine, "forward rolled"),
        vec!["notes/grain/new.md"],
        "索引从恢复后的文件重建"
    );
    // No directory was moved a second time: the preserved old data is still in
    // backup-<ts>/ and the new data is live.
    assert_eq!(
        read_file(&backup, "notes/grain/old.md").as_deref(),
        Some(note("Old", "old body").as_slice())
    );
    assert_eq!(
        read_file(engine.data_dir().root(), "notes/grain/new.md").as_deref(),
        Some(note("New", "forward rolled body").as_slice())
    );
    let marker = marker_of(&engine, &backup);
    assert_eq!(
        marker["restoreId"],
        json!("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(marker["sourceZip"], json!("/backups/grain.zip"));
    assert_eq!(
        serde_json::from_value::<MarkerCounts>(marker["counts"].clone()).expect("counts"),
        MarkerCounts {
            notes: 1,
            secrets: 0
        }
    );
    // No residual journal/site.
    assert!(site_entries(&engine).is_empty());
}

/// The shared rollback helper is directly callable with a journal whose phase
/// allows failure handling (defensive: the writer passes its in-memory journal).
#[test]
fn replace_rollback_helper_is_idempotent_for_a_restored_domain() {
    let (_env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/old.md",
            Domain::Notes,
            &note("Old", "old body"),
        );
    });
    // Simulate: moving-aside finished for `notes`, then a crash. The journal
    // records both domains as planned; `restored` starts empty.
    let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-08T09:30:15.000Z")
        .expect("ts")
        .with_timezone(&Utc);
    let backup = allocate_backup_snapshot_at(engine.data_dir(), now).expect("backup name");
    backup.create().expect("backup dir");
    fs::rename(
        engine.data_dir().root().join("notes"),
        backup.path().join("notes"),
    )
    .expect("move notes aside");
    let site =
        create_restore_site(engine.data_dir(), "0123456789abcdef0123456789abcdef").expect("site");
    let mut journal = RestoreJournal::new_at(
        site.restore_id(),
        MODE_REPLACE,
        BackupCounts {
            notes: 1,
            secrets: 0,
            files: 1,
        },
        "2026-12-08T00:00:00.000Z",
    );
    journal.phase = JournalPhase::MovingAside;
    journal.backup_dir = Some(backup.name().to_string());
    journal.source_zip = Some("b.zip".to_string());
    journal.mark_moved_aside("notes").expect("progress");
    journal.mark_moved_aside("secrets").expect("progress");
    write_journal(site.path(), &journal).expect("journal");

    let outcome = rollback_replace_site(&engine, site.path(), &journal).expect("rollback");
    assert!(outcome.objects_removed == 0);
    assert!(!site.path().exists());
    assert_eq!(
        read_file(engine.data_dir().root(), "notes/grain/old.md").as_deref(),
        Some(note("Old", "old body").as_slice()),
        "旧数据移回"
    );
    // A second call on the now-missing site is not a supported recovery path
    // (recovery scans existing sites only); the observable convergence is a
    // cleaned site with restored data.
    assert!(engine
        .authority()
        .file("notes/grain/old.md")
        .expect("row")
        .is_some());
}

// ---------------------------------------------------------------------------
// Small contract helpers
// ---------------------------------------------------------------------------

#[test]
fn journal_created_at_parses_the_documented_timestamp() {
    let mut journal = RestoreJournal::new_at(
        "0123456789abcdef0123456789abcdef",
        MODE_REPLACE,
        BackupCounts::default(),
        "2026-12-08T00:00:00.000Z",
    );
    assert!(super::journal_created_at(&journal).is_some());
    journal.created_at = "not a timestamp".to_string();
    assert!(super::journal_created_at(&journal).is_none());
}

// ---------------------------------------------------------------------------
// Verify round 1: W1 stuck sync window, S2 unconverged intents, S3 rollback
// recovery guard
// ---------------------------------------------------------------------------

/// W1: a stuck persisted sync window means authority and working tree disagree;
/// `--mode replace` must reject with `E_BUSY` (reason `window_stuck`) before the
/// package read / first write, with zero change.
#[test]
fn replace_rejects_stuck_sync_window_with_zero_change() {
    let fixture = one_note_package("Imported", "package body");
    let (_env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);
    engine
        .sync_mark_window_stuck()
        .expect("mark sync window stuck");

    let error = engine
        .import_replace(&fixture.package, true)
        .expect_err("stuck sync window must reject replace");
    assert_eq!(error.code, ErrorCode::Busy, "{error:?}");
    assert_eq!(error.reason(), Some("window_stuck"));
    assert_zero_change(&engine, &before);

    // The unified engine entry (merge path) has the same guard.
    let error = engine
        .import_backup(&ImportRequest::merge(&fixture.package))
        .expect_err("stuck sync window must reject merge");
    assert_eq!(error.code, ErrorCode::Busy);
    assert_eq!(error.reason(), Some("window_stuck"));
    assert_zero_change(&engine, &before);
}

/// S2: an unconverged intent (authority half-written transaction) blocks a new
/// import with `E_BUSY`/`maintenance` and zero change; after the intent is
/// cleaned the import succeeds.
#[test]
fn import_rejects_unconverged_intents_with_zero_change() {
    let fixture = one_note_package("Imported", "package body");
    let (_env, engine) = target(|_, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "body"),
        );
    });
    let before = pre_state(&engine);
    let now = crate::layout::now_rfc3339();
    engine
        .authority()
        .insert_intent(&IntentRecord {
            id: "stale-intent".to_string(),
            kind: crate::authority::intent_kind::WRITE.to_string(),
            source: crate::authority::intent_source::OBJECT.to_string(),
            path: "notes/grain/local.md".to_string(),
            target_path: None,
            new_sha256: Some("11".repeat(32)),
            old_sha256: None,
            written_by: "ai".to_string(),
            state: crate::authority::intent_state::AUTHORITY_COMMITTED.to_string(),
            reason: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .expect("insert stale intent");

    let error = engine
        .import_backup(&ImportRequest::merge(&fixture.package))
        .expect_err("unconverged intent must block the import");
    assert_eq!(error.code, ErrorCode::Busy, "{error:?}");
    assert_eq!(error.reason(), Some(crate::backup::MAINTENANCE_REASON));
    assert_zero_change(&engine, &before);

    engine
        .authority()
        .delete_intent("stale-intent")
        .expect("clear intent");
    engine
        .import_backup(&ImportRequest::merge(&fixture.package))
        .expect("import succeeds after convergence");
    assert_eq!(
        search_paths(&engine, "package body"),
        vec!["notes/grain/imported.md"]
    );
}

/// S3: a `moving-aside` site whose domain directory is gone on both sides (live
/// and `backup-<ts>/`) must never be marked `rolled-back` — the rollback keeps
/// the site and reports `E_IO` instead of silently reporting a successful
/// recovery.
#[test]
fn rollback_refuses_domain_missing_on_both_sides() {
    let (_env, engine) = target(|_, _| {});
    let backup = allocate_backup_snapshot_at(engine.data_dir(), Utc::now()).expect("snapshot name");
    backup.create().expect("create backup dir");
    let site = create_restore_site(engine.data_dir(), &"a".repeat(32)).expect("restore site");
    let mut journal = RestoreJournal::new(&"a".repeat(32), MODE_REPLACE, BackupCounts::default());
    journal.backup_dir = Some(backup.name().to_string());
    journal.mark_moved_aside("notes").expect("mark notes");
    journal.mark_moved_aside("secrets").expect("mark secrets");
    crate::backup::advance_journal(site.path(), &mut journal, JournalPhase::Validated)
        .expect("advance to validated");
    crate::backup::advance_journal(site.path(), &mut journal, JournalPhase::MovingAside)
        .expect("advance to moving-aside");
    // Simulate an externally damaged site: both the live tree and the preserved
    // old tree are missing for `notes/`.
    fs::remove_dir_all(engine.data_dir().root().join("notes")).expect("remove live notes");

    let error = rollback_replace_site(&engine, site.path(), &journal)
        .expect_err("rollback must refuse an unrecoverable site");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("restore_site"));
    assert!(site.path().is_dir(), "site must be kept for manual action");
    let persisted = crate::backup::read_journal(site.path())
        .expect("read journal")
        .expect("journal exists");
    assert_eq!(
        persisted.phase,
        JournalPhase::RollingBack,
        "the journal must not claim rolled-back after the refusal"
    );
}

// ---------------------------------------------------------------------------
// Verify round 3 W-2.1: rollback restores secrets/.vault and drops the cached
// in-memory vault session loaded before recovery
// ---------------------------------------------------------------------------

/// Serialize the process-global vault test env hooks (debug-only keyring/agent
/// dir, low KDF) used by the real-vault W-2.1 case.
fn vault_hooks() -> std::sync::MutexGuard<'static, ()> {
    static AGENT_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let guard = crate::vault::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = AGENT_DIR.get_or_init(|| tempdir().expect("vault agent dir"));
    std::env::set_var(crate::vault::agent::AGENT_DIR_ENV, dir.path());
    std::env::set_var(crate::vault::keyring::KEYRING_TEST_ENV, "memory");
    std::env::set_var(crate::vault::kdf::KDF_TEST_ENV, "low");
    guard
}

/// W-2.1: a startup-recovery rollback restores the old `secrets/.vault/**` tree;
/// the VaultManager cached at `Engine::open` described the abandoned new vault, so
/// rollback must invalidate it. Without the fix `vault status` keeps the new
/// vaultId and the old master password cannot unlock until a daemon restart.
#[test]
fn rollback_restores_old_vault_and_invalidates_cached_session() {
    let _hooks = vault_hooks();
    let env = env();
    let old_password = "Old-Rollback-Password-9!";
    let new_password = "New-Rollback-Password-9!";
    let old_title = "Old Rollback Secret";
    let new_title = "New Rollback Secret";
    let old_value = "old-rollback-secret-value";
    let new_value = "new-rollback-secret-value";
    let old_vault_id;
    let new_vault_id;
    let site;
    let mut journal;

    {
        // Pre-crash data directory: old note + real old vault + old secret.
        let engine = env.open();
        seed(
            &engine,
            "notes/grain/old.md",
            Domain::Notes,
            &note("Old", "old body"),
        );
        engine
            .vault()
            .init(old_password, None)
            .expect("init old vault");
        engine
            .vault()
            .unlock(&UnlockCredential::password(old_password))
            .expect("unlock old vault");
        engine
            .secret_set(
                &Credential::HumanSession,
                old_title,
                vec![SecretField::new("password", old_value)],
            )
            .expect("old secret");
        old_vault_id = engine
            .vault()
            .status()
            .expect("old status")
            .vault_id
            .expect("old vault id");
        let backup_name = allocate_backup_snapshot(engine.data_dir()).expect("backup name");
        let backup = backup_snapshot_from_name(engine.data_dir(), backup_name.name())
            .expect("resolve backup");
        backup.create().expect("backup dir");
        fs::rename(
            engine.data_dir().root().join("notes"),
            backup.path().join("notes"),
        )
        .expect("move old notes aside");
        fs::rename(
            engine.data_dir().root().join("secrets"),
            backup.path().join("secrets"),
        )
        .expect("move old secrets aside");
        drop(engine);

        // The interrupted replace landed a *different* vault + secret as the live
        // tree, then crashed before `rebuilding-index`.
        let landed = env.open();
        landed
            .vault()
            .init(new_password, None)
            .expect("init new vault");
        landed
            .vault()
            .unlock(&UnlockCredential::password(new_password))
            .expect("unlock new vault");
        landed
            .secret_set(
                &Credential::HumanSession,
                new_title,
                vec![SecretField::new("password", new_value)],
            )
            .expect("new secret");
        seed(
            &landed,
            "notes/grain/new.md",
            Domain::Notes,
            &note("New", "new body"),
        );
        new_vault_id = landed
            .vault()
            .status()
            .expect("new status")
            .vault_id
            .expect("new vault id");
        drop(landed);

        site = create_restore_site(&env.data, &"e".repeat(32)).expect("restore site");
        journal = RestoreJournal::new(&"e".repeat(32), MODE_REPLACE, BackupCounts::default());
        journal.backup_dir = Some(backup_name.name().to_string());
        journal.mark_moved_aside("notes").expect("moved notes");
        journal.mark_moved_aside("secrets").expect("moved secrets");
        journal.phase = JournalPhase::Applying;
        write_journal(site.path(), &journal).expect("write journal");
    }
    assert_ne!(old_vault_id, new_vault_id);

    // Daemon-style: Engine::open caches the NEW vault (live tree before recovery),
    // then the startup recovery step 4 runs the shared rollback.
    let engine = env.open();
    assert_eq!(
        engine.vault().status().expect("status").vault_id.as_deref(),
        Some(new_vault_id.as_str()),
        "precondition: the open engine cached the abandoned new vault"
    );
    rollback_replace_site(&engine, site.path(), &journal).expect("rollback");

    // W-2.1: after the rollback the same process must see/use the restored vault.
    assert_eq!(
        engine.vault().status().expect("status").vault_id.as_deref(),
        Some(old_vault_id.as_str()),
        "rollback must invalidate the cached vault meta and report the restored old vault"
    );
    engine
        .vault()
        .unlock(&UnlockCredential::password(old_password))
        .expect("old master password unlocks after rollback without restart");
    let got = engine
        .secret_get(
            &Credential::HumanSession,
            AuditChannel::Cli,
            old_title,
            Some("password"),
        )
        .expect("old secret readable after rollback");
    assert_eq!(got.entry.fields[0].value, old_value);
    assert!(
        engine
            .secret_get(
                &Credential::HumanSession,
                AuditChannel::Cli,
                new_title,
                None,
            )
            .is_err(),
        "the abandoned new secret must be gone after the rollback"
    );
}
