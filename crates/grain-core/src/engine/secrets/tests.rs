//! Engine-level secrets tests (`p1-secrets-agent` tasks 3.1–3.8).
//!
//! Every test uses a temporary data directory, an in-memory test keyring and a
//! real (fast-KDF) vault; none touches user data, the OS credential store or
//! the real machine-level agent directory.

use super::*;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::authority::{intent_source, IntentRecord};
use crate::config::Settings;
use crate::error::ErrorCode;
use crate::layout::DataDir;
use crate::types::{HealthState, SearchQuery};
use crate::vault::UnlockCredential;
use tempfile::tempdir;

const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
const SENTINEL: &str = "s3cret-sentinel-value-7f3a";

/// Debug-build test hooks: in-memory keyring (no OS credential store) and a
/// temporary machine-level agent directory. Same hooks as the vault tests.
fn install_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let agent_dir =
            std::env::temp_dir().join(format!("grain-secrets-agent-{}", std::process::id()));
        std::fs::create_dir_all(&agent_dir).expect("agent test dir");
        std::env::set_var(crate::vault::keyring::KEYRING_TEST_ENV, "memory");
        std::env::set_var(crate::vault::agent::AGENT_DIR_ENV, &agent_dir);
    });
}

struct Harness {
    _dir: tempfile::TempDir,
    engine: Engine,
}

fn new_harness() -> Harness {
    install_env();
    let dir = tempdir().expect("tempdir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
    let engine = Engine::open_with_settings(data, Settings::new()).expect("open engine");
    engine.set_lifecycle(HealthState::Ready);
    engine.vault().init(PASSWORD, None).expect("vault init");
    engine
        .vault()
        .unlock(&UnlockCredential::password(PASSWORD))
        .expect("vault unlock");
    Harness { _dir: dir, engine }
}

fn human() -> Credential {
    Credential::HumanSession
}

fn fields(pairs: &[(&str, &str)]) -> Vec<SecretField> {
    pairs
        .iter()
        .map(|(key, value)| SecretField::new(*key, *value))
        .collect()
}

fn set(harness: &Harness, title: &str, pairs: &[(&str, &str)]) -> SecretSetOutcome {
    harness
        .engine
        .secret_set(&human(), title, fields(pairs))
        .expect("secret_set")
}

fn get(harness: &Harness, title: &str) -> SecretGetResult {
    harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, title, None)
        .expect("secret_get")
}

fn value_of(entry: &SecretEntry, key: &str) -> Option<String> {
    entry
        .fields
        .iter()
        .find(|field| field.key == key)
        .map(|field| field.value.clone())
}

fn path_for(title: &str) -> String {
    path_for_title(title).expect("entry path")
}

fn authoritative_bytes(harness: &Harness, path: &str) -> Vec<u8> {
    let record = harness
        .engine
        .authority
        .file(path)
        .expect("authority query")
        .expect("authority row");
    harness.engine.objects.get(&record.sha256).expect("object")
}

/// Replace the authoritative bytes of an entry (test-only; simulates a damaged
/// object or a future format version).
fn replace_authoritative(harness: &Harness, path: &str, bytes: &[u8]) {
    let old = harness
        .engine
        .authority
        .file(path)
        .expect("authority query")
        .expect("authority row");
    let sha256 = harness.engine.objects.put(bytes).expect("put object");
    harness
        .engine
        .authority
        .upsert_file(&FileRecord {
            path: path.to_string(),
            domain: Domain::Secrets,
            sha256,
            size: bytes.len() as u64,
            written_by: old.written_by,
            written_at: old.written_at,
        })
        .expect("upsert record");
}

fn audit_records(harness: &Harness) -> Vec<crate::audit::AuditRecord> {
    harness.engine.audit_tail(None).expect("audit tail").records
}

fn insert_intent(
    harness: &Harness,
    kind: &str,
    path: &str,
    state: &str,
    new_sha256: Option<&str>,
    old_sha256: Option<&str>,
) -> String {
    let timestamp = now_rfc3339();
    let intent = IntentRecord {
        id: new_id(),
        kind: kind.to_string(),
        source: intent_source::OBJECT.to_string(),
        path: path.to_string(),
        target_path: None,
        new_sha256: new_sha256.map(str::to_string),
        old_sha256: old_sha256.map(str::to_string),
        written_by: written_by::AI.to_string(),
        state: state.to_string(),
        reason: None,
        created_at: timestamp.clone(),
        updated_at: timestamp,
    };
    harness
        .engine
        .authority
        .insert_intent(&intent)
        .expect("insert intent");
    intent.id
}

