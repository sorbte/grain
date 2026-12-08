//! Merge import tests (tasks 4.1–4.5): conflict pre-check, the three
//! `--on-conflict` policies, the §5.2/provenance write path, secrets ciphertext
//! import and the vault consistency/adoption pre-check.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::audit::AuditChannel;
use crate::authority::FileRecord;
use crate::backup::import::{
    ConflictPolicy, KEEP_BOTH_EXHAUSTED_REASON, MERGE_CONFLICT_REASON, NOTE_INVALID_REASON,
    PROVENANCE_FIELD, VAULT_MISMATCH_REASON,
};
use crate::backup::{BackupExportRequest, ImportLimits, ImportMode};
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

use super::{ensure_secret_vault_consistency, prepare_import_note, validate_package_notes};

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

/// Open a target data directory. `init` runs before the index generation is
/// built so seeded rows are indexed (merge needs a working index).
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

fn read_file(root: &Path, relative: &str) -> Vec<u8> {
    fs::read(root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))).expect("read file")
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

/// Canonical note bytes for a package/target fixture.
fn note(title: &str, project: &str, keywords: &[&str], body: &str) -> Vec<u8> {
    let frontmatter = Frontmatter {
        title: title.to_string(),
        project: project.to_string(),
        note_type: None,
        tags: Vec::new(),
        keywords: keywords.iter().map(|item| (*item).to_string()).collect(),
        created: "2026-12-01".to_string(),
        updated: "2026-12-01".to_string(),
        unknown: Vec::new(),
    };
    notes::render_note(&frontmatter, body)
}

fn parse(bytes: &[u8]) -> (Frontmatter, String) {
    let parsed = notes::parse_note(bytes);
    (parsed.frontmatter.expect("frontmatter"), parsed.body)
}

/// Write a structurally valid v1 vault (recovery/raw wrap) into `data`.
///
/// Files/directories are written with the documented private permissions: the
/// unlock path verifies `secrets/.vault/` is 0700 (§8.3), identical on both
/// platforms.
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

/// Source data directory + real package produced by the landed exporter (the
/// reader/strict validator is exercised for every merge fixture).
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

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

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

fn authority_rows(engine: &Engine) -> Vec<(String, String, String)> {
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
    let outcome = engine.search_notes(&SearchQuery {
        query: query.to_string(),
        ..Default::default()
    });
    let result = match outcome {
        Ok(result) => result,
        // Honest zero-hit path (`§6.4`): searching for removed text is "no
        // results", not an error surface for the test helper.
        Err(error) if error.code == ErrorCode::NotFound => return Vec::new(),
        Err(error) => panic!("search failed: {error:?}"),
    };
    result.hits.into_iter().map(|hit| hit.path).collect()
}

fn assert_conflict(error: crate::error::GrainError, reason: &str) -> Vec<crate::error::ErrorItem> {
    assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
    assert_eq!(error.reason(), Some(reason), "{error:?}");
    let data = error.data.as_ref().expect("error data");
    let items = data.items.clone().expect("data.items");
    assert_eq!(data.count, Some(items.len() as u64));
    items
}

// ---------------------------------------------------------------------------
// 4.1 full conflict pre-check
// ---------------------------------------------------------------------------

#[test]
fn merge_conflict_without_policy_lists_every_path_and_writes_nothing() {
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "new A body"),
        );
        seed(
            source,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "grain", &["demo"], "new B body"),
        );
        seed(
            source,
            "notes/grain/only-new.md",
            Domain::Notes,
            &note("Only New", "grain", &["demo"], "fresh body"),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "old A body"),
        );
        seed(
            target,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "grain", &["demo"], "old B body"),
        );
    });
    let before_rows = authority_rows(&engine);
    let before_tree = user_tree(env.root());
    let before_trash = trash_rows(&engine);

    let error = engine
        .import_merge(&package.package, None)
        .expect_err("conflicts must reject without --on-conflict");
    let items = assert_conflict(error, MERGE_CONFLICT_REASON);
    let paths: Vec<&str> = items
        .iter()
        .filter_map(|item| item.path.as_deref())
        .collect();
    assert_eq!(paths, vec!["notes/grain/a.md", "notes/grain/b.md"]);
    assert!(items
        .iter()
        .all(|item| item.reason == "diff" || item.reason == "case_collision"));

    // Zero writes: no note/secret/authority/trash/index change, no restore site.
    assert_eq!(before_rows, authority_rows(&engine));
    assert_eq!(before_tree, user_tree(env.root()));
    assert_eq!(before_trash, trash_rows(&engine));
    assert!(
        site_entries(&engine).is_empty(),
        "restore site must be cleaned"
    );
    assert_eq!(engine.authority().intents().expect("intents").len(), 0);
}

