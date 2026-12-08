//! Two-phase curation tests (tasks 7.1–7.3): phase-1 zero user change,
//! `curation-pending.json` contents, `curation.json` schema/binding/path
//! validation, and resume applying `add`/`skip`/`replace` with cleanup.

use std::fs;
use std::path::{Path, PathBuf};

use crate::backup::{
    find_pending_site, read_curation_pending, BackupExportRequest, Curation, CurationDecision,
    CurationItem, CurationPending, CurationSecretItem, ImportMode, ImportRequest,
};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::ErrorCode;
use crate::layout::DataDir;
use crate::notes::{self, Frontmatter};
use crate::types::{Domain, HealthState};
use crate::vault::crypto::{seal_entry, wrap_dek, SecretField, SecretPayload, KEY_BYTES};
use crate::vault::format;
use crate::vault::format::{KdfSpec, MetaV1, WrapType, WrapV1};
use tempfile::tempdir;

use super::super::merge::{PROVENANCE_FIELD, PROVENANCE_SOURCE};
use super::super::CURATION_PENDING_FILE_NAME;
use super::CURATION_FILE_NAME;

const VAULT_ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_VAULT_ID: &str = "fedcba9876543210fedcba9876543210";
const DEK: [u8; KEY_BYTES] = [7u8; KEY_BYTES];
const KEK: [u8; KEY_BYTES] = [9u8; KEY_BYTES];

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

/// Register one authoritative entry (object + `files` row + working file).
fn seed(engine: &Engine, relative: &str, domain: Domain, bytes: &[u8]) {
    let sha256 = engine.objects().put(bytes).expect("object");
    write_file(engine.data_dir().root(), relative, bytes);
    engine
        .authority()
        .upsert_file(&crate::authority::FileRecord {
            path: relative.to_string(),
            domain,
            sha256,
            size: bytes.len() as u64,
            written_by: "ai".to_string(),
            written_at: "2026-12-01T00:00:00.000Z".to_string(),
        })
        .expect("authority row");
}

