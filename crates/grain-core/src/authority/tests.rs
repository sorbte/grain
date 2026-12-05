//! Unit tests for the authority database (`§5.4`).

use super::*;
use crate::error::ErrorCode;
use tempfile::tempdir;

fn open_authority() -> (tempfile::TempDir, DataDir, Authority) {
    let dir = tempdir().unwrap();
    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    data.ensure_runtime().unwrap();
    let authority = Authority::open(&data).unwrap();
    (dir, data, authority)
}

fn file(path: &str, sha256: &str) -> FileRecord {
    FileRecord {
        path: path.to_string(),
        domain: Domain::Notes,
        sha256: sha256.to_string(),
        size: 42,
        written_by: written_by::AI.to_string(),
        written_at: "2026-12-05T00:00:00.000Z".to_string(),
    }
}

fn intent(id: &str, path: &str, created_at: &str) -> IntentRecord {
    IntentRecord {
        id: id.to_string(),
        kind: intent_kind::WRITE.to_string(),
        source: intent_source::OBJECT.to_string(),
        path: path.to_string(),
        target_path: None,
        new_sha256: Some("a".repeat(64)),
        old_sha256: None,
        written_by: written_by::AI.to_string(),
        state: intent_state::PREPARED.to_string(),
        reason: None,
        created_at: created_at.to_string(),
        updated_at: created_at.to_string(),
    }
}

fn trash(id: &str, path: &str, sha256: &str, deleted_at: &str) -> TrashRecord {
    TrashRecord {
        id: id.to_string(),
        path: path.to_string(),
        domain: Domain::Notes,
        sha256: sha256.to_string(),
        size: 12,
        deleted_at: deleted_at.to_string(),
        written_by: Some(written_by::AI.to_string()),
        reason: Some(trash_reason::USER_DELETE.to_string()),
    }
}

#[test]
fn note_paths_returns_notes_domain_only_in_path_order() {
    let (_dir, _data, authority) = open_authority();
    authority
        .upsert_file(&file("notes/grain/b.md", "b"))
        .unwrap();
    authority
        .upsert_file(&file("notes/grain/a.md", "a"))
        .unwrap();
    let mut secret = file("secrets/vault.md", "c");
    secret.domain = Domain::Secrets;
    authority.upsert_file(&secret).unwrap();

    assert_eq!(
        authority.note_paths().unwrap(),
        vec![
            "notes/grain/a.md".to_string(),
            "notes/grain/b.md".to_string()
        ],
        "note_paths is the notes-domain path list used by the startup repair check"
    );
}

#[test]
fn schema_is_initialized_and_reopens_cleanly() {
    let (dir, data, authority) = open_authority();
    assert_eq!(authority.file_count().unwrap(), 0);
    assert_eq!(
        authority.meta("schema_version").unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(
        authority.meta("format_version").unwrap().as_deref(),
        Some("1")
    );
    authority.integrity_check().unwrap();

    // Reopen the same data directory.
    drop(authority);
    let reopened = Authority::open(&data).unwrap();
    assert_eq!(reopened.file_count().unwrap(), 0);
    reopened.integrity_check().unwrap();

    // WAL / page_size / synchronous are persisted on the database.
    let raw = Connection::open(reopened.db_path()).unwrap();
    let journal: String = raw
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal.to_lowercase(), "wal");
    let page_size: i64 = raw
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    assert_eq!(page_size, 4096);
    // `synchronous` / `busy_timeout` / `foreign_keys` are per-connection and are
    // applied by `open_write_connection`/`open_read_connection`.
    drop(raw);
    drop(dir);
}

#[test]
fn incompatible_schema_version_is_refused() {
    let (dir, data, authority) = open_authority();
    authority.set_meta("schema_version", "2").unwrap();
    drop(authority);
    let error = Authority::open(&data).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    drop(data);
    drop(dir);
}