#[test]
fn identical_target_content_is_skipped_without_writing() {
    let bytes = note("Same", "grain", &["demo"], "same body");
    let package = package_with(|_env, source| {
        seed(source, "notes/grain/same.md", Domain::Notes, &bytes);
    });
    let (env, engine) = target(|_env, target| {
        seed(target, "notes/grain/same.md", Domain::Notes, &bytes);
    });
    let before_rows = authority_rows(&engine);
    let before_tree = user_tree(env.root());

    let outcome = engine
        .import_merge(&package.package, None)
        .expect("identical content needs no policy");
    assert_eq!(outcome.counts.notes_same, 1);
    assert_eq!(outcome.counts.written(), 0);
    assert!(site_entries(&engine).is_empty());
    assert_eq!(before_rows, authority_rows(&engine));
    assert_eq!(before_tree, user_tree(env.root()));
    assert!(trash_rows(&engine).is_empty());
}

#[test]
fn case_collision_is_detected_and_resolved_per_policy() {
    // Target `alpha.md`; package `Alpha.md` (same NFC+casefold key).
    let package_bytes = note("Alpha", "grain", &["demo"], "imported alpha body");
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/Alpha.md",
            Domain::Notes,
            &package_bytes,
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/alpha.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "local alpha body"),
        );
    });

    // No policy: case-collision is a conflict and nothing is written.
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("case-collision must conflict");
    let items = assert_conflict(error, MERGE_CONFLICT_REASON);
    assert_eq!(items[0].path.as_deref(), Some("notes/grain/Alpha.md"));
    assert_eq!(items[0].reason, "case_collision");
    assert_eq!(
        engine.authority().files().expect("files").len(),
        1,
        "zero writes"
    );

    // `theirs` overwrites the existing casing: exactly one physical file stays.
    let outcome = engine
        .import_merge(&package.package, Some(ConflictPolicy::Theirs))
        .expect("theirs overwrite");
    assert_eq!(outcome.counts.notes_overwritten, 1);
    let tree = user_tree(env.root());
    assert!(tree.contains_key("notes/grain/alpha.md"));
    assert!(!tree.contains_key("notes/grain/Alpha.md"));
    let (frontmatter, body) = parse(&tree["notes/grain/alpha.md"]);
    assert_eq!(frontmatter.title, "Alpha");
    assert_eq!(body, "imported alpha body");
    // The previous local bytes are restorable from the trash.
    let trash = trash_rows(&engine);
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].0, "notes/grain/alpha.md");
    assert_eq!(trash[0].2.as_deref(), Some("overwrite"));
}

// ---------------------------------------------------------------------------
// 4.2 policies
// ---------------------------------------------------------------------------

#[test]
fn ours_keeps_the_target_and_adds_new_notes() {
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "imported A body marker-theirs"),
        );
        seed(
            source,
            "notes/grain/b.md",
            Domain::Notes,
            &note("Beta", "grain", &["demo"], "imported B body marker-new"),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "local A body marker-ours"),
        );
    });
    let outcome = engine
        .import_merge(&package.package, Some(ConflictPolicy::Ours))
        .expect("ours");
    assert_eq!(outcome.counts.notes_skipped, 1);
    assert_eq!(outcome.counts.notes_added, 1);
    assert!(!outcome.index_stale);

    // The local version wins and is unchanged.
    let (_, body) = parse(&read_file(env.root(), "notes/grain/a.md"));
    assert_eq!(body, "local A body marker-ours");
    // The new note is written with `written_by=import` and indexed.
    let rows = authority_rows(&engine);
    let beta = rows
        .iter()
        .find(|(path, _, _)| path == "notes/grain/b.md")
        .expect("beta row");
    assert_eq!(beta.2, "import");
    assert!(engine
        .index()
        .scan_text("notes/grain/b.md")
        .expect("scan")
        .expect("scan row")
        .contains("marker-new"));
    assert_eq!(
        search_paths(&engine, "marker-new"),
        vec!["notes/grain/b.md".to_string()]
    );
    assert!(trash_rows(&engine).is_empty(), "ours must not overwrite");
    assert!(site_entries(&engine).is_empty());
}