/// Open a target data directory and build the index for the seeded rows.
fn target(init: impl FnOnce(&Env, &Engine)) -> (Env, Engine) {
    let env = env();
    let engine = env.open();
    init(&env, &engine);
    engine.rebuild_index(false).expect("build target index");
    (env, engine)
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

/// Write a structurally valid v1 vault into `data` (recovery/raw wrap).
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

/// Valid ciphertext shell sealed with `VAULT_ID`/`DEK` for its exact path.
fn secret_shell(path: &str, title: &str, sentinel: &str) -> Vec<u8> {
    let payload = SecretPayload::new(vec![
        SecretField::new("username", "alice"),
        SecretField::new("password", sentinel),
    ]);
    let block = seal_entry(&DEK, VAULT_ID, path, &payload).expect("seal entry");
    crate::secrets::shell::SecretShell::new(title, "2026-12-05", "2026-12-05", block)
        .expect("shell")
        .render()
        .expect("render shell")
}

/// Source data directory + real exporter package (reader/validator exercised).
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

/// Same but as a split package directory (exercises `packageSha256` split).
fn split_package_with(init: impl FnOnce(&Env, &Engine)) -> Fixture {
    let env = env();
    let engine = env.open();
    init(&env, &engine);
    let out = env.root().join("package-parts");
    engine
        .export_backup(&BackupExportRequest::new(&out).with_part_max_bytes(1024 * 1024))
        .expect("export split package");
    Fixture {
        _env: env,
        package: out,
    }
}

// ---------------------------------------------------------------------------
// Assertions / helpers
// ---------------------------------------------------------------------------

fn user_tree(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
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
    let mut out = std::collections::BTreeMap::new();
    for domain in ["notes", "secrets"] {
        walk(root, &root.join(domain), &mut out);
    }
    out
}

fn authority_rows(engine: &Engine) -> Vec<(String, String, String)> {
    engine
        .authority()
        .files()
        .expect("files")
        .into_iter()
        .map(|record| (record.path, record.sha256, record.written_by))
        .collect()
}

fn trash_rows(engine: &Engine) -> Vec<(String, Option<String>)> {
    engine
        .trash_list(1000, 0)
        .expect("trash list")
        .items
        .into_iter()
        .map(|item| (item.path, item.reason))
        .collect()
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

fn search_paths(engine: &Engine, query: &str) -> Vec<String> {
    let result = engine
        .search_notes(&crate::types::SearchQuery {
            query: query.to_string(),
            ..Default::default()
        })
        .expect("search");
    result.hits.into_iter().map(|hit| hit.path).collect()
}

fn curate_request(package: &Path) -> ImportRequest {
    ImportRequest {
        from: Some(package.to_path_buf()),
        resume: None,
        mode: ImportMode::Merge,
        on_conflict: None,
        curate: true,
        offline: false,
        confirm: false,
    }
}

fn resume_request(restore_id: &str) -> ImportRequest {
    ImportRequest {
        from: None,
        resume: Some(restore_id.to_string()),
        mode: ImportMode::Merge,
        on_conflict: None,
        curate: false,
        offline: false,
        confirm: false,
    }
}

/// Phase 1 through the unified engine entry, returning `(site, pending)`.
fn run_curate(engine: &Engine, package: &Path) -> (PathBuf, CurationPending) {
    let result = engine
        .import_backup(&curate_request(package))
        .expect("curate phase 1");
    assert_eq!(result.awaiting.as_deref(), Some("curation"));
    assert_eq!(result.mode, ImportMode::Merge);
    assert_eq!(result.skipped, None);
    let curation_path = result.curation_path.clone().expect("curationPath");
    assert!(
        curation_path.ends_with(CURATION_FILE_NAME),
        "curationPath 必须指向现场的 curation.json：{curation_path}"
    );
    assert!(
        !Path::new(&curation_path).exists(),
        "curation.json 由用户/AI 写入，phase 1 不生成"
    );
    let (site, pending) =
        find_pending_site(engine.data_dir(), &result.restore_id).expect("pending site");
    assert_eq!(pending.restore_id, result.restore_id);
    (site.path().to_path_buf(), pending)
}

/// Build a schema-valid curation.json bound to `pending`.
fn curation_for(pending: &CurationPending, items: Vec<(&str, CurationDecision)>) -> Curation {
    Curation {
        v: 1,
        restore_id: pending.restore_id.clone(),
        package_sha256: pending.package_sha256.clone(),
        manifest_sha256: pending.manifest_sha256.clone(),
        source_set_sha256: pending.source_set_sha256.clone(),
        generated_at: Some("2026-12-08T00:00:00.000Z".to_string()),
        items: items
            .into_iter()
            .map(|(path, decision)| CurationItem {
                source_path: path.to_string(),
                title: None,
                project: None,
                r#type: None,
                tags: None,
                keywords: None,
                decision,
            })
            .collect(),
        secrets: Vec::new(),
    }
}

fn write_curation(site: &Path, curation: &Curation) {
    fs::write(
        site.join(CURATION_FILE_NAME),
        serde_json::to_vec_pretty(curation).expect("curation json"),
    )
    .expect("write curation.json");
}

fn expect_error(
    engine: &Engine,
    request: &ImportRequest,
    code: ErrorCode,
    reason: Option<&str>,
) -> crate::error::GrainError {
    let error = engine.import_backup(request).expect_err("import must fail");
    assert_eq!(error.code, code, "{error:?}");
    if let Some(reason) = reason {
        assert_eq!(error.reason(), Some(reason), "{error:?}");
    }
    error
}

// ---------------------------------------------------------------------------
// 7.1 phase 1: pending site + zero user change
// ---------------------------------------------------------------------------

#[test]
fn curate_phase_one_changes_no_user_data_and_pending_matches_the_package() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
        seed(
            source,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "package b body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local only body"),
        );
    });

    let package = super::super::BackupPackage::open(
        &fixture.package,
        super::super::ImportLimits::from_settings(&Settings::new()),
    )
    .expect("open package");
    let expected_package_sha = package.package_sha256().to_string();
    let expected_source_set = package.source_set_sha256().to_string();
    let expected_manifest_sha = package.manifest_sha256().to_string();
    let expected_files = package.files().len() as u64;
    let expected_bytes = package.total_bytes();

    let before_tree = user_tree(env.root());
    let before_rows = authority_rows(&engine);
    let before_trash = trash_rows(&engine);
    let before_intents = engine.authority().intents().expect("intents").len();
    let before_search = search_paths(&engine, "local only body");
    assert!(!engine.maintenance_active());

    let (site, pending) = run_curate(&engine, &fixture.package);

    // Pending file = the documented binding fields (§5.13).
    let parsed = read_curation_pending(&site).expect("read pending");
    assert_eq!(parsed, pending);
    assert_eq!(pending.v, 1);
    assert_eq!(pending.package_sha256, expected_package_sha);
    assert_eq!(pending.source_set_sha256, expected_source_set);
    assert_eq!(
        pending.manifest_sha256.as_deref(),
        Some(expected_manifest_sha.as_str())
    );
    assert_eq!(pending.file_count, expected_files);
    assert_eq!(pending.bytes, expected_bytes);
    assert!(!pending.created_at.is_empty());
    assert!(site.join(CURATION_PENDING_FILE_NAME).is_file());
    // No replace journal: a curation site is a valid pending scene, not a
    // half-finished replace (§5.13/§6.13).
    assert!(!site.join(crate::backup::JOURNAL_FILE_NAME).exists());
    // Extracted package content lives only under the site.
    assert!(site.join("data/notes/grain/a.md").is_file());

    // Zero user-data change.
    assert_eq!(
        user_tree(env.root()),
        before_tree,
        "notes/secrets unchanged"
    );
    assert_eq!(authority_rows(&engine), before_rows, "authority unchanged");
    assert_eq!(trash_rows(&engine), before_trash, "trash unchanged");
    assert_eq!(
        engine.authority().intents().expect("intents").len(),
        before_intents,
        "no intent is written by phase 1"
    );
    assert_eq!(search_paths(&engine, "local only body"), before_search);
    assert!(!engine.maintenance_active());

    // The phase-1 site is preserved by startup recovery (a pending scene, not a
    // failed import) and no user data is touched by convergence.
    let report = engine.run_recovery().expect("run recovery");
    assert_eq!(report.backup_sites_seen, 1, "report: {report:?}");
    assert_eq!(report.backup_sites_converged, 0, "report: {report:?}");
    assert_eq!(report.backup_sites_kept, 0, "report: {report:?}");
    assert!(
        report
            .reasons
            .iter()
            .any(|reason| reason.starts_with("backup_curation_site_pending")),
        "reasons: {:?}",
        report.reasons
    );
    assert!(site.join(CURATION_PENDING_FILE_NAME).is_file());
    assert_eq!(user_tree(env.root()), before_tree);

    // A second `--curate` of the same package cannot stomp the pending site.
    let error = engine
        .import_backup(&curate_request(&fixture.package))
        .expect_err("pending site conflict");
    assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
    assert_eq!(
        error.reason(),
        Some(crate::backup::RESTORE_SITE_CONFLICT_REASON)
    );
    assert_eq!(
        site_entries(&engine),
        vec![site.file_name().unwrap().to_string_lossy()]
    );
}