fn list_dir_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                list_dir_files(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3.1 / 3.2 storage and listing
// ---------------------------------------------------------------------------

#[test]
fn set_writes_authority_object_and_file_without_touching_the_index() {
    let harness = new_harness();
    harness.engine.rebuild_index(false).expect("empty rebuild");
    let outcome = set(
        &harness,
        "GitHub",
        &[("username", "alice"), ("password", SENTINEL)],
    );
    assert_eq!(outcome.action, "created");
    assert_eq!(outcome.path, "secrets/GitHub.md");

    let record = harness
        .engine
        .authority
        .file(&outcome.path)
        .expect("authority query")
        .expect("files row");
    assert_eq!(record.domain, Domain::Secrets);
    let file_bytes =
        std::fs::read(harness.engine.data_dir().absolute(&outcome.path)).expect("entry file");
    assert_eq!(record.sha256, sha256_hex(&file_bytes));
    assert_eq!(record.size, file_bytes.len() as u64);
    assert!(harness.engine.objects.has(&record.sha256));
    let text = String::from_utf8(file_bytes).expect("utf8 shell");
    assert!(text.contains("title: GitHub"));
    // Only the ciphertext may carry field values (§5.3).
    assert!(!text.contains("alice"));
    assert!(!text.contains(SENTINEL));
    // Secrets never enter the search index or the scan sidecar (§5.6/D2).
    assert_eq!(harness.engine.index().doc_count(), 0);
    assert!(harness
        .engine
        .index()
        .scan_paths()
        .expect("scan paths")
        .is_empty());
    // No unfinished intents (the write path completed) and no read audit.
    assert!(harness
        .engine
        .authority
        .intents()
        .expect("intents")
        .is_empty());
    assert!(audit_records(&harness).is_empty());
}

#[test]
fn list_reads_authoritative_metadata_and_paginates_without_unlock_or_audit() {
    let harness = new_harness();
    for (title, user) in [("AWS", "a"), ("GitHub", "b"), ("GitLab", "c")] {
        set(&harness, title, &[("username", user)]);
    }
    let page = harness
        .engine
        .secret_list(Some(2), Some(1))
        .expect("secret_list");
    assert_eq!(page.total, 3);
    assert_eq!(page.limit, 2);
    assert_eq!(page.offset, 1);
    let paths: Vec<&str> = page
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, vec!["secrets/GitHub.md", "secrets/GitLab.md"]);
    assert_eq!(page.entries[0].title, "GitHub");
    assert_eq!(page.entries[0].created, today_utc());
    // No fields and no audit: listing is metadata only.
    let value = serde_json::to_value(&page).expect("json");
    assert!(value["entries"][0].get("fields").is_none());
    assert!(audit_records(&harness).is_empty());

    // Past-the-end page is an empty success; invalid limits are E_INVALID.
    let empty = harness
        .engine
        .secret_list(Some(10), Some(99))
        .expect("empty page");
    assert!(empty.entries.is_empty());
    assert_eq!(empty.total, 3);
    assert_eq!(
        harness.engine.secret_list(Some(0), None).unwrap_err().code,
        ErrorCode::Invalid
    );
    assert_eq!(
        harness
            .engine
            .secret_list(Some(1001), None)
            .unwrap_err()
            .code,
        ErrorCode::Invalid
    );

    // Locked (or even missing) vault does not block listing.
    harness.engine.vault().lock().expect("lock");
    assert_eq!(
        harness
            .engine
            .secret_list(None, None)
            .expect("locked list")
            .total,
        3
    );
}

#[test]
fn list_object_damage_is_fail_closed_and_never_silently_skipped() {
    let harness = new_harness();
    set(&harness, "GitHub", &[("username", "alice")]);
    let path = path_for("GitHub");
    let record = harness.engine.authority.file(&path).unwrap().unwrap();
    let object_path = harness
        .engine
        .objects
        .root()
        .join(&record.sha256[..2])
        .join(&record.sha256);
    std::fs::write(&object_path, b"corrupt-object").expect("corrupt object");
    let error = harness.engine.secret_list(None, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("object_integrity"));
    // The entry is not reported at all (no partial page).
    assert!(!error.message.contains("alice"));
}