#[test]
fn files_crud_and_ordered_scan() {
    let (_dir, _data, authority) = open_authority();
    authority
        .upsert_file(&file("notes/grain/b.md", &"b".repeat(64)))
        .unwrap();
    authority
        .upsert_file(&file("notes/grain/a.md", &"a".repeat(64)))
        .unwrap();
    assert_eq!(authority.file_count().unwrap(), 2);
    let paths: Vec<String> = authority
        .files()
        .unwrap()
        .into_iter()
        .map(|record| record.path)
        .collect();
    assert_eq!(paths, vec!["notes/grain/a.md", "notes/grain/b.md"]);

    let record = authority.file("notes/grain/a.md").unwrap().unwrap();
    assert_eq!(record.sha256, "a".repeat(64));
    assert!(authority.file("notes/grain/missing.md").unwrap().is_none());

    // Upsert replaces in place.
    let mut updated = file("notes/grain/a.md", &"c".repeat(64));
    updated.size = 7;
    authority.upsert_file(&updated).unwrap();
    assert_eq!(
        authority.file("notes/grain/a.md").unwrap().unwrap().sha256,
        "c".repeat(64)
    );

    authority.delete_file("notes/grain/a.md").unwrap();
    authority.delete_file("notes/grain/a.md").unwrap(); // idempotent
    assert_eq!(authority.file_count().unwrap(), 1);
}

#[test]
fn files_under_filters_and_escapes_like_wildcards() {
    let (_dir, _data, authority) = open_authority();
    for path in [
        "notes/grain/a.md",
        "notes/grain/sub/b.md",
        "notes/grain_x/c.md",
        "notes/other/d.md",
    ] {
        authority.upsert_file(&file(path, &"d".repeat(64))).unwrap();
    }
    let under = authority.files_under("notes/grain/").unwrap();
    assert_eq!(under.len(), 2);
    assert!(under
        .iter()
        .all(|record| record.path.starts_with("notes/grain/")));

    // `_` is a LIKE wildcard and must be escaped by the implementation.
    let under = authority.files_under("notes/grain_x/").unwrap();
    assert_eq!(under.len(), 1);
    assert_eq!(under[0].path, "notes/grain_x/c.md");
}

#[test]
fn intents_are_ordered_and_state_updates_are_visible() {
    let (_dir, _data, authority) = open_authority();
    authority
        .insert_intent(&intent("id-b", "notes/p/b.md", "2026-12-05T00:00:01.000Z"))
        .unwrap();
    authority
        .insert_intent(&intent("id-a", "notes/p/a.md", "2026-12-05T00:00:00.000Z"))
        .unwrap();
    let intents = authority.intents().unwrap();
    assert_eq!(
        intents
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        vec!["id-a", "id-b"]
    );
    assert_eq!(intents[0].state, intent_state::PREPARED);

    authority
        .update_intent_state("id-a", intent_state::FILE_WRITTEN, None)
        .unwrap();
    let record = authority.intent("id-a").unwrap().unwrap();
    assert_eq!(record.state, intent_state::FILE_WRITTEN);
    assert!(record.reason.is_none());

    authority
        .update_intent_state("id-a", intent_state::FAILED, Some("disk_full"))
        .unwrap();
    assert_eq!(
        authority.intent("id-a").unwrap().unwrap().reason.as_deref(),
        Some("disk_full")
    );

    authority.delete_intent("id-a").unwrap();
    assert!(authority.intent("id-a").unwrap().is_none());
}