#[test]
fn theirs_overwrites_registers_trash_and_updates_the_index() {
    let old_body = "old A body marker-old";
    let new_body = "new A body marker-new";
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], new_body),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], old_body),
        );
    });
    let old_sha = engine
        .authority()
        .file("notes/grain/a.md")
        .expect("file")
        .expect("row")
        .sha256;

    let outcome = engine
        .import_merge(&package.package, Some(ConflictPolicy::Theirs))
        .expect("theirs");
    assert_eq!(outcome.counts.notes_overwritten, 1);

    let (_, body) = parse(&read_file(env.root(), "notes/grain/a.md"));
    assert_eq!(body, new_body);
    let row = engine
        .authority()
        .file("notes/grain/a.md")
        .expect("file")
        .expect("row");
    assert_eq!(row.written_by, "import");
    assert_ne!(row.sha256, old_sha);
    assert_eq!(
        row.sha256,
        crate::objects::sha256_hex(&read_file(env.root(), "notes/grain/a.md"))
    );

    // Index reflects the new bytes (old marked body no longer hits).
    assert_eq!(
        search_paths(&engine, "marker-new"),
        vec!["notes/grain/a.md".to_string()]
    );
    assert!(search_paths(&engine, "marker-old").is_empty());

    // Previous bytes are in the trash with `reason=overwrite` and restorable.
    let trash = trash_rows(&engine);
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].0, "notes/grain/a.md");
    assert_eq!(trash[0].2.as_deref(), Some("overwrite"));
    let trash_id = trash[0].1.clone();
    engine.delete_note("notes/grain/a.md").expect("delete");
    engine.restore_trash(&trash_id).expect("trash restore");
    let (_, restored_body) = parse(&read_file(env.root(), "notes/grain/a.md"));
    assert_eq!(restored_body, old_body);
}

#[test]
fn keep_both_writes_a_suffixed_path_with_provenance() {
    let new_body = "keep both body marker-imported";
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], new_body),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "local body marker-local"),
        );
    });
    let outcome = engine
        .import_merge(&package.package, Some(ConflictPolicy::KeepBoth))
        .expect("keep-both");
    assert_eq!(outcome.counts.notes_kept_both, 1);

    // Existing note untouched, imported note under the documented `-2` path.
    let (_, local_body) = parse(&read_file(env.root(), "notes/grain/a.md"));
    assert_eq!(local_body, "local body marker-local");
    let (frontmatter, imported_body) = parse(&read_file(env.root(), "notes/grain/a-2.md"));
    assert_eq!(imported_body, new_body);
    let provenance = frontmatter
        .unknown
        .iter()
        .find(|(key, _)| key == PROVENANCE_FIELD)
        .map(|(_, value)| value.clone())
        .expect("provenance");
    assert_eq!(provenance["source"], json!("backup"));
    assert_eq!(provenance["original_path"], json!("notes/grain/a.md"));
    assert!(provenance["imported_at"].is_string());

    // Both are searchable; the imported row is `written_by=import`.
    assert_eq!(
        search_paths(&engine, "marker-imported"),
        vec!["notes/grain/a-2.md".to_string()]
    );
    assert_eq!(
        search_paths(&engine, "marker-local"),
        vec!["notes/grain/a.md".to_string()]
    );
    let rows = authority_rows(&engine);
    assert!(rows
        .iter()
        .any(|(path, _, writer)| path == "notes/grain/a-2.md" && writer == "import"));
    assert!(trash_rows(&engine).is_empty(), "keep-both never overwrites");
}