// ---------------------------------------------------------------------------
// 3.3 secret_get
// ---------------------------------------------------------------------------

#[test]
fn get_returns_authoritative_content_ignoring_disk_edits_and_writes_audit() {
    let harness = new_harness();
    set(
        &harness,
        "GitHub",
        &[("username", "alice"), ("password", SENTINEL)],
    );
    let path = path_for("GitHub");
    // External edit of the working-tree file must never become the read source
    // (§5.5).
    let disk_path = harness.engine.data_dir().absolute(&path);
    std::fs::write(
        &disk_path,
        b"---\ntitle: GitHub\ncreated: 2026-01-01\n---\n",
    )
    .expect("external edit");

    let result = get(&harness, "GitHub");
    assert_eq!(result.entry.path, path);
    assert_eq!(result.entry.title, "GitHub");
    assert_eq!(
        value_of(&result.entry, "username").as_deref(),
        Some("alice")
    );
    assert_eq!(
        value_of(&result.entry, "password").as_deref(),
        Some(SENTINEL)
    );

    // Field selection keeps the payload order and only the asked field.
    let selected = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", Some("password"))
        .expect("field read");
    assert_eq!(selected.entry.fields.len(), 1);
    assert_eq!(selected.entry.fields[0].key, "password");

    // Both successful plaintext reads appended exactly one audit row each, with
    // channel/op/path and no field values (§5.7/D6).
    let records = audit_records(&harness);
    assert_eq!(records.len(), 2);
    for record in &records {
        assert_eq!(record.channel.to_wire(), "cli");
        assert_eq!(record.entry, path);
        assert_eq!(record.op, AuditOp::Read);
    }
    let audit_bytes = std::fs::read(harness.engine.data_dir().audit_path()).expect("audit file");
    let audit_text = String::from_utf8_lossy(&audit_bytes);
    assert!(!audit_text.contains(SENTINEL));
    assert!(!audit_text.contains("alice"));
}

#[test]
fn get_error_matrix() {
    let harness = new_harness();
    set(&harness, "GitHub", &[("password", SENTINEL)]);
    let path = path_for("GitHub");

    // Unknown title → E_NOT_FOUND without revealing other entries.
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "Missing", None)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert!(!error.message.contains(SENTINEL));

    // Invalid field key is parameter validation (E_INVALID), no audit.
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", Some("Bad Key"))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);

    // Object missing → E_IO/object_integrity, no fallback to disk bytes.
    let record = harness.engine.authority.file(&path).unwrap().unwrap();
    let object_path = harness
        .engine
        .objects
        .root()
        .join(&record.sha256[..2])
        .join(&record.sha256);
    std::fs::remove_file(&object_path).expect("remove object");
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("object_integrity"));
    assert!(!error.message.contains(SENTINEL));

    // Fresh harness: damage the ciphertext → E_IO/secret_integrity.
    let harness = new_harness();
    set(&harness, "GitHub", &[("password", SENTINEL)]);
    let path = path_for("GitHub");
    let bytes = authoritative_bytes(&harness, &path);
    let text = String::from_utf8(bytes).unwrap();
    let tag_line = text
        .lines()
        .find(|line| line.starts_with("tag: "))
        .expect("tag line")
        .to_string();
    let corrupted = text
        .replace(&tag_line, "tag: AAAAAAAAAAAAAAAAAAAAAA==")
        .into_bytes();
    replace_authoritative(&harness, &path, &corrupted);
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("secret_integrity"));
    assert!(!error.message.contains(SENTINEL));

    // Locked vault → E_AUTH, and an unknown title is NOT revealed (the
    // credential check runs before the title scan, design D11).
    harness.engine.vault().lock().expect("lock");
    for title in ["GitHub", "Missing"] {
        let error = harness
            .engine
            .secret_get(&human(), AuditChannel::Cli, title, None)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth, "{title}");
        assert!(!error.message.contains(SENTINEL));
    }
    // No plaintext read audit was written for any failure.
    assert!(audit_records(&harness).is_empty());
}