#[test]
fn split_package_curate_writes_the_documented_package_sha256() {
    // A split package: `packageSha256` = H(H(backup.json) || parts records), not
    // just the manifest hash (the two differ, so the definition is observable).
    let fixture = split_package_with(|_env, source| {
        let body = "x".repeat(300 * 1024);
        seed(
            source,
            "notes/grain/big-a.md",
            Domain::Notes,
            &note("Big A", &body),
        );
    });
    let (_env, engine) = target(|_, _| {});
    let (site, pending) = run_curate(&engine, &fixture.package);
    assert_ne!(
        pending.package_sha256,
        pending.manifest_sha256.clone().expect("manifest hash"),
        "分包 packageSha256 必须由 backup.json 哈希 + 各卷记录派生"
    );
    assert!(fs::metadata(site.join("data/notes/grain/big-a.md")).is_ok());
    assert_eq!(pending.file_count, 1);

    let package = super::super::BackupPackage::open(
        &fixture.package,
        super::super::ImportLimits::from_settings(&Settings::new()),
    )
    .expect("open split package");
    // Independent recomputation of the documented split definition: the pending
    // value must be SHA256(hex(SHA256(backup.json)) || name\0sha256\0bytes\n …).
    let backup_json = fs::read(fixture.package.join("backup.json")).expect("backup.json");
    let document: serde_json::Value =
        serde_json::from_slice(&backup_json).expect("backup.json json");
    let mut parts: Vec<(String, String, u64)> = document["parts"]
        .as_array()
        .expect("parts")
        .iter()
        .map(|part| {
            (
                part["name"].as_str().expect("name").to_string(),
                part["sha256"].as_str().expect("sha256").to_string(),
                part["bytes"].as_u64().expect("bytes"),
            )
        })
        .collect();
    parts.sort_by(|left, right| left.0.cmp(&right.0));
    let manifest_sha = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(&backup_json))
    };
    let expected = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(manifest_sha.as_bytes());
        for (name, sha256, bytes) in &parts {
            hasher.update(name.as_bytes());
            hasher.update([0u8]);
            hasher.update(sha256.as_bytes());
            hasher.update([0u8]);
            hasher.update(bytes.to_string().as_bytes());
            hasher.update(b"\n");
        }
        hex::encode(hasher.finalize())
    };
    assert_eq!(pending.package_sha256, expected, "§5.13 packageSha256 定义");
    assert_eq!(pending.package_sha256, package.package_sha256());
    assert_eq!(
        pending.manifest_sha256.as_deref(),
        Some(manifest_sha.as_str()),
        "manifestSha256 是 backup.json 字节哈希"
    );

    // Single package: packageSha256 == manifestSha256 (byte definition).
    let single = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/one.md",
            Domain::Notes,
            &note("One", "one body"),
        );
    });
    let (_env2, engine2) = target(|_, _| {});
    let (_site2, pending2) = run_curate(&engine2, &single.package);
    assert_eq!(
        pending2.package_sha256,
        pending2.manifest_sha256.clone().expect("manifest hash"),
        "单包 packageSha256 必须是 manifest.json 字节的 sha256"
    );
}