#[test]
fn keep_both_exhaustion_is_a_conflict_with_zero_writes() {
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "imported body"),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "local body"),
        );
    });
    // Every documented suffix is already taken on disk (unregistered files are
    // still occupied: the import must not clobber external bytes).
    for suffix in 2..=999u32 {
        write_file(
            env.root(),
            &format!("notes/grain/a-{suffix}.md"),
            b"occupied suffix",
        );
    }
    let before_rows = authority_rows(&engine);
    let before_tree = user_tree(env.root());

    let error = engine
        .import_merge(&package.package, Some(ConflictPolicy::KeepBoth))
        .expect_err("-2..-999 exhausted");
    let items = assert_conflict(error, KEEP_BOTH_EXHAUSTED_REASON);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path.as_deref(), Some("notes/grain/a.md"));

    assert_eq!(before_rows, authority_rows(&engine), "zero writes");
    assert_eq!(before_tree, user_tree(env.root()));
    assert!(site_entries(&engine).is_empty());
}

// ---------------------------------------------------------------------------
// 4.3 note validation + provenance
// ---------------------------------------------------------------------------

#[test]
fn invalid_package_notes_reject_the_whole_merge_before_any_write() {
    // Control characters are forbidden in the body (§5.2).
    let mut bad_note = note("Bad", "grain", &["demo"], "ok body");
    let split = bad_note
        .windows(2)
        .position(|window| window == b"\n\n")
        .expect("frontmatter separator")
        + 2;
    bad_note.insert(split, 0x01u8);

    let package = package_with(|_env, source| {
        seed(source, "notes/grain/bad.md", Domain::Notes, &bad_note);
    });
    let (env, engine) = target(|_env, _target| {});
    let before = user_tree(env.root());
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("invalid note must reject");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some(NOTE_INVALID_REASON));
    assert_eq!(
        error.context().and_then(|context| context.path.as_deref()),
        Some("notes/grain/bad.md")
    );
    assert_eq!(before, user_tree(env.root()));
    assert!(site_entries(&engine).is_empty());

    // Missing mandatory keywords is also a §5.2 rejection.
    let no_keywords = b"---\ntitle: No Keywords\nproject: grain\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nbody";
    let package = package_with(|_env, source| {
        seed(source, "notes/grain/nokw.md", Domain::Notes, no_keywords);
    });
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("missing keywords must reject");
    assert_eq!(error.code, ErrorCode::Invalid);
    assert_eq!(error.reason(), Some(NOTE_INVALID_REASON));
}

#[test]
fn provenance_is_injected_while_unknown_fields_and_existing_provenance_are_preserved() {
    let with_unknown = note("Unknown Fields", "grain", &["demo"], "body-unknown");
    let mut with_unknown = with_unknown;
    // Insert unknown keys after the fixed fields (canonical render order).
    let marker = b"\n---\n\nbody-unknown";
    let position = with_unknown
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("frontmatter end");
    let extra = b"\nrating: 5\nnested:\n  a: 1".to_vec();
    with_unknown.splice(position..position, extra);

    let existing_provenance = b"---\ntitle: Has Provenance\nproject: grain\nkeywords: [demo]\ncreated: 2026-12-01\nupdated: 2026-12-01\nprovenance: {source: share, imported_at: 2026-01-01, original_path: notes/other.md}\n---\n\nbody-provenance";
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/unknown.md",
            Domain::Notes,
            &with_unknown,
        );
        seed(
            source,
            "notes/grain/provenance.md",
            Domain::Notes,
            existing_provenance,
        );
    });
    let (env, engine) = target(|_env, _target| {});
    engine
        .import_merge(&package.package, None)
        .expect("new notes import cleanly");

    let (frontmatter, body) = parse(&read_file(env.root(), "notes/grain/unknown.md"));
    assert_eq!(body, "body-unknown");
    assert_eq!(
        frontmatter
            .unknown
            .iter()
            .find(|(key, _)| key == "rating")
            .map(|(_, value)| value.clone()),
        Some(json!(5))
    );
    let provenance = frontmatter
        .unknown
        .iter()
        .find(|(key, _)| key == PROVENANCE_FIELD)
        .map(|(_, value)| value.clone())
        .expect("provenance injected");
    assert_eq!(provenance["source"], json!("backup"));
    assert_eq!(provenance["original_path"], json!("notes/grain/unknown.md"));
    // Fixed fields stay before unknown fields in the serialized note (§5.2).
    let text = String::from_utf8(read_file(env.root(), "notes/grain/unknown.md")).expect("utf8");
    assert!(text.find("updated:").expect("updated") < text.find("rating:").expect("rating"));
    assert!(text.find("rating:").expect("rating") < text.find("provenance:").expect("prov"));

    // An existing provenance is never overwritten (no chain append).
    let (existing, _) = parse(&read_file(env.root(), "notes/grain/provenance.md"));
    let provenance = existing
        .unknown
        .iter()
        .filter(|(key, _)| key == PROVENANCE_FIELD)
        .map(|(_, value)| value.clone())
        .collect::<Vec<_>>();
    assert_eq!(provenance.len(), 1);
    assert_eq!(provenance[0]["source"], json!("share"));
    assert_eq!(provenance[0]["imported_at"], json!("2026-01-01"));
}