#[test]
fn get_future_block_version_is_unsupported() {
    let harness = new_harness();
    set(&harness, "GitHub", &[("password", SENTINEL)]);
    let path = path_for("GitHub");
    let bytes = authoritative_bytes(&harness, &path);
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("v: 1"));
    replace_authoritative(&harness, &path, text.replace("v: 1", "v: 2").as_bytes());
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(!error.message.contains(SENTINEL));
}

// ---------------------------------------------------------------------------
// 3.4 secret_set
// ---------------------------------------------------------------------------

#[test]
fn set_replaces_same_title_preserving_created_and_registers_old_trash() {
    let harness = new_harness();
    let created = set(&harness, "GitHub", &[("password", "v1")]);
    assert_eq!(created.action, "created");
    let path = created.path.clone();
    let first = get(&harness, "GitHub");
    let first_created = first.entry.created.clone();

    let replaced = set(&harness, "GitHub", &[("password", "v2")]);
    assert_eq!(replaced.action, "replaced");
    assert_eq!(
        replaced.path, path,
        "same title always maps to the same file"
    );
    let second = get(&harness, "GitHub");
    assert_eq!(value_of(&second.entry, "password").as_deref(), Some("v2"));
    assert_eq!(second.entry.created, first_created, "created is preserved");
    assert_eq!(harness.engine.authority.files().unwrap().len(), 1);

    // The previous authoritative version is recoverable from the trash.
    let (trash, total) = harness.engine.authority.list_trash(10, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(trash[0].reason.as_deref(), Some("overwrite"));
    assert_eq!(trash[0].domain, Domain::Secrets);
    assert_eq!(trash[0].path, path);
    // The object of the old version is retained by the trash row.
    assert!(harness.engine.objects.has(&trash[0].sha256));
}

#[test]
fn set_slug_collision_uses_deterministic_suffix_and_never_overwrites() {
    let harness = new_harness();
    let first = set(&harness, "GitHub", &[("password", "one")]);
    let second = set(&harness, "GitHub.", &[("password", "two")]);
    assert_eq!(first.path, "secrets/GitHub.md");
    assert_eq!(second.path, "secrets/GitHub-2.md");
    assert_eq!(second.action, "created");
    assert_eq!(get(&harness, "GitHub.").entry.path, "secrets/GitHub-2.md");
    assert_eq!(get(&harness, "GitHub").entry.path, "secrets/GitHub.md");
    assert_eq!(harness.engine.authority.file_count().unwrap(), 2);
}

#[test]
fn set_invalid_payload_is_rejected_before_any_write() {
    let harness = new_harness();
    harness.engine.rebuild_index(false).unwrap();
    for pairs in [
        Vec::new(),
        vec![("User", "x")],
        vec![("user", "x"), ("user", "y")],
    ] {
        let error = harness
            .engine
            .secret_set(&human(), "GitHub", fields(&pairs))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{pairs:?}");
    }
    // Oversized payload is E_INVALID and touches nothing.
    let big = "x".repeat(crate::constants::SECRET_MAX_FIELD_VALUE_BYTES + 1);
    let error = harness
        .engine
        .secret_set(&human(), "GitHub", fields(&[("password", &big)]))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);
    assert!(harness.engine.authority.files().unwrap().is_empty());
    assert!(harness.engine.authority.intents().unwrap().is_empty());
    assert!(!harness
        .engine
        .data_dir()
        .absolute("secrets/GitHub.md")
        .exists());
    assert_eq!(harness.engine.index().doc_count(), 0);

    // Locked vault: E_AUTH and zero side effects.
    harness.engine.vault().lock().unwrap();
    let error = harness
        .engine
        .secret_set(&human(), "GitHub", fields(&[("password", "x")]))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Auth);
    assert!(harness.engine.authority.files().unwrap().is_empty());
}