// ---------------------------------------------------------------------------
// 7.2 curation.json schema / binding / path validation
// ---------------------------------------------------------------------------

#[test]
fn binding_mismatch_is_a_conflict_that_keeps_the_site() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);
    let before_tree = user_tree(env.root());
    let before_rows = authority_rows(&engine);

    // Each binding field must be verified.
    for field in ["restoreId", "packageSha256", "sourceSetSha256"] {
        let mut curation =
            curation_for(&pending, vec![("notes/grain/a.md", CurationDecision::Add)]);
        match field {
            "restoreId" => curation.restore_id = "f".repeat(32),
            "packageSha256" => curation.package_sha256 = "f".repeat(64),
            _ => curation.source_set_sha256 = "f".repeat(64),
        }
        write_curation(&site, &curation);
        let error = expect_error(
            &engine,
            &resume_request(&pending.restore_id),
            ErrorCode::Conflict,
            Some(super::super::CURATION_BINDING_REASON),
        );
        assert!(error.message.contains(field), "{error:?}");
        assert!(site.join(CURATION_PENDING_FILE_NAME).is_file(), "现场保留");
        assert_eq!(user_tree(env.root()), before_tree, "{field}: 零写入");
        assert_eq!(authority_rows(&engine), before_rows, "{field}: 零写入");
    }
}