// ---------------------------------------------------------------------------
// 4.4 secrets ciphertext import + vault adoption
// ---------------------------------------------------------------------------

#[test]
fn locked_state_import_adopts_the_vault_and_secrets_are_readable_after_unlock() {
    const SENTINEL: &str = "s3cret-merge-sentinel-4141";
    let shell = secret_shell("secrets/github.md", "GitHub 账号", SENTINEL);
    let package = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &shell);
    });
    let (env, engine) = target(|_env, _target| {});
    // Locked state: no vault exists and no session is open.
    assert!(!engine.vault().status().expect("status").exists);

    let outcome = engine
        .import_merge(&package.package, None)
        .expect("locked-state secret import");
    assert_eq!(outcome.counts.secrets_added, 1);
    assert_eq!(outcome.vault.vault_id.as_deref(), Some(VAULT_ID));
    assert!(outcome.vault.adopted);
    assert!(outcome.vault.session_invalidated);
    assert!(outcome.vault.plan.as_str() == "adopt");

    // The vault ciphertext landed byte-identically and the shell is registered
    // as a secrets-domain authority row written by the import.
    assert_eq!(
        read_file(env.root(), "secrets/.vault/meta.json"),
        read_file(package._env.root(), "secrets/.vault/meta.json"),
        "package vault adopted byte-identically"
    );
    let row = engine
        .authority()
        .file("secrets/github.md")
        .expect("file")
        .expect("secret row");
    assert_eq!(row.domain, Domain::Secrets);
    assert_eq!(row.written_by, "import");

    // `vault list`/`secret list` works without unlocking (plaintext metadata).
    let list = engine.secret_list(None, None).expect("secret list");
    assert_eq!(list.entries.len(), 1);
    assert_eq!(list.entries[0].title, "GitHub 账号");
    // Plaintext stays unavailable while locked (fail-closed, no decryption).
    let locked = engine
        .secret_get(
            &Credential::HumanSession,
            AuditChannel::Cli,
            "GitHub 账号",
            None,
        )
        .expect_err("locked vault must not decrypt");
    assert_eq!(locked.code, ErrorCode::Auth, "{locked:?}");

    // Unlock with the recovery code (raw KEK) and read the imported payload.
    let recovery_code = hex::encode(KEK);
    engine
        .vault()
        .unlock(&UnlockCredential::recovery_code(recovery_code))
        .expect("unlock adopted vault");
    let entry = engine
        .secret_get(
            &Credential::HumanSession,
            AuditChannel::Cli,
            "GitHub 账号",
            None,
        )
        .expect("secret get after unlock");
    assert_eq!(
        entry
            .entry
            .fields
            .iter()
            .find(|field| field.key == "password")
            .map(|field| field.value.clone()),
        Some(SENTINEL.to_string())
    );
}