#[test]
fn set_crash_states_converge_idempotently_without_index_writes() {
    // prepared: the file was never written -> no side effects.
    {
        let harness = new_harness();
        harness.engine.rebuild_index(false).unwrap();
        let path = path_for("CrashPrepared");
        insert_intent(
            &harness,
            intent_kind::WRITE,
            &path,
            intent_state::PREPARED,
            Some(&"a".repeat(64)),
            None,
        );
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(harness.engine.authority.file(&path).unwrap().is_none());
        assert_eq!(harness.engine.index().doc_count(), 0);
    }
    // file_written: the shell was written but the authority commit is missing
    // -> startup forwards object + authority, with no index doc.
    {
        let harness = new_harness();
        harness.engine.rebuild_index(false).unwrap();
        let path = path_for("CrashWritten");
        let payload = SecretPayload::new(fields(&[("password", "v1")]));
        let block = harness
            .engine
            .vault()
            .seal_entry(&human(), &path, &payload)
            .expect("seal");
        let shell =
            SecretShell::new("CrashWritten", today_utc(), today_utc(), block).expect("shell");
        let bytes = shell.render().expect("render");
        let data_path = harness.engine.data_dir().absolute(&path);
        std::fs::create_dir_all(data_path.parent().unwrap()).unwrap();
        std::fs::write(&data_path, &bytes).expect("write shell");
        let sha256 = sha256_hex(&bytes);
        insert_intent(
            &harness,
            intent_kind::WRITE,
            &path,
            intent_state::FILE_WRITTEN,
            Some(&sha256),
            None,
        );
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        let record = harness.engine.authority.file(&path).unwrap().expect("row");
        assert_eq!(record.domain, Domain::Secrets);
        assert_eq!(record.sha256, sha256);
        // The converged entry is readable through the normal read path.
        get(&harness, "CrashWritten");
        assert_eq!(harness.engine.index().doc_count(), 0);
        assert!(harness.engine.index().scan_paths().unwrap().is_empty());
        // A second recovery run is a no-op (idempotent, no duplicate entry).
        crate::recovery::run(&harness.engine).expect("second recovery");
        assert_eq!(harness.engine.authority.file_count().unwrap(), 1);
    }
    // authority_committed: only the intent cleanup is pending.
    {
        let harness = new_harness();
        harness.engine.rebuild_index(false).unwrap();
        let outcome = set(&harness, "CrashCommitted", &[("password", "v1")]);
        let record = harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .unwrap();
        insert_intent(
            &harness,
            intent_kind::WRITE,
            &outcome.path,
            intent_state::AUTHORITY_COMMITTED,
            Some(&record.sha256),
            None,
        );
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        get(&harness, "CrashCommitted");
        assert_eq!(harness.engine.index().doc_count(), 0);
    }
}

// ---------------------------------------------------------------------------
// 3.5 secret_delete
// ---------------------------------------------------------------------------

#[test]
fn delete_requires_decryption_and_restore_round_trips() {
    let harness = new_harness();
    let created = set(&harness, "GitHub", &[("password", "v1")]);
    let path = created.path.clone();

    // Locked vault: E_AUTH and the entry is unchanged.
    harness.engine.vault().lock().unwrap();
    let error = harness
        .engine
        .secret_delete(&human(), "GitHub")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Auth);
    assert!(harness.engine.authority.file(&path).unwrap().is_some());
    harness
        .engine
        .vault()
        .unlock(&UnlockCredential::password(PASSWORD))
        .unwrap();

    let deleted = harness
        .engine
        .secret_delete(&human(), "GitHub")
        .expect("delete");
    assert_eq!(deleted.action, "deleted");
    assert_eq!(deleted.path, path);
    assert!(harness.engine.authority.file(&path).unwrap().is_none());
    assert!(!harness.engine.data_dir().absolute(&path).exists());
    assert_eq!(
        harness
            .engine
            .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    // Delete does not write a read audit (§5.3/D6).
    assert!(audit_records(&harness).is_empty());
    // The trash row references the still-present authoritative object.
    let entry = harness
        .engine
        .authority
        .trash(&deleted.trash_id)
        .expect("trash query")
        .expect("trash row");
    assert_eq!(entry.domain, Domain::Secrets);
    assert!(harness.engine.objects.has(&entry.sha256));

    // Restore brings back the same encrypted entry without any index step.
    harness
        .engine
        .restore_trash(&deleted.trash_id)
        .expect("restore");
    let restored = get(&harness, "GitHub");
    assert_eq!(value_of(&restored.entry, "password").as_deref(), Some("v1"));
    assert!(harness
        .engine
        .authority
        .trash(&deleted.trash_id)
        .unwrap()
        .is_none());

    // Restore conflicts when the path is occupied.
    let second = set(&harness, "GitHub", &[("password", "v2")]);
    let deleted_again = harness.engine.secret_delete(&human(), "GitHub").unwrap();
    set(&harness, "GitHub", &[("password", "v3")]);
    let error = harness
        .engine
        .restore_trash(&deleted_again.trash_id)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(get(&harness, "GitHub").entry.path, second.path);
}