#[test]
fn commit_write_commits_files_and_intent_state_atomically() {
    let (_dir, _data, authority) = open_authority();
    authority
        .insert_intent(&intent("i-1", "notes/p/new.md", "2026-12-05T00:00:00.000Z"))
        .unwrap();
    authority
        .upsert_file(&file("notes/p/old.md", &"e".repeat(64)))
        .unwrap();

    let new_record = file("notes/p/new.md", &"f".repeat(64));
    authority
        .commit_write(
            std::slice::from_ref(&new_record),
            &["notes/p/old.md".to_string()],
            "i-1",
            intent_state::AUTHORITY_COMMITTED,
        )
        .unwrap();

    assert!(authority.file("notes/p/new.md").unwrap().is_some());
    assert!(authority.file("notes/p/old.md").unwrap().is_none());
    let state = authority.intent("i-1").unwrap().unwrap();
    assert_eq!(state.state, intent_state::AUTHORITY_COMMITTED);
}

#[test]
fn trash_registration_is_idempotent_and_trash_and_remove_is_two_step() {
    let (_dir, _data, authority) = open_authority();
    let sha = "0".repeat(64);
    authority
        .upsert_file(&file("notes/p/deleted.md", &sha))
        .unwrap();

    let record = trash(
        "t-1",
        "notes/p/deleted.md",
        &sha,
        "2026-12-05T00:00:00.000Z",
    );
    assert!(authority.register_trash(&record).unwrap());
    // Same (path, sha256) is idempotent even with a different id.
    let duplicate = trash(
        "t-2",
        "notes/p/deleted.md",
        &sha,
        "2026-12-06T00:00:00.000Z",
    );
    assert!(!authority.register_trash(&duplicate).unwrap());
    assert_eq!(authority.trash_count().unwrap(), 1);
    let found = authority
        .find_trash_by_path_sha("notes/p/deleted.md", &sha)
        .unwrap()
        .unwrap();
    assert_eq!(found.id, "t-1");

    authority
        .insert_intent(&intent(
            "i-delete",
            "notes/p/deleted.md",
            "2026-12-05T00:00:00.000Z",
        ))
        .unwrap();
    authority
        .trash_and_remove_file(&record, "i-delete")
        .unwrap();
    assert!(authority.file("notes/p/deleted.md").unwrap().is_none());
    assert_eq!(
        authority.intent("i-delete").unwrap().unwrap().state,
        intent_state::AUTHORITY_COMMITTED
    );
    assert_eq!(authority.trash_count().unwrap(), 1);
}

#[test]
fn trash_listing_paging_and_purge() {
    let (_dir, _data, authority) = open_authority();
    authority
        .register_trash(&trash(
            "t-1",
            "notes/p/a.md",
            &"1".repeat(64),
            "2026-01-01T00:00:00.000Z",
        ))
        .unwrap();
    authority
        .register_trash(&trash(
            "t-2",
            "notes/p/b.md",
            &"2".repeat(64),
            "2026-06-01T00:00:00.000Z",
        ))
        .unwrap();
    authority
        .register_trash(&trash(
            "t-3",
            "notes/p/c.md",
            &"3".repeat(64),
            "2026-12-01T00:00:00.000Z",
        ))
        .unwrap();

    let (page, total) = authority.list_trash(2, 0).unwrap();
    assert_eq!(total, 3);
    assert_eq!(
        page.iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        vec!["t-3", "t-2"]
    );
    let (page, _) = authority.list_trash(2, 2).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, "t-1");

    let removed = authority
        .purge_trash_before("2026-03-01T00:00:00.000Z")
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(authority.trash_count().unwrap(), 2);
    assert!(authority.trash("t-1").unwrap().is_none());

    authority.delete_trash("t-2").unwrap();
    assert_eq!(authority.trash_count().unwrap(), 1);
}

#[test]
fn integrity_check_detects_bad_version_metadata() {
    let (_dir, _data, authority) = open_authority();
    authority.integrity_check().unwrap();
    authority.set_meta("format_version", "9").unwrap();
    let error = authority.integrity_check().unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("authority_schema"));
}

#[test]
fn new_id_is_random_and_non_empty() {
    let first = new_id();
    let second = new_id();
    assert_eq!(first.len(), 32);
    assert_ne!(first, second);
    assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
}