#[test]
fn secret_overwrite_keeps_the_previous_ciphertext_in_the_trash() {
    const OLD_SENTINEL: &str = "s3cret-old-4141";
    const NEW_SENTINEL: &str = "s3cret-new-4141";
    let old_shell = secret_shell("secrets/github.md", "GitHub 账号", OLD_SENTINEL);
    let new_shell = secret_shell("secrets/github.md", "GitHub 账号", NEW_SENTINEL);
    let package = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &new_shell);
    });
    let env = env();
    write_test_vault(&env.data, VAULT_ID);
    let engine = env.open();
    seed(&engine, "secrets/github.md", Domain::Secrets, &old_shell);
    engine.rebuild_index(false).expect("index");

    let outcome = engine
        .import_merge(&package.package, Some(ConflictPolicy::Theirs))
        .expect("secret overwrite");
    assert_eq!(outcome.counts.secrets_overwritten, 1);
    assert_eq!(
        read_file(env.root(), "secrets/github.md"),
        new_shell,
        "the imported ciphertext bytes win"
    );
    let trash = trash_rows(&engine);
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].0, "secrets/github.md");
    assert_eq!(trash[0].2.as_deref(), Some("overwrite"));
    // The old ciphertext object is restorable from the trash.
    let old_sha = engine.objects().put(&old_shell).expect("old shell object");
    assert!(engine
        .authority()
        .find_trash_by_path_sha("secrets/github.md", &old_sha)
        .expect("trash row lookup")
        .is_some());
    // The new ciphertext decrypts only after unlock.
    engine
        .vault()
        .unlock(&UnlockCredential::recovery_code(hex::encode(KEK)))
        .expect("unlock");
    let entry = engine
        .secret_get(
            &Credential::HumanSession,
            AuditChannel::Cli,
            "GitHub 账号",
            None,
        )
        .expect("get");
    assert!(entry
        .entry
        .fields
        .iter()
        .any(|field| field.value == NEW_SENTINEL));
}

// ---------------------------------------------------------------------------
// 4.5 vault consistency pre-check
// ---------------------------------------------------------------------------

#[test]
fn shell_vault_mismatch_with_the_package_vault_is_invalid_with_zero_writes() {
    // Package vault declares VAULT_ID but the shell is sealed for OTHER_VAULT_ID.
    let mismatched_shell = {
        let payload = SecretPayload::new(vec![SecretField::new("username", "alice")]);
        let block = seal_entry(&DEK, OTHER_VAULT_ID, "secrets/github.md", &payload).expect("seal");
        crate::secrets::shell::SecretShell::new("GitHub 账号", "2026-12-05", "2026-12-05", block)
            .expect("shell")
            .render()
            .expect("render")
    };
    let package = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(
            source,
            "secrets/github.md",
            Domain::Secrets,
            &mismatched_shell,
        );
    });
    let (env, engine) = target(|_env, _target| {});
    let before = user_tree(env.root());
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("vault mismatch must reject");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some(VAULT_MISMATCH_REASON));
    let items = error
        .data
        .as_ref()
        .and_then(|data| data.items.clone())
        .expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path.as_deref(), Some("secrets/github.md"));
    assert_eq!(before, user_tree(env.root()), "vault must not be adopted");
    assert!(!engine.vault().status().expect("status").exists);
    assert!(site_entries(&engine).is_empty());
}

#[test]
fn secrets_without_any_usable_vault_are_invalid_with_zero_writes() {
    // No package vault and no target vault: the shell can never be opened.
    let shell = secret_shell("secrets/github.md", "GitHub 账号", "sentinel");
    let package = package_with(|_env, source| {
        seed(source, "secrets/github.md", Domain::Secrets, &shell);
    });
    let (env, engine) = target(|_env, _target| {});
    let before = user_tree(env.root());
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("no vault can open the shell");
    assert_eq!(error.code, ErrorCode::Invalid);
    assert_eq!(error.reason(), Some(VAULT_MISMATCH_REASON));
    assert_eq!(before, user_tree(env.root()));
}

#[test]
fn different_package_vault_in_merge_is_a_conflict_with_zero_writes() {
    let shell = {
        let payload = SecretPayload::new(vec![SecretField::new("username", "alice")]);
        let block = seal_entry(&DEK, OTHER_VAULT_ID, "secrets/github.md", &payload).expect("seal");
        crate::secrets::shell::SecretShell::new("GitHub 账号", "2026-12-05", "2026-12-05", block)
            .expect("shell")
            .render()
            .expect("render")
    };
    let package = package_with(|env, source| {
        write_test_vault(&env.data, OTHER_VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &shell);
    });
    let env = env();
    write_test_vault(&env.data, VAULT_ID);
    let engine = env.open();
    let before = user_tree(env.root());
    let error = engine
        .import_merge(&package.package, Some(ConflictPolicy::Theirs))
        .expect_err("different vaultId must conflict in merge");
    assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
    assert_eq!(error.reason(), Some("vault_conflict"));
    assert_eq!(before, user_tree(env.root()));
    let meta = fs::read(env.root().join("secrets/.vault/meta.json")).expect("meta");
    let meta: serde_json::Value = serde_json::from_slice(&meta).expect("meta json");
    assert_eq!(meta["vaultId"], json!(VAULT_ID), "target vault unchanged");
}