#[test]
fn delete_crash_states_converge() {
    // prepared: the files row + file exist -> recovery registers trash and
    // completes the delete.
    {
        let harness = new_harness();
        let outcome = set(&harness, "DelPrepared", &[("password", "v1")]);
        let record = harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .unwrap();
        insert_intent(
            &harness,
            intent_kind::DELETE,
            &outcome.path,
            intent_state::PREPARED,
            None,
            Some(&record.sha256),
        );
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .is_none());
        assert!(!harness.engine.data_dir().absolute(&outcome.path).exists());
        let (trash, total) = harness.engine.authority.list_trash(10, 0).unwrap();
        assert_eq!(total, 1);
        assert_eq!(trash[0].domain, Domain::Secrets);
    }
    // file_written: the file is gone, the files row is still present.
    {
        let harness = new_harness();
        let outcome = set(&harness, "DelWritten", &[("password", "v1")]);
        let record = harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .unwrap();
        std::fs::remove_file(harness.engine.data_dir().absolute(&outcome.path)).unwrap();
        insert_intent(
            &harness,
            intent_kind::DELETE,
            &outcome.path,
            intent_state::FILE_WRITTEN,
            None,
            Some(&record.sha256),
        );
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .is_none());
        assert_eq!(harness.engine.authority.list_trash(10, 0).unwrap().1, 1);
    }
    // authority_committed: the files row is already removed (trash-first
    // order); only the intent cleanup is pending.
    {
        let harness = new_harness();
        let outcome = set(&harness, "DelCommitted", &[("password", "v1")]);
        let record = harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .unwrap();
        let intent_id = insert_intent(
            &harness,
            intent_kind::DELETE,
            &outcome.path,
            intent_state::PREPARED,
            None,
            Some(&record.sha256),
        );
        let trash = TrashRecord {
            id: format!("trash-{intent_id}"),
            path: record.path.clone(),
            domain: Domain::Secrets,
            sha256: record.sha256.clone(),
            size: record.size,
            deleted_at: now_rfc3339(),
            written_by: Some(written_by::AI.to_string()),
            reason: Some(trash_reason::USER_DELETE.to_string()),
        };
        harness
            .engine
            .authority
            .trash_and_remove_file(&trash, &intent_id)
            .expect("complete delete");
        std::fs::remove_file(harness.engine.data_dir().absolute(&outcome.path)).unwrap();
        crate::recovery::run(&harness.engine).expect("recovery");
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .is_none());
        assert_eq!(harness.engine.authority.list_trash(10, 0).unwrap().1, 1);
    }
}

// ---------------------------------------------------------------------------
// 3.6 / 3.7 resolve + audit fail-closed
// ---------------------------------------------------------------------------