#[test]
fn malformed_curation_is_invalid_and_keeps_the_site() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
        seed(
            source,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "package b body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);
    let before_tree = user_tree(env.root());

    // Missing curation.json.
    let request = resume_request(&pending.restore_id);
    expect_error(
        &engine,
        &request,
        ErrorCode::Invalid,
        Some(super::super::CURATION_INVALID_REASON),
    );
    assert!(!site.join(CURATION_FILE_NAME).exists());
    assert!(site.join(CURATION_PENDING_FILE_NAME).is_file());

    // Unparsable JSON.
    fs::write(site.join(CURATION_FILE_NAME), b"{ broken").unwrap();
    expect_error(
        &engine,
        &request,
        ErrorCode::Invalid,
        Some(super::super::CURATION_INVALID_REASON),
    );

    // Wrong version: v>1 is the documented compatibility rejection.
    let mut curation = curation_for(&pending, Vec::new());
    curation.v = 2;
    write_curation(&site, &curation);
    expect_error(
        &engine,
        &request,
        ErrorCode::Unsupported,
        Some(super::super::CURATION_VERSION_REASON),
    );

    // Unsorted items.
    let curation = curation_for(
        &pending,
        vec![
            ("notes/grain/b.md", CurationDecision::Add),
            ("notes/grain/a.md", CurationDecision::Add),
        ],
    );
    write_curation(&site, &curation);
    expect_error(
        &engine,
        &request,
        ErrorCode::Invalid,
        Some(super::super::CURATION_INVALID_REASON),
    );

    // Path not present in the package content set.
    let mut curation = curation_for(
        &pending,
        vec![("notes/grain/not-in-package.md", CurationDecision::Add)],
    );
    curation.items[0].source_path = "notes/grain/not-in-package.md".to_string();
    write_curation(&site, &curation);
    expect_error(
        &engine,
        &request,
        ErrorCode::Invalid,
        Some(super::super::CURATION_INVALID_REASON),
    );

    // A deployment vault path is not a decision target.
    let curation = curation_for(
        &pending,
        vec![("secrets/.vault/meta.json", CurationDecision::Add)],
    );
    assert!(curation.items.len() == 1);
    write_curation(&site, &curation);
    expect_error(
        &engine,
        &request,
        ErrorCode::Invalid,
        Some(super::super::CURATION_INVALID_REASON),
    );

    assert!(site.join(CURATION_PENDING_FILE_NAME).is_file(), "现场保留");
    assert_eq!(user_tree(env.root()), before_tree, "零写入");
}

#[test]
fn missing_pending_site_is_not_found() {
    let (_env, engine) = target(|_, _| {});
    let unknown = "a".repeat(32);
    let error = expect_error(
        &engine,
        &resume_request(&unknown),
        ErrorCode::NotFound,
        Some(super::super::RESUME_SITE_MISSING_REASON),
    );
    assert!(error.message.contains("restoreId"));
}

#[test]
fn tampered_site_content_is_io_error_and_keeps_the_site() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);
    write_curation(
        &site,
        &curation_for(&pending, vec![("notes/grain/a.md", CurationDecision::Add)]),
    );
    // Between the phases the extracted bytes change → sourceSetSha256 no longer
    // matches the pending binding; resume must refuse instead of importing
    // corrupted bytes.
    fs::write(
        site.join("data/notes/grain/a.md"),
        note("Alpha", "tampered body"),
    )
    .unwrap();
    let before_tree = user_tree(env.root());
    expect_error(
        &engine,
        &resume_request(&pending.restore_id),
        ErrorCode::Io,
        Some(super::super::RESTORE_SITE_INVALID_REASON),
    );
    assert!(site.join(CURATION_PENDING_FILE_NAME).is_file());
    assert_eq!(user_tree(env.root()), before_tree);
}