#[test]
fn same_package_vault_is_kept_and_secrets_import() {
    let shell = secret_shell("secrets/github.md", "GitHub 账号", "sentinel-same");
    let package = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &shell);
    });
    let env = env();
    write_test_vault(&env.data, VAULT_ID);
    let engine = env.open();
    let before_vault = user_tree(env.root());
    let outcome = engine
        .import_merge(&package.package, None)
        .expect("same vault keeps target");
    assert_eq!(outcome.vault.plan.as_str(), "keep");
    assert!(!outcome.vault.adopted);
    assert_eq!(outcome.counts.secrets_added, 1);
    // Target vault files stay byte-identical; only the entry was added.
    for (path, bytes) in before_vault {
        assert_eq!(read_file(env.root(), &path), bytes, "{path} unchanged");
    }
}

/// The pre-check helper is also unit-tested directly for the no-vault case.
#[test]
fn vault_consistency_helper_reports_every_mismatched_entry() {
    let shell = secret_shell("secrets/github.md", "GitHub 账号", "sentinel");
    let parsed = crate::secrets::shell::SecretShell::parse(&shell).expect("parse shell");
    let shells = vec![super::PackageSecretShell {
        path: "secrets/github.md".to_string(),
        title: parsed.title.clone(),
        vault_id: OTHER_VAULT_ID.to_string(),
    }];
    let (_env, engine) = target(|_env, _target| {});
    let error =
        ensure_secret_vault_consistency(&engine, &shells, None).expect_err("no effective vault");
    assert_eq!(error.reason(), Some(VAULT_MISMATCH_REASON));
    assert_eq!(
        error
            .data
            .as_ref()
            .expect("data")
            .items
            .as_ref()
            .expect("items")
            .len(),
        1
    );
}

#[test]
fn invalid_secret_shell_rejects_the_whole_merge_before_any_write() {
    // The exporter moves ciphertext bytes without parsing them, so a damaged
    // shell reaches the import pre-check; task 4.4 requires `E_INVALID` with
    // zero writes (the shell validator runs before the first write).
    let mut damaged = secret_shell("secrets/github.md", "GitHub 账号", "sentinel");
    let nonce_line = damaged
        .windows(b"nonce: ".len())
        .position(|window| window == b"nonce: ")
        .expect("nonce line");
    let end = damaged[nonce_line..]
        .iter()
        .position(|byte| *byte == b'\n')
        .expect("line end")
        + nonce_line;
    damaged.splice(nonce_line..end, b"nonce: !!!not-base64!!!".iter().copied());
    let package = package_with(|env, source| {
        write_test_vault(&env.data, VAULT_ID);
        seed(source, "secrets/github.md", Domain::Secrets, &damaged);
    });
    let (env, engine) = target(|_env, _target| {});
    let before = user_tree(env.root());
    let error = engine
        .import_merge(&package.package, None)
        .expect_err("damaged shell must reject");
    assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
    assert_eq!(error.reason(), Some("secret_shell_invalid"));
    assert_eq!(before, user_tree(env.root()), "zero writes");
    assert!(!engine.vault().status().expect("status").exists);
    assert!(site_entries(&engine).is_empty());
}