#[test]
fn resolve_partial_success_audits_each_resolved_ref() {
    let harness = new_harness();
    set(
        &harness,
        "GitHub",
        &[("username", "alice"), ("password", SENTINEL)],
    );
    set(&harness, "AWS", &[("token", "other")]);
    // Damage AWS's authoritative object: its existence must surface as
    // `secret_integrity`, not silently disappear.
    let aws_path = path_for("AWS");
    replace_authoritative(&harness, &aws_path, b"not a shell at all");

    let refs = vec![
        "GitHub#password".to_string(),
        "GitHub".to_string(),
        "Missing".to_string(),
        "GitHub#nofield".to_string(),
        "AWS".to_string(),
    ];
    let outcome = harness
        .engine
        .secret_resolve(&human(), AuditChannel::Cli, &refs)
        .expect("resolve");
    assert_eq!(outcome.resolved.len(), 2);
    assert_eq!(outcome.resolved[0].reference, "GitHub#password");
    assert_eq!(outcome.resolved[0].fields.len(), 1);
    assert_eq!(outcome.resolved[0].fields[0].value, SENTINEL);
    assert_eq!(outcome.resolved[1].reference, "GitHub");
    assert_eq!(outcome.resolved[1].fields.len(), 2);
    assert!(outcome
        .unresolved
        .iter()
        .any(|item| item.reference == "Missing" && item.reason == RESOLVE_REASON_NOT_FOUND));
    assert!(outcome.unresolved.iter().any(|item| {
        item.reference == "GitHub#nofield" && item.reason == RESOLVE_REASON_FIELD_NOT_FOUND
    }));
    assert!(outcome
        .unresolved
        .iter()
        .any(|item| item.reference == "AWS" && item.reason == RESOLVE_REASON_SECRET_INTEGRITY));
    // One row per resolved ref, in input order, written before returning.
    let records = audit_records(&harness);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].entry, path_for("GitHub"));
    assert_eq!(records[1].entry, path_for("GitHub"));
    assert_eq!(records[0].op, AuditOp::Resolve);
    for record in &records {
        assert_eq!(record.channel.to_wire(), "cli");
    }
    let audit_text = String::from_utf8_lossy(
        &std::fs::read(harness.engine.data_dir().audit_path()).expect("audit"),
    )
    .to_string();
    assert!(!audit_text.contains(SENTINEL));

    // Ref count/syntax errors are E_INVALID before any data access/audit.
    let mut too_many: Vec<String> = (0..51).map(|index| format!("title{index}")).collect();
    let error = harness
        .engine
        .secret_resolve(&human(), AuditChannel::Cli, &too_many)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);
    too_many.truncate(50);
    for bad in [
        vec![],
        vec!["".to_string()],
        vec!["#field".to_string()],
        vec!["title#".to_string()],
    ] {
        let error = harness
            .engine
            .secret_resolve(&human(), AuditChannel::Cli, &bad)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{bad:?}");
    }
    assert_eq!(
        audit_records(&harness).len(),
        2,
        "no audit for rejected calls"
    );
}

#[test]
fn audit_fail_closed_returns_no_plaintext_but_list_still_works() {
    install_env();
    let dir = tempdir().expect("tempdir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
    let engine = Engine::open_with_settings(data.clone(), Settings::new()).expect("engine");
    engine.vault().init(PASSWORD, None).unwrap();
    engine
        .vault()
        .unlock(&UnlockCredential::password(PASSWORD))
        .unwrap();
    engine
        .secret_set(&human(), "GitHub", fields(&[("password", SENTINEL)]))
        .expect("set");
    engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
        .expect("healthy read writes audit");
    drop(engine);

    // Damage the committed audit segment so appends fail closed.
    let mut audit = std::fs::OpenOptions::new()
        .append(true)
        .open(data.audit_path())
        .expect("audit file");
    audit.write_all(b"not a json line\n").expect("damage audit");
    drop(audit);

    let engine = Engine::open_with_settings(data.clone(), Settings::new()).expect("reopen");
    assert!(
        !engine.audit_status().healthy,
        "audit damage is fail-closed"
    );
    engine
        .vault()
        .unlock(&UnlockCredential::password(PASSWORD))
        .unwrap();

    let error = engine
        .secret_get(&human(), AuditChannel::Cli, "GitHub", None)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(!error.message.contains(SENTINEL));
    // resolve is fail-closed as a whole: no plaintext, no partial response.
    let refs = vec!["GitHub".to_string()];
    let error = engine
        .secret_resolve(&human(), AuditChannel::Cli, &refs)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(!error.message.contains(SENTINEL));
    // Metadata listing returns no plaintext, so it stays available.
    let page = engine.secret_list(None, None).expect("list unaffected");
    assert_eq!(page.total, 1);
    assert!(!serde_json::to_string(&page).unwrap().contains(SENTINEL));
}

// ---------------------------------------------------------------------------
// 3.8 plaintext isolation
// ---------------------------------------------------------------------------

#[test]
fn plaintext_isolation_across_disk_logs_audit_index_and_responses() {
    let harness = new_harness();
    harness.engine.rebuild_index(false).unwrap();
    set(
        &harness,
        "GitHub",
        &[("username", "alice"), ("password", SENTINEL)],
    );
    get(&harness, "GitHub");

    // No data-directory file may contain the sentinel: entry files hold
    // ciphertext, audit rows hold only the relative path, and secrets are not
    // indexed (§5.6/§8.7).
    let mut files = Vec::new();
    list_dir_files(harness.engine.data_dir().root(), &mut files);
    assert!(!files.is_empty());
    let mut readable = 0usize;
    for path in &files {
        // Open SQLite files (authority/meta WAL) are locked by the running
        // engine and cannot be read from outside; they only ever contain note
        // rows, and the authoritative entry itself is the ciphertext file below.
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        readable += 1;
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SENTINEL),
            "sentinel leaked into {}",
            path.display()
        );
    }
    assert!(readable > 0);
    // The entry file and the audit segment are readable and ciphertext/path-only.
    for path in [
        harness.engine.data_dir().absolute(&path_for("GitHub")),
        harness.engine.data_dir().audit_path(),
    ] {
        let bytes = std::fs::read(&path).expect("read text data file");
        assert!(!String::from_utf8_lossy(&bytes).contains(SENTINEL));
    }

    // Search never sees secrets: zero hit for the sentinel.
    let query = SearchQuery {
        query: SENTINEL.to_string(),
        project: None,
        tags: Vec::new(),
        limit: None,
    };
    match harness.engine.search_notes(&query) {
        Ok(result) => assert!(result.hits.is_empty()),
        Err(error) => {
            assert_eq!(error.code, ErrorCode::NotFound);
            assert!(!error.to_json().to_string().contains(SENTINEL));
        }
    }
    // List/error responses carry no field value and no absolute path.
    let page = harness.engine.secret_list(None, None).expect("list");
    let page_text = serde_json::to_string(&page).unwrap();
    assert!(!page_text.contains(SENTINEL));
    assert!(!page_text.contains("alice"));
    let error = harness
        .engine
        .secret_get(&human(), AuditChannel::Cli, "Nope", None)
        .unwrap_err();
    assert!(!error.to_json().to_string().contains(SENTINEL));
    let root = harness.engine.data_dir().root().display().to_string();
    assert!(!error.message.contains(&root));
}