// ---------------------------------------------------------------------------
// 7.3 resume applies the curation
// ---------------------------------------------------------------------------

#[test]
fn resume_applies_replace_skip_and_add_only_semantics() {
    let package_a = note("Alpha", "package a body");
    let package_b = note("Beta", "package b body");
    let package_c = note("Gamma", "shared c body");
    let fixture = package_with(|_env, source| {
        seed(source, "notes/grain/a.md", Domain::Notes, &package_a);
        seed(source, "notes/grain/b.md", Domain::Notes, &package_b);
        seed(source, "notes/grain/c.md", Domain::Notes, &package_c);
    });
    let local_a = note("Alpha", "local a body");
    let (env, engine) = target(|_env, engine| {
        seed(engine, "notes/grain/a.md", Domain::Notes, &local_a);
        seed(engine, "notes/grain/c.md", Domain::Notes, &package_c);
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local only body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);
    write_curation(
        &site,
        &curation_for(
            &pending,
            vec![
                ("notes/grain/a.md", CurationDecision::Replace),
                ("notes/grain/b.md", CurationDecision::Skip),
            ],
        ),
    );

    let result = engine
        .import_backup(&resume_request(&pending.restore_id))
        .expect("resume");
    assert_eq!(result.restore_id, pending.restore_id);
    assert_eq!(result.mode, ImportMode::Merge);
    assert_eq!(result.curation_path, None);
    assert_eq!(result.awaiting, None);
    assert_eq!(result.counts.notes, 3);
    assert_eq!(result.counts.files, 3);

    // `replace`: package bytes win, the previous version is restorable from the
    // trash with the documented reason.
    assert_eq!(read_file(env.root(), "notes/grain/a.md"), Some(package_a));
    let trash = trash_rows(&engine);
    assert_eq!(trash.len(), 1, "trash: {trash:?}");
    assert_eq!(trash[0].0, "notes/grain/a.md");
    assert_eq!(trash[0].1.as_deref(), Some("overwrite"));
    // `skip`: absent.
    assert_eq!(read_file(env.root(), "notes/grain/b.md"), None);
    // Unlisted `c.md` defaults to add: identical bytes are skipped (no write),
    // which counts as skipped. Local additions are untouched.
    assert_eq!(read_file(env.root(), "notes/grain/c.md"), Some(package_c));
    assert!(read_file(env.root(), "notes/grain/local.md").is_some());
    assert_eq!(result.skipped, Some(2), "skip + occupied add");

    // Index/authority agree, no provenance is injected on a replace.
    let rows = authority_rows(&engine);
    let paths: Vec<&str> = rows.iter().map(|(path, _, _)| path.as_str()).collect();
    assert!(paths.contains(&"notes/grain/a.md"));
    assert!(!paths.contains(&"notes/grain/b.md"));
    assert!(paths.contains(&"notes/grain/local.md"));
    assert_eq!(
        search_paths(&engine, "package a body"),
        vec!["notes/grain/a.md"]
    );
    let imported = read_file(env.root(), "notes/grain/a.md").expect("bytes");
    let imported = String::from_utf8(imported).expect("utf8");
    assert!(
        !imported.contains(PROVENANCE_FIELD),
        "覆盖不注入 provenance"
    );
    let new_note =
        String::from_utf8(read_file(env.root(), "notes/grain/local.md").unwrap()).unwrap();
    assert!(!new_note.contains(PROVENANCE_SOURCE));

    // Success cleans the site and the pending marker.
    assert_eq!(site_entries(&engine), Vec::<String>::new());
    assert!(!site.join(CURATION_PENDING_FILE_NAME).exists());
    // Idempotence guard: a second resume of the cleaned site is not found.
    expect_error(
        &engine,
        &resume_request(&pending.restore_id),
        ErrorCode::NotFound,
        Some(super::super::RESUME_SITE_MISSING_REASON),
    );
}

#[test]
fn resume_add_never_conflicts_and_keeps_the_new_target_data() {
    // Phase 1 sees a clean target; between the phases a local note appears at the
    // same path with different bytes (task 7.4: resume judges the then-current
    // state, add is add-only, nothing is lost or overwritten).
    let package_a = note("Alpha", "package a body");
    let fixture = package_with(|_env, source| {
        seed(source, "notes/grain/a.md", Domain::Notes, &package_a);
        seed(
            source,
            "notes/grain/new.md",
            Domain::Notes,
            &note("New", "brand new body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local only body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);

    // Between the two phases: the path the package wants to add becomes occupied
    // by a newer local note (daemon could be running here; task 7.4).
    let later_local = note("Alpha by user", "user wrote this later");
    seed(&engine, "notes/grain/a.md", Domain::Notes, &later_local);

    write_curation(
        &site,
        &curation_for(&pending, vec![("notes/grain/a.md", CurationDecision::Add)]),
    );
    let result = engine
        .import_backup(&resume_request(&pending.restore_id))
        .expect("add-only resume must not conflict");
    assert_eq!(
        result.skipped,
        Some(1),
        "occupied add is skipped and counted"
    );
    assert_eq!(
        read_file(env.root(), "notes/grain/a.md"),
        Some(later_local.clone())
    );
    let new_note =
        String::from_utf8(read_file(env.root(), "notes/grain/new.md").expect("new note bytes"))
            .expect("utf8");
    assert!(
        new_note.contains("brand new body") && new_note.contains(PROVENANCE_FIELD),
        "unlisted file defaults to add (with provenance): {new_note}"
    );
    assert!(authority_rows(&engine)
        .iter()
        .any(|(path, _, _)| path == "notes/grain/a.md"));
    assert_eq!(site_entries(&engine), Vec::<String>::new());
}

#[test]
fn resume_add_injects_provenance_on_a_new_path() {
    let fixture = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/new.md",
            Domain::Notes,
            &note("New", "new body"),
        );
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let (site, pending) = run_curate(&engine, &fixture.package);
    write_curation(&site, &curation_for(&pending, Vec::new()));
    let result = engine
        .import_backup(&resume_request(&pending.restore_id))
        .expect("resume");
    // W2: `skipped` is omitted (None) when nothing was skipped.
    assert_eq!(result.skipped, None);
    let imported = String::from_utf8(read_file(env.root(), "notes/grain/new.md").expect("bytes"))
        .expect("utf8");
    assert!(imported.contains(PROVENANCE_FIELD));
    assert!(imported.contains("original_path: notes/grain/new.md"));
    assert!(imported.contains("source: backup"));
    assert_eq!(site_entries(&engine), Vec::<String>::new());
}

#[test]
fn resume_adopts_the_package_vault_and_imports_ciphertext_secrets() {
    let secret = secret_shell("secrets/github.md", "GitHub", "sentinel-secret-value");
    let fixture = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &secret);
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
    });
    let (env, engine) = target(|_, _| {});
    let (site, pending) = run_curate(&engine, &fixture.package);
    let mut curation = curation_for(&pending, vec![("notes/grain/a.md", CurationDecision::Add)]);
    curation.secrets = vec![CurationSecretItem {
        source_path: "secrets/github.md".to_string(),
        title: None,
        decision: CurationDecision::Add,
    }];
    write_curation(&site, &curation);
    let result = engine
        .import_backup(&resume_request(&pending.restore_id))
        .expect("resume");
    // W3 (verify): counts use the manifest口径 — `secrets` includes the package
    // `secrets/.vault/**` control files (meta + wrap), not only `files` rows.
    assert_eq!(result.counts.notes, 1);
    assert_eq!(result.counts.files, 4, "1 note + 1 secret + 2 vault files");
    assert_eq!(
        result.counts.secrets, 3,
        "secrets 必须计入 secrets/.vault/**"
    );
    // Vault adopted, ciphertext imported unchanged (never decrypted).
    let meta = format::read_meta(engine.data_dir())
        .expect("meta")
        .expect("vault");
    assert_eq!(meta.vault_id, VAULT_ID);
    assert_eq!(read_file(env.root(), "secrets/github.md"), Some(secret));
    let rows = authority_rows(&engine);
    assert!(rows.iter().any(|(path, _, _)| path == "secrets/github.md"));
    assert_eq!(site_entries(&engine), Vec::<String>::new());
}

#[test]
fn resume_vault_conflict_keeps_the_site_and_writes_nothing() {
    let fixture = package_with(|env, source| {
        write_test_vault(&env.data, OTHER_VAULT_ID);
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "package a body"),
        );
    });
    // Phase 1 already rejects a package vault that can never merge (§6.8 vault
    // rule), so the target must have no vault for phase 1 to pass; then a
    // different vault appears between the phases and resume must conflict.
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let (_site, pending) = run_curate(&engine, &fixture.package);
    // Between the phases the target gets its own, different vault.
    write_test_vault(&env.data, VAULT_ID);
    let (site, _pending) = find_pending_site(engine.data_dir(), &pending.restore_id).unwrap();
    write_curation(
        site.path(),
        &curation_for(&pending, vec![("notes/grain/a.md", CurationDecision::Add)]),
    );
    let before_tree = user_tree(env.root());
    let error = expect_error(
        &engine,
        &resume_request(&pending.restore_id),
        ErrorCode::Conflict,
        Some(crate::backup::VAULT_CONFLICT_REASON),
    );
    assert!(error.message.contains("vaultId") || error.message.contains("密码库"));
    assert!(site.path().join(CURATION_PENDING_FILE_NAME).is_file());
    assert_eq!(user_tree(env.root()), before_tree);
}