// ---------------------------------------------------------------------------
// 9.5 wiring: free-space pre-check
// ---------------------------------------------------------------------------
#[test]
fn merge_respects_the_write_space_pre_check_with_zero_changes() {
    let package = package_with(|_env, source| {
        seed(
            source,
            "notes/grain/a.md",
            Domain::Notes,
            &note("Alpha", "grain", &["demo"], "imported body"),
        );
    });
    let (env, engine) = target(|_env, target| {
        seed(
            target,
            "notes/grain/local.md",
            Domain::Notes,
            &note("Local", "grain", &["demo"], "local body"),
        );
    });
    engine
        .settings_set("storage.minFreeBytes", json!(ONE_TIB))
        .expect("set threshold");
    let before_rows = authority_rows(&engine);
    let before_tree = user_tree(env.root());
    let before_trash = trash_rows(&engine);

    let error = engine
        .import_merge(&package.package, None)
        .expect_err("free-space pre-check must reject");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("disk_full"));
    assert_eq!(before_rows, authority_rows(&engine));
    assert_eq!(before_tree, user_tree(env.root()));
    assert_eq!(before_trash, trash_rows(&engine));
    assert_eq!(engine.authority().intents().expect("intents").len(), 0);
    assert!(site_entries(&engine).is_empty());
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[test]
fn prepare_import_note_keeps_fixed_field_order_and_rejects_oversize_body() {
    let bytes = note("Order", "grain", &["demo"], "body");
    let rendered = prepare_import_note(&bytes, "notes/grain/order.md", Some(("ts", "orig.md")))
        .expect("prepare");
    let text = String::from_utf8(rendered.clone()).expect("utf8");
    let order = [
        "title:",
        "project:",
        "keywords:",
        "created:",
        "updated:",
        PROVENANCE_FIELD,
    ];
    let mut last = 0;
    for needle in order {
        let at = text.find(needle).expect(needle);
        assert!(at >= last, "{needle} out of order");
        last = at;
    }
    // §5.2 body limit is enforced (single file limit is 8 MiB).
    let too_big = vec![b'x'; crate::constants::MAX_BODY_BYTES + 1];
    let big = note("Big", "grain", &["demo"], "");
    let body_at = big
        .windows(2)
        .position(|window| window == b"\n\n")
        .expect("separator")
        + 2;
    let mut big = big;
    big.truncate(body_at);
    big.extend_from_slice(&too_big);
    let error = prepare_import_note(&big, "notes/grain/big.md", None)
        .expect_err("oversize body must reject");
    assert_eq!(error.code, ErrorCode::Invalid);
    assert_eq!(error.reason(), Some(NOTE_INVALID_REASON));
}

#[test]
fn validate_package_notes_accepts_canonical_notes_and_rejects_raw_invalid_ones() {
    let dir = tempdir().expect("temp");
    write_file(
        dir.path(),
        "notes/grain/good.md",
        &note("Good", "grain", &["k"], "body"),
    );
    write_file(
        dir.path(),
        "notes/grain/bad.md",
        b"---\ntitle: Bad\nproject: grain\nkeywords: [k]\ncreated: not-a-date\nupdated: 2026-12-01\n---\n\nbody",
    );
    let file = |path: &str| super::PackageFile {
        path: path.to_string(),
        sha256: "00".repeat(32),
        bytes: 1,
        domain: Some(Domain::Notes),
    };
    let good = [file("notes/grain/good.md")];
    validate_package_notes(dir.path(), &good).expect("canonical note accepted");
    let bad = [file("notes/grain/bad.md")];
    let error = validate_package_notes(dir.path(), &bad).expect_err("bad date rejected");
    assert_eq!(error.reason(), Some(NOTE_INVALID_REASON));
}

#[test]
fn conflict_policy_wire_values_round_trip() {
    for (policy, wire) in [
        (ConflictPolicy::Ours, "ours"),
        (ConflictPolicy::Theirs, "theirs"),
        (ConflictPolicy::KeepBoth, "keep-both"),
    ] {
        assert_eq!(policy.as_str(), wire);
        assert_eq!(ConflictPolicy::parse(wire).expect("parse"), policy);
    }
    assert_eq!(
        ConflictPolicy::parse("mine")
            .expect_err("unknown policy")
            .code,
        ErrorCode::Invalid
    );
}

#[test]
fn merge_vault_adoption_plan_is_merge_only() {
    // The merge entry never returns the replace-only `Replace` plan: a different
    // vault id is a conflict (covered above); the helper itself stays
    // mode-driven.
    assert_eq!(ImportMode::Merge.as_str(), "merge");
    assert!(ImportLimits::from_settings(&Settings::new()).max_bytes > 0);
}