// ---------------------------------------------------------------------------
// p2-disk-quota 5.1: `secret set` respects the free-space pre-check
// ---------------------------------------------------------------------------

/// A low threshold (1 TiB, the documented maximum) rejects `secret_set` with
/// `E_IO context.reason=disk_full` before any intent/file/object/authority row;
/// `storage.minFreeBytes=0` disables the check and the same write succeeds.
#[test]
fn secret_set_respects_the_write_space_precheck() {
    let harness = new_harness();
    let settings_path = harness.engine.data_dir().settings_path();
    let mut settings = Settings::load(&settings_path).unwrap_or_else(|_| Settings::new());
    settings
        .set(
            "storage.minFreeBytes",
            serde_json::json!(1024u64 * 1024 * 1024 * 1024),
        )
        .unwrap();
    settings.save(&settings_path).unwrap();

    let error = harness
        .engine
        .secret_set(&human(), "GitHub", fields(&[("token", SENTINEL)]))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("disk_full"));
    assert!(!error.message.contains(SENTINEL));
    assert!(harness.engine.authority.files().unwrap().is_empty());
    assert!(harness.engine.authority.intents().unwrap().is_empty());
    assert!(!harness
        .engine
        .data_dir()
        .absolute(&path_for("GitHub"))
        .exists());
    assert_eq!(harness.engine.secret_list(None, None).unwrap().total, 0);
    let objects = harness.engine.objects().root().to_path_buf();
    assert!(
        !objects.exists() || std::fs::read_dir(&objects).unwrap().next().is_none(),
        "rejected secret write must not create an object"
    );
    // Machine-readable evidence line for the preflight collector.
    println!(
        "DISK_QUOTA_EVIDENCE secret code={} reason={} files={} intents={} secretFileExists={} objects={}",
        error.code.as_str(),
        error.reason().unwrap_or("<none>"),
        harness.engine.authority.files().unwrap().len(),
        harness.engine.authority.intents().unwrap().len(),
        harness
            .engine
            .data_dir()
            .absolute(&path_for("GitHub"))
            .exists(),
        std::fs::read_dir(&objects).map(|entries| entries.count()).unwrap_or(0),
    );

    // Zero disables the pre-check and the same write succeeds.
    let mut settings = Settings::load(&settings_path).unwrap();
    settings
        .set("storage.minFreeBytes", serde_json::json!(0))
        .unwrap();
    settings.save(&settings_path).unwrap();
    let outcome = harness
        .engine
        .secret_set(&human(), "GitHub", fields(&[("token", SENTINEL)]))
        .unwrap();
    assert_eq!(outcome.path, path_for("GitHub"));
}