#[test]
fn curate_option_combinations_are_rejected_before_any_read() {
    let (_env, engine) = target(|_, _| {});
    let missing = Path::new("does-not-exist.zip");
    // --curate + --resume
    let mut request = curate_request(missing);
    request.resume = Some("a".repeat(32));
    expect_error(&engine, &request, ErrorCode::Invalid, None);
    // --curate + --mode replace
    let mut request = curate_request(missing);
    request.mode = ImportMode::Replace;
    request.confirm = true;
    expect_error(&engine, &request, ErrorCode::Invalid, None);
    // --curate without --from
    let mut request = curate_request(missing);
    request.from = None;
    expect_error(&engine, &request, ErrorCode::Invalid, None);
    // Nothing was created for the missing package.
    assert!(site_entries(&engine).is_empty());
}

#[test]
fn phase_one_cleans_the_site_when_a_package_check_fails() {
    // A package whose note violates §5.2 is rejected during phase 1 and leaves
    // no restore site behind (§5.10 cleanup rule).
    let bad = b"---\ntitle: Bad\nproject: grain\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nno keywords\n";
    let fixture = package_with(|_env, source| {
        seed(source, "notes/grain/bad.md", Domain::Notes, bad);
    });
    let (env, engine) = target(|_env, engine| {
        seed(
            engine,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "local body"),
        );
    });
    let before_tree = user_tree(env.root());
    let error = engine
        .import_backup(&curate_request(&fixture.package))
        .expect_err("invalid note");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some(crate::backup::NOTE_INVALID_REASON));
    assert!(site_entries(&engine).is_empty(), "失败后现场必须清理");
    assert_eq!(user_tree(env.root()), before_tree);
}
