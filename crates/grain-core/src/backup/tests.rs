//! Backup package tests: snapshot, manifests, deterministic zip bytes, single
//! vs split packages, limits, output safety, permissions and pin release.
//!
//! Every test uses a temporary data directory (`AGENTS.md` §6) and exercises the
//! real `Engine` / zip writer; nothing reads the operator's vault or notes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use crate::authority::FileRecord;
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::{ErrorCode, GrainError};
use crate::layout::DataDir;
use crate::types::{Domain, HealthState};

use super::export::BackupExportRequest;
use super::limits::{self, entry_upper_bound};
use super::manifest::{self, BackupCounts, BackupPart};
use super::plan::{plan_export, PackageKind};
use super::snapshot::{verify_vault_bytes, BackupSnapshot, SnapshotEntry, SnapshotSource};
use super::zip_writer::{dos_datetime, write_zip_volume, Member, MemberData};
use super::{
    AUTHORITY_FILE_NAME, BACKUP_FILE_NAME, MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES,
    OBJECT_INTEGRITY_REASON, PART_OVERFLOW_REASON, SIZE_LIMIT_REASON, TARGET_EXISTS_REASON,
    VAULT_INTEGRITY_REASON, ZIP64_THRESHOLD_BYTES,
};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    _dir: tempfile::TempDir,
    engine: Engine,
}

impl Harness {
    fn root(&self) -> &Path {
        self.engine.data_dir().root()
    }

    fn out(&self, name: &str) -> PathBuf {
        self.root().join("output").join(name)
    }

    fn output_dir(&self) -> PathBuf {
        self.root().join("output")
    }
}

fn engine() -> Harness {
    engine_with_settings(|_| {})
}

fn engine_with_settings(mutate: impl FnOnce(&mut Settings)) -> Harness {
    let dir = tempdir().unwrap();
    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    data.ensure_runtime().unwrap();
    let mut settings = Settings::new();
    mutate(&mut settings);
    settings.save(&data.settings_path()).unwrap();
    let engine = Engine::open(data).unwrap();
    engine.set_lifecycle(HealthState::Ready);
    Harness { _dir: dir, engine }
}

/// Insert an object-store row directly (content bytes + authority record) so a
/// test can control `written_at` and skip index work; the export reads exactly
/// this authoritative row.
fn add_object_entry(
    harness: &Harness,
    path: &str,
    domain: Domain,
    body: &[u8],
    written_at: &str,
) -> String {
    let sha256 = harness.engine.objects().put(body).unwrap();
    harness
        .engine
        .authority()
        .upsert_file(&FileRecord {
            path: path.to_string(),
            domain,
            sha256: sha256.clone(),
            size: body.len() as u64,
            written_by: "ai".to_string(),
            written_at: written_at.to_string(),
        })
        .unwrap();
    sha256
}

fn add_note(harness: &Harness, path: &str, body: &[u8]) -> String {
    add_object_entry(
        harness,
        path,
        Domain::Notes,
        body,
        "2026-01-01T00:00:00.000Z",
    )
}

fn add_secret(harness: &Harness, path: &str, body: &[u8]) -> String {
    add_object_entry(
        harness,
        path,
        Domain::Secrets,
        body,
        "2026-01-01T00:00:00.000Z",
    )
}

/// Write raw `secrets/.vault/**` bytes (the export only copies/verifies bytes;
/// it never parses or unlocks them).
fn write_vault(harness: &Harness, files: &[(&str, &[u8])]) {
    for (relative, bytes) in files {
        let path = harness.root().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
}

fn fixed_snapshot(harness: &Harness) -> BackupSnapshot {
    let mut snapshot = harness.engine.backup_snapshot().unwrap();
    snapshot.backup_id = "0123456789abcdef0123456789abcdef".to_string();
    snapshot.created_at = "2026-01-02T03:04:06.000Z".to_string();
    snapshot
}

fn export(harness: &Harness, request: &BackupExportRequest) -> super::BackupExportResult {
    harness
        .engine
        .export_backup(request)
        .expect("backup export should succeed")
}

fn request(out: &Path) -> BackupExportRequest {
    BackupExportRequest::new(out)
}

/// A minimal media corpus: two notes, one secret row and two `.vault` files.
fn seed_corpus(harness: &Harness) {
    add_note(harness, "notes/grain/a.md", b"note A body");
    add_note(harness, "notes/grain/b.md", b"note B body");
    add_secret(harness, "secrets/example.md", b"secret ciphertext bytes");
    write_vault(
        harness,
        &[
            ("secrets/.vault/meta.json", br#"{"v":1,"vaultId":"ab"}"#),
            ("secrets/.vault/wraps/wrap1.json", b"wrapped dek bytes"),
        ],
    );
}

// ---------------------------------------------------------------------------
// Zip reading helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ArchiveEntry {
    name: String,
    data: Vec<u8>,
    last_modified: Option<zip::DateTime>,
    unix_mode: Option<u32>,
    system: zip::System,
    version_made_by: (u8, u8),
    extra_data_len: Option<usize>,
    compression: zip::CompressionMethod,
    comment: String,
    is_dir: bool,
}

#[derive(Debug)]
struct ArchiveView {
    entries: Vec<ArchiveEntry>,
}

impl ArchiveView {
    fn names(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    fn map(&self) -> BTreeMap<String, &ArchiveEntry> {
        self.entries
            .iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect()
    }

    fn by_name(&self, name: &str) -> &ArchiveEntry {
        self.map()
            .remove(name)
            .unwrap_or_else(|| panic!("archive missing {name}"))
    }

    fn json(&self, name: &str) -> Value {
        serde_json::from_slice(&self.by_name(name).data)
            .unwrap_or_else(|error| panic!("{name} is not valid JSON: {error}"))
    }
}

fn read_archive(path: &Path) -> ArchiveView {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().to_string();
        let last_modified = entry.last_modified();
        let unix_mode = entry.unix_mode();
        let system = entry.system();
        let version_made_by = entry.version_made_by();
        let extra_data_len = entry.extra_data().map(|bytes| bytes.len());
        let compression = entry.compression();
        let comment = entry.comment().to_string();
        let is_dir = entry.is_dir();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        entries.push(ArchiveEntry {
            name,
            data,
            last_modified,
            unix_mode,
            system,
            version_made_by,
            extra_data_len,
            compression,
            comment,
            is_dir,
        });
    }
    ArchiveView { entries }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_sha256(path: &Path) -> String {
    crate::objects::sha256_file(path).unwrap()
}

fn dir_file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_type()
                        .map(|kind| kind.is_file())
                        .unwrap_or(false)
                })
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// No `.<name>.tmp-*` residue anywhere in a directory (`--yes` failure paths).
fn assert_no_temp_files(dir: &Path) {
    for name in dir_file_names(dir) {
        assert!(
            !name.contains(".tmp-"),
            "temp file left behind in {}: {name}",
            dir.display()
        );
    }
}

fn assert_size_limit(error: &GrainError, what: &str) {
    assert_eq!(error.code, ErrorCode::Invalid, "{what}: {error}");
    assert_eq!(error.reason(), Some(SIZE_LIMIT_REASON), "{what}: {error}");
}

fn assert_disk_full(error: &GrainError, what: &str) {
    assert_eq!(error.code, ErrorCode::Io, "{what}: {error}");
    assert_eq!(error.reason(), Some("disk_full"), "{what}: {error}");
}

// ---------------------------------------------------------------------------
// 1.3/contract: code constants stay in sync with docs/architecture.md
// ---------------------------------------------------------------------------

fn doc_section<'a>(document: &'a str, start: &str, end: &str) -> &'a str {
    let from = document
        .find(start)
        .unwrap_or_else(|| panic!("architecture.md missing section {start}"));
    let rest = &document[from..];
    match rest.find(end) {
        Some(to) => &rest[..to],
        None => rest,
    }
}

/// Assert that `fields` appear in this exact order in the raw JSON text (the
/// on-disk formats fix the field order; parsed `Value` objects cannot show it).
fn assert_field_order(raw: &str, fields: &[&str]) {
    let mut cursor = 0usize;
    for field in fields {
        let needle = format!("\"{field}\":");
        let found = raw[cursor..]
            .find(&needle)
            .unwrap_or_else(|| panic!("field {field} missing or out of order in {raw}"));
        cursor += found + needle.len();
    }
}

/// Task 1.1/1.2: the constants and wording the implementation relies on are the
/// ones documented in `docs/architecture.md` §6.8/§7.4/§7.5.
#[test]
fn backup_contract_matches_architecture() {
    const ARCHITECTURE: &str = include_str!("../../../../docs/architecture.md");
    let export = doc_section(ARCHITECTURE, "### 6.8 备份导出与导入", "**导入**");
    for token in [
        TARGET_EXISTS_REASON,
        SIZE_LIMIT_REASON,
        "E_CONFLICT",
        "skipped",
        "part-0001.zip",
        "part-<四位零填充序号>.zip",
        "authority.json",
        "large_file(true)",
        MANIFEST_FILE_NAME,
        BACKUP_FILE_NAME,
    ] {
        assert!(
            export.contains(token),
            "docs/architecture.md §6.8 未记录 {token}"
        );
    }
    let ipc = doc_section(ARCHITECTURE, "### 7.4 本机 IPC 协议", "### 7.5 错误码");
    for token in [
        "backup.export",
        "partMaxBytes",
        "confirm",
        "skipped",
        "createdAt",
        "counts",
        "bytes",
        "parts",
    ] {
        assert!(
            ipc.contains(token),
            "docs/architecture.md §7.4 未记录 backup.export 的 {token}"
        );
    }
    let errors = doc_section(ARCHITECTURE, "### 7.5 错误码", "### 7.6");
    for token in [
        TARGET_EXISTS_REASON,
        SIZE_LIMIT_REASON,
        "disk_full",
        "dir_fsync_failed",
        "object_integrity",
        "不新增错误码",
    ] {
        assert!(
            errors.contains(token),
            "docs/architecture.md §7.5 未记录 {token}"
        );
    }
}

// ---------------------------------------------------------------------------
// 3.1 snapshot: authoritative rows, pins, snapshot-only write window
// ---------------------------------------------------------------------------

#[test]
fn snapshot_matches_authority_rows_and_registers_pins() {
    let harness = engine();
    let note_sha = add_note(&harness, "notes/demo/one.md", b"one");
    let secret_sha = add_secret(&harness, "secrets/two.md", b"two");
    write_vault(&harness, &[("secrets/.vault/meta.json", br#"{"v":1}"#)]);

    let snapshot = harness.engine.backup_snapshot().unwrap();
    assert!(!snapshot.entries.is_empty());
    // Content entries mirror the `files` rows (path/sha256/size).
    let rows = harness.engine.authority().files().unwrap();
    let content: Vec<&SnapshotEntry> = snapshot
        .entries
        .iter()
        .filter(|entry| matches!(entry.source, SnapshotSource::Object))
        .collect();
    assert_eq!(content.len(), rows.len());
    for (entry, row) in content.iter().zip(rows.iter()) {
        assert_eq!(entry.path, row.path);
        assert_eq!(entry.sha256, row.sha256);
        assert_eq!(entry.size, row.size);
    }
    // `.vault` files are included with a content hash.
    let vault_entry = snapshot
        .entries
        .iter()
        .find(|entry| entry.path == "secrets/.vault/meta.json")
        .expect("vault meta entry");
    assert!(matches!(vault_entry.source, SnapshotSource::VaultFile(_)));
    assert_eq!(vault_entry.sha256, sha256_hex(br#"{"v":1}"#));
    // Counts and byte totals.
    assert_eq!(snapshot.counts.notes, 1);
    assert_eq!(snapshot.counts.secrets, 2); // secret row + vault meta
    assert_eq!(snapshot.counts.files, 3);
    assert_eq!(
        snapshot.content_bytes,
        (b"one".len() + b"two".len() + br#"{"v":1}"#.len()) as u64
    );
    // Every object sha256 and every `.vault` path is pinned while the snapshot lives.
    assert!(harness.engine.pins().contains(&note_sha));
    assert!(harness.engine.pins().contains(&secret_sha));
    assert_eq!(harness.engine.pins().len(), 3);
    drop(snapshot);
    assert!(
        harness.engine.pins().is_empty(),
        "dropping the snapshot must release its pins (§6.8/D6)"
    );
}

/// The snapshot phase is only allowed while no maintenance gate owns the writer;
/// `E_BUSY` is the documented answer (local-daemon spec).
#[test]
fn snapshot_is_busy_while_maintenance_gate_is_held() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    harness.engine.set_maintenance(true);
    let error = harness.engine.backup_snapshot().unwrap_err();
    harness.engine.set_maintenance(false);
    assert_eq!(error.code, ErrorCode::Busy, "{error}");
    assert_eq!(error.reason(), Some("maintenance"));
    assert!(harness.engine.pins().is_empty());
}

/// Changes after the snapshot must not leak into the package: the export streams
/// the immutable object recorded in the snapshot (`§6.8` scenario).
#[test]
fn writes_after_snapshot_do_not_change_the_package() {
    let harness = engine();
    let old_sha = add_note(&harness, "notes/demo/live.md", b"version one");
    let snapshot = fixed_snapshot(&harness);
    // Concurrent write after the snapshot changes the authority row + object.
    let new_sha = add_note(&harness, "notes/demo/live.md", b"version two");
    assert_ne!(old_sha, new_sha);

    let out = harness.out("concurrent.zip");
    harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap();
    let archive = read_archive(&out);
    assert_eq!(archive.by_name("notes/demo/live.md").data, b"version one");
    let manifest = archive.json(MANIFEST_FILE_NAME);
    assert_eq!(manifest["files"][0]["sha256"], json!(old_sha));
    assert!(harness.engine.pins().is_empty());
}

// ---------------------------------------------------------------------------
// 3.2 unregistered disk files -> skipped, never exported
// ---------------------------------------------------------------------------

#[test]
fn unregistered_disk_files_are_skipped_and_not_exported() {
    let harness = engine();
    add_note(&harness, "notes/demo/registered.md", b"registered body");
    std::fs::create_dir_all(harness.root().join("notes/demo")).unwrap();
    std::fs::write(
        harness.root().join("notes/demo/unregistered.md"),
        b"external body",
    )
    .unwrap();
    std::fs::create_dir_all(harness.root().join("secrets")).unwrap();
    std::fs::write(
        harness.root().join("secrets/external.md"),
        b"external secret",
    )
    .unwrap();

    let out = harness.out("skipped.zip");
    let result = export(&harness, &request(&out));
    let archive = read_archive(&out);
    assert!(!archive
        .names()
        .contains(&"notes/demo/unregistered.md".to_string()));
    assert!(!archive.names().contains(&"secrets/external.md".to_string()));
    assert_eq!(result.skipped, 2);
    let manifest = archive.json(MANIFEST_FILE_NAME);
    assert_eq!(manifest["files"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn symbolic_links_are_never_followed() {
    let harness = engine();
    add_note(&harness, "notes/demo/real.md", b"real");
    // The authoritative body lives in the object store; create the matching
    // working-tree file so the symlink has a real target.
    std::fs::create_dir_all(harness.root().join("notes/demo")).unwrap();
    std::fs::write(harness.root().join("notes/demo/real.md"), b"real").unwrap();
    std::os::unix::fs::symlink(
        harness.root().join("notes/demo/real.md"),
        harness.root().join("notes/demo/link.md"),
    )
    .unwrap();
    let out = harness.out("symlink.zip");
    let result = export(&harness, &request(&out));
    let archive = read_archive(&out);
    assert!(!archive.names().contains(&"notes/demo/link.md".to_string()));
    assert_eq!(result.skipped, 1);
}

// ---------------------------------------------------------------------------
// 3.3 manifests: fields, ordering, counts, 8 MiB cap
// ---------------------------------------------------------------------------

#[test]
fn single_manifest_and_authority_file_follow_the_documented_shape() {
    let harness = engine();
    add_note(&harness, "notes/demo/b.md", b"b");
    add_note(&harness, "notes/demo/a.md", b"a");
    add_secret(&harness, "secrets/z.md", b"z");
    write_vault(&harness, &[("secrets/.vault/meta.json", b"{}")]);
    // A trashed row must not reach authority.json.
    let deleted = harness.engine.delete_note("notes/demo/b.md").unwrap();

    let out = harness.out("manifest.zip");
    export(&harness, &request(&out));
    let archive = read_archive(&out);
    // Fixed field order is part of the on-disk format; `serde_json::Value` sorts
    // object keys, so assert the order on the raw bytes.
    let manifest_raw =
        String::from_utf8_lossy(&archive.by_name(MANIFEST_FILE_NAME).data).into_owned();
    assert_field_order(
        &manifest_raw,
        &["kind", "v", "backupId", "createdAt", "counts", "files"],
    );
    assert_field_order(&manifest_raw, &["notes", "secrets"]);
    assert!(manifest_raw.contains("\"files\":[{\"path\":"));
    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["kind"], json!("backup"));
    assert_eq!(manifest["v"], json!(1));
    assert_eq!(manifest["counts"]["notes"], json!(1));
    assert_eq!(manifest["counts"]["secrets"], json!(2));

    let files = manifest["files"].as_array().unwrap();
    let paths: Vec<&str> = files
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted, "files[] must be sorted by path code point");
    assert!(!paths.contains(&MANIFEST_FILE_NAME));
    assert!(!paths.contains(&AUTHORITY_FILE_NAME));
    assert!(!paths.contains(&deleted.path.as_str()));
    assert!(
        manifest_raw.contains("\"files\":[{\"path\":\""),
        "files carry the documented {{path,sha256,bytes}} order: {manifest_raw}"
    );
    for file in files {
        assert!(file["path"].is_string());
        assert!(file["sha256"].as_str().map(str::len) == Some(64));
        assert!(file["bytes"].as_u64().is_some());
    }

    // authority.json: only current `files` rows, no trash rows / object bytes.
    let authority_raw =
        String::from_utf8_lossy(&archive.by_name(AUTHORITY_FILE_NAME).data).into_owned();
    assert_field_order(&authority_raw, &["v", "records"]);
    assert!(
        authority_raw.contains("\"records\":[{\"path\":"),
        "records carry the documented field order: {authority_raw}"
    );
    let authority: Value = serde_json::from_str(&authority_raw).unwrap();
    assert_eq!(authority["v"], json!(1));
    let records = authority["records"].as_array().unwrap();
    let record_paths: Vec<&str> = records
        .iter()
        .map(|record| record["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        record_paths,
        vec!["notes/demo/a.md", "secrets/z.md"],
        "authority.json contains exactly the current rows, sorted by path"
    );
    for record in records {
        assert!(
            record["domain"].as_str() == Some("notes")
                || record["domain"].as_str() == Some("secrets")
        );
        assert_eq!(record["writtenBy"], json!("ai"));
        assert!(record["size"].as_u64().is_some());
    }
}

#[test]
fn split_manifest_lists_parts_and_full_file_set() {
    let harness = engine();
    for index in 0..6 {
        add_note(
            &harness,
            &format!("notes/demo/{index}.md"),
            &vec![b'x'; 300 * 1024],
        );
    }
    let out = harness.out("split");
    let result = export(&harness, &request(&out).with_part_max_bytes(1024 * 1024));
    let parts = result.parts.clone().expect("split parts");
    assert!(parts.len() >= 2, "6x300 KiB does not fit one 1 MiB volume");
    assert_eq!(
        parts
            .iter()
            .map(|part| part.name.clone())
            .collect::<Vec<String>>(),
        vec!["part-0001.zip", "part-0002.zip"]
    );
    let manifest_raw = std::fs::read_to_string(out.join(BACKUP_FILE_NAME)).unwrap();
    assert_field_order(
        &manifest_raw,
        &[
            "kind",
            "v",
            "backupId",
            "createdAt",
            "counts",
            "files",
            "parts",
        ],
    );
    assert_field_order(&manifest_raw, &["notes", "secrets", "files"]);
    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["counts"]["files"], json!(6));
    assert_eq!(manifest["counts"]["notes"], json!(6));
    assert_eq!(manifest["counts"]["secrets"], json!(0));
    assert_eq!(manifest["files"].as_array().unwrap().len(), 6);
    let listed: Vec<&str> = manifest["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["name"].as_str().unwrap())
        .collect();
    assert_eq!(listed, vec!["part-0001.zip", "part-0002.zip"]);
    for (part, actual) in manifest["parts"].as_array().unwrap().iter().zip(&parts) {
        assert_eq!(part["sha256"], json!(actual.sha256));
        assert_eq!(part["bytes"], json!(actual.bytes));
    }
    // authority.json only in the first volume.
    assert!(read_archive(&out.join("part-0001.zip"))
        .names()
        .contains(&AUTHORITY_FILE_NAME.to_string()));
    assert!(!read_archive(&out.join("part-0002.zip"))
        .names()
        .contains(&AUTHORITY_FILE_NAME.to_string()));
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn manifest_size_limit_is_enforced_before_writing() {
    let harness = engine();
    // ~20000 entries with long paths serialize far beyond 8 MiB.
    let long_segment = "x".repeat(360);
    let entries: Vec<SnapshotEntry> = (0..20_000)
        .map(|index| SnapshotEntry {
            path: format!("notes/{long_segment}/{index}.md"),
            sha256: "a".repeat(64),
            size: 5,
            source: SnapshotSource::Object,
        })
        .collect();
    let snapshot = synthetic_snapshot(&harness, entries, Vec::new());
    let error = manifest::build_single_manifest(&snapshot).unwrap_err();
    assert_size_limit(&error, "manifest size cap");
    assert!(
        error.message.contains("8 MiB"),
        "actionable message: {error}"
    );
    // It is a real cap, not an accidental failure: a small manifest is fine.
    let small = engine();
    add_note(&small, "notes/a.md", b"a");
    let snapshot = small.engine.backup_snapshot().unwrap();
    let bytes = manifest::build_single_manifest(&snapshot).unwrap();
    assert!(bytes.len() as u64 <= MAX_MANIFEST_BYTES);
}

// ---------------------------------------------------------------------------
// 3.4 `.vault` bytes: included, integrity checked, symlinks rejected
// ---------------------------------------------------------------------------

#[test]
fn vault_bytes_are_included_and_verified() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    write_vault(
        &harness,
        &[
            ("secrets/.vault/meta.json", br#"{"v":1,"vaultId":"ab"}"#),
            ("secrets/.vault/wraps/w1.json", b"wrapped-dek"),
        ],
    );
    let out = harness.out("vault.zip");
    export(&harness, &request(&out));
    let archive = read_archive(&out);
    let meta = archive.by_name("secrets/.vault/meta.json");
    assert_eq!(meta.data, br#"{"v":1,"vaultId":"ab"}"#);
    assert_eq!(meta.data.len() as u64, meta.data.len() as u64);
    let wraps = archive.by_name("secrets/.vault/wraps/w1.json");
    assert_eq!(wraps.data, b"wrapped-dek");
    let manifest = archive.json(MANIFEST_FILE_NAME);
    let vault_hashes: Vec<&str> = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|file| {
            file["path"]
                .as_str()
                .unwrap()
                .starts_with("secrets/.vault/")
        })
        .map(|file| file["sha256"].as_str().unwrap())
        .collect();
    assert_eq!(vault_hashes.len(), 2);
    assert!(vault_hashes.contains(&sha256_hex(br#"{"v":1,"vaultId":"ab"}"#).as_str()));
}

/// Vault file changed between snapshot and streaming -> `E_IO` integrity, no
/// partial package (never mix old/new bytes).
#[test]
fn vault_file_change_during_export_fails_with_integrity_error() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    write_vault(&harness, &[("secrets/.vault/meta.json", b"snapshot bytes")]);
    let snapshot = harness.engine.backup_snapshot().unwrap();
    std::fs::write(
        harness.root().join("secrets/.vault/meta.json"),
        b"changed after snapshot",
    )
    .unwrap();
    let out = harness.out("vault-integrity.zip");
    let error = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert_eq!(error.reason(), Some(VAULT_INTEGRITY_REASON));
    assert!(!out.exists());
    assert_no_temp_files(&harness.output_dir());
    assert!(harness.engine.pins().is_empty());
}

/// Vault symlinks are excluded and counted. Windows would need privileges to
/// create a symlink, so this scenario is covered on Unix only (the shared
/// `VaultFile` rejection path is also exercised by `verify_vault_bytes`).
#[cfg(unix)]
#[test]
fn vault_symlinks_are_excluded_and_counted() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    std::fs::create_dir_all(harness.root().join("secrets/.vault/wraps")).unwrap();
    std::fs::write(harness.root().join("outside-secret"), b"outside").unwrap();
    std::os::unix::fs::symlink(
        harness.root().join("outside-secret"),
        harness.root().join("secrets/.vault/wraps/link.json"),
    )
    .unwrap();
    let out = harness.out("vault-symlink.zip");
    let result = export(&harness, &request(&out));
    let archive = read_archive(&out);
    assert!(!archive
        .names()
        .contains(&"secrets/.vault/wraps/link.json".to_string()));
    assert_eq!(result.skipped, 1);
}

#[test]
fn vault_integrity_verifier_rejects_changed_bytes() {
    let error = verify_vault_bytes("secrets/.vault/meta.json", "aa", "bb", 1, 2).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some(VAULT_INTEGRITY_REASON));
    assert!(verify_vault_bytes("secrets/.vault/meta.json", "aa", "aa", 3, 3).is_ok());
}

// ---------------------------------------------------------------------------
// 4.1 deterministic zip: entry order, mtime, permissions, no extras
// ---------------------------------------------------------------------------

#[test]
fn zip_entries_have_fixed_deterministic_metadata() {
    let harness = engine();
    seed_corpus(&harness);
    let out = harness.out("metadata.zip");
    let snapshot = fixed_snapshot(&harness);
    let created_at = snapshot.created_at.clone();
    harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap();

    let archive = read_archive(&out);
    let names = archive.names();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(
        names, sorted,
        "entries are emitted in path code point order"
    );
    assert_eq!(
        names,
        vec![
            "authority.json",
            "manifest.json",
            "notes/grain/a.md",
            "notes/grain/b.md",
            "secrets/.vault/meta.json",
            "secrets/.vault/wraps/wrap1.json",
            "secrets/example.md",
        ]
    );

    let expected_time = dos_datetime(&created_at).unwrap();
    for entry in &archive.entries {
        assert!(!entry.name.contains('\\'), "entry names use '/' only");
        assert_eq!(entry.last_modified, Some(expected_time), "{}", entry.name);
        assert_eq!(
            entry.unix_mode.map(|mode| mode & 0o777),
            Some(0o644),
            "{}",
            entry.name
        );
        assert_eq!(entry.system, zip::System::Unix, "{}", entry.name);
        assert!(entry.comment.is_empty(), "{}", entry.name);
        assert!(entry.extra_data_len.is_none(), "{}", entry.name);
        assert_eq!(
            entry.compression,
            zip::CompressionMethod::Deflated,
            "{}",
            entry.name
        );
        assert!(!entry.is_dir);
    }
    // No archive comment: the EOCD comment length (last two bytes) is zero.
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(&bytes[bytes.len() - 2..], &[0u8, 0u8]);
}

/// Determinism spike (task 2.4): the same content + fixed metadata produces
/// byte-identical archives, and the observed host-independent metadata is
/// printed for the acceptance report (`--nocapture`).
#[test]
fn deterministic_spike_same_bytes_and_metadata() {
    let harness = engine();
    seed_corpus(&harness);
    let first = fixed_snapshot(&harness);
    let created_at = first.created_at.clone();
    let out_a = harness.out("deterministic-a.zip");
    let out_b = harness.out("deterministic-b.zip");
    harness
        .engine
        .export_backup_from_snapshot(first, &request(&out_a))
        .unwrap();
    // A second snapshot of the unchanged directory must produce identical bytes.
    let second = fixed_snapshot(&harness);
    assert_eq!(second.created_at, created_at);
    harness
        .engine
        .export_backup_from_snapshot(second, &request(&out_b))
        .unwrap();

    let sha_a = file_sha256(&out_a);
    let sha_b = file_sha256(&out_b);
    assert_eq!(sha_a, sha_b, "same content must produce identical bytes");
    let archive = read_archive(&out_a);
    let sample = archive.entries.first().expect("archive entries");
    println!(
        "GRAIN_BACKUP_SPIKE packageSha256={sha_a} entries={} systemByte={} \
         versionMadeBy={:?} extraDataLen={:?} compression={:?} mode={:o} mtime={}",
        archive.entries.len(),
        sample.system as u8,
        sample.version_made_by,
        sample.extra_data_len,
        sample.compression,
        sample.unix_mode.unwrap_or(0),
        sample
            .last_modified
            .map(|time| time.to_string())
            .unwrap_or_default(),
    );
}

/// Two snapshots exported concurrently to different outputs also agree (no
/// time/order dependence between the two exports).
#[test]
fn repeated_export_is_stable_across_outputs() {
    let harness = engine();
    seed_corpus(&harness);
    let out1 = harness.out("stable-1.zip");
    let out2 = harness.out("stable-2.zip");
    let result1 = export(&harness, &request(&out1));
    let result2 = export(&harness, &request(&out2));
    assert_eq!(result1.counts, result2.counts);
    assert_eq!(result1.bytes, result2.bytes);
}

// ---------------------------------------------------------------------------
// 4.2 streaming read + sha verification, ENOSPC handling
// ---------------------------------------------------------------------------

#[test]
fn corrupt_object_fails_with_integrity_error_and_no_partial_output() {
    let harness = engine();
    let sha = add_note(&harness, "notes/demo/corrupt.md", b"original bytes");
    let snapshot = harness.engine.backup_snapshot().unwrap();
    // Corrupt the object bytes after the snapshot was taken.
    let object_path = harness
        .root()
        .join(".grain/authority/objects")
        .join(&sha[..2])
        .join(&sha);
    let mut tampered = std::fs::read(&object_path).unwrap();
    tampered[1] ^= 0xff;
    std::fs::write(&object_path, tampered).unwrap();

    let out = harness.out("corrupt.zip");
    let error = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert_eq!(error.reason(), Some("object_integrity"));
    assert!(!out.exists(), "half-written package must be removed");
    assert_no_temp_files(&harness.output_dir());
    assert!(harness.engine.pins().is_empty());
}

#[test]
fn zstd_objects_are_streamed_and_decoded() {
    let harness = engine_with_settings(|settings| {
        settings.set("storage.zstdObjects", json!(true)).unwrap();
    });
    let body = "zstd object body ".repeat(500);
    add_note(&harness, "notes/zstd.md", body.as_bytes());
    let out = harness.out("zstd.zip");
    export(&harness, &request(&out));
    let archive = read_archive(&out);
    assert_eq!(
        archive.by_name("notes/zstd.md").data,
        body.as_bytes(),
        "export must decode zstd object storage back to the original bytes"
    );
}

#[test]
fn output_write_disk_full_is_reported_and_cleaned_up() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("enospc.zip");
    super::export::fail_next_output_after_bytes(64);
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_disk_full(&error, "injected ENOSPC");
    assert!(!out.exists(), "no final package on ENOSPC");
    assert_no_temp_files(&harness.output_dir());
    assert!(harness.engine.pins().is_empty());
}

// ---------------------------------------------------------------------------
// 4.3 Zip64 threshold
// ---------------------------------------------------------------------------

#[test]
fn dos_timestamp_is_clamped_and_two_second_precise() {
    let time = dos_datetime("2026-01-02T03:04:06.900Z").unwrap();
    assert_eq!(time.to_string(), "2026-01-02 03:04:06");
    let epoch = dos_datetime("1970-01-01T00:00:00Z").unwrap();
    assert_eq!(epoch.to_string(), "1980-01-01 00:00:00");
    let far = dos_datetime("2200-01-01T00:00:00Z").unwrap();
    assert_eq!(far.to_string(), "2107-12-31 23:59:58");
    assert!(dos_datetime("not-a-time").is_err());
}

#[test]
fn zip64_flag_is_fixed_by_the_planned_part_limit() {
    // Above the classic 4 GiB threshold: explicit Zip64 opt-in (`§6.8`).
    let settings = Settings::new();
    let snapshot = synthetic_plan_snapshot();
    let plan = plan_export(
        &snapshot,
        &settings,
        Some(ZIP64_THRESHOLD_BYTES + 1024 * 1024),
        Path::new("out.zip"),
    )
    .unwrap();
    assert!(plan.limits.zip64);
    assert!(plan.parts.iter().all(|part| part.large_file));
    // At/below the threshold: classic zip entries without the ZIP64 extra field.
    let plan = plan_export(
        &snapshot,
        &settings,
        Some(ZIP64_THRESHOLD_BYTES),
        Path::new("out.zip"),
    )
    .unwrap();
    assert!(!plan.limits.zip64);
    assert!(plan.parts.iter().all(|part| !part.large_file));
}

/// `large_file(true)` writes a readable Zip64 entry with the 0x0001 extra field;
/// `large_file(false)` writes no extra field. No 4 GiB file is created.
#[test]
fn zip64_large_file_flag_writes_the_zip64_extra_field() {
    let dir = tempdir().unwrap();
    let store = crate::objects::ObjectStore::new(dir.path().join("objects"), false);
    let data = b"zip64 marker payload";
    let sha = store.put(data).unwrap();
    let members = vec![Member {
        path: "notes/zip64.md",
        sha256: &sha,
        size: data.len() as u64,
        data: MemberData::Object,
    }];
    let options = |large: bool| {
        let mut sink = std::io::Cursor::new(Vec::new());
        sink = write_zip_volume(sink, &members, &store, "2026-01-02T03:04:06Z", large).unwrap();
        sink.into_inner()
    };
    let classic = options(false);
    let zip64 = options(true);
    assert_ne!(classic, zip64, "Zip64 opt-in must change the bytes");
    // The small entry has no extra field in classic mode...
    let view = read_archive_bytes(&classic);
    assert!(view.entries[0].extra_data_len.is_none());
    // ...and the Zip64 extra field in Zip64 mode.
    let view = read_archive_bytes(&zip64);
    let extra_len = view.entries[0]
        .extra_data_len
        .expect("Zip64 extra data field");
    assert!(extra_len >= 4, "extra data carries a header id + length");
}

fn read_archive_bytes(bytes: &[u8]) -> ArchiveView {
    let cursor = std::io::Cursor::new(bytes.to_vec());
    let mut archive = zip::ZipArchive::new(cursor).unwrap();
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().to_string();
        let extra_data_len = entry.extra_data().map(|bytes| bytes.len());
        let last_modified = entry.last_modified();
        let unix_mode = entry.unix_mode();
        let system = entry.system();
        let version_made_by = entry.version_made_by();
        let compression = entry.compression();
        let comment = entry.comment().to_string();
        let is_dir = entry.is_dir();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        entries.push(ArchiveEntry {
            name,
            data,
            last_modified,
            unix_mode,
            system,
            version_made_by,
            extra_data_len,
            compression,
            comment,
            is_dir,
        });
    }
    ArchiveView { entries }
}

// ---------------------------------------------------------------------------
// 5.1 planning: single vs split, limits
// ---------------------------------------------------------------------------

fn synthetic_snapshot(
    harness: &Harness,
    entries: Vec<SnapshotEntry>,
    records: Vec<FileRecord>,
) -> BackupSnapshot {
    let notes = entries
        .iter()
        .filter(|entry| entry.path.starts_with("notes/"))
        .count() as u64;
    let files = entries.len() as u64;
    let content_bytes = entries.iter().map(|entry| entry.size).sum();
    BackupSnapshot {
        backup_id: "0".repeat(32),
        created_at: "2026-01-02T03:04:06.000Z".to_string(),
        entries,
        counts: BackupCounts {
            notes,
            secrets: files - notes,
            files,
        },
        content_bytes,
        skipped: 0,
        records,
        pin: harness.engine.pins().pin(Vec::<String>::new()),
    }
}

fn synthetic_entry(path: &str, size: u64) -> SnapshotEntry {
    SnapshotEntry {
        path: path.to_string(),
        sha256: "a".repeat(64),
        size,
        source: SnapshotSource::Object,
    }
}

fn synthetic_plan_snapshot() -> BackupSnapshot {
    let dir = tempdir().unwrap();
    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
    // The snapshot's pin guard holds its own `Arc<PinSet>`, so the engine (and
    // the temp directory) may be dropped when this helper returns.
    let harness = Harness { _dir: dir, engine };
    synthetic_snapshot(
        &harness,
        vec![synthetic_entry("notes/a.md", 10)],
        Vec::new(),
    )
}

#[test]
fn planner_chooses_single_or_split_from_the_out_suffix() {
    let settings = Settings::new();
    let snapshot = synthetic_plan_snapshot();
    let single = plan_export(&snapshot, &settings, None, Path::new("out/backup.zip")).unwrap();
    assert_eq!(single.kind, PackageKind::Single);
    assert_eq!(single.parts.len(), 1);
    assert!(single.parts[0].includes_authority);
    assert!(single.parts[0].includes_manifest);
    let split = plan_export(&snapshot, &settings, None, Path::new("out/backup-dir")).unwrap();
    assert_eq!(split.kind, PackageKind::Split);
    assert_eq!(split.parts[0].name, "part-0001.zip");
    assert!(split.parts[0].includes_authority);
    assert!(!split.parts[0].includes_manifest);
}

#[test]
fn planner_splits_by_part_limit_and_keeps_the_first_authority() {
    let settings = Settings::new();
    let entries = (0..9)
        .map(|index| synthetic_entry(&format!("notes/n{index}.md"), 200 * 1024))
        .collect();
    let harness = synthetic_engine();
    let snapshot = synthetic_snapshot(&harness, entries, Vec::new());
    let plan = plan_export(
        &snapshot,
        &settings,
        Some(1024 * 1024),
        Path::new("out/dir"),
    )
    .unwrap();
    assert!(plan.parts.len() >= 2);
    for (index, part) in plan.parts.iter().enumerate() {
        assert_eq!(part.name, format!("part-{:04}.zip", index + 1));
        assert!(
            part.estimated_bytes <= 1024 * 1024,
            "planned volume bytes {} exceed the part limit",
            part.estimated_bytes
        );
        assert_eq!(part.includes_authority, index == 0);
    }
    let total_entries: usize = plan.parts.iter().map(|part| part.entry_indices.len()).sum();
    assert_eq!(total_entries, 9);
}

fn synthetic_engine() -> Harness {
    let dir = tempdir().unwrap();
    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
    engine.set_lifecycle(HealthState::Ready);
    Harness { _dir: dir, engine }
}

#[test]
fn planner_rejects_every_documented_limit_before_writing() {
    let harness = synthetic_engine();
    let settings = Settings::new();

    // File count > 20000.
    let entries: Vec<SnapshotEntry> = (0..=super::MAX_CONTENT_FILES)
        .map(|index| synthetic_entry(&format!("notes/n{index}.md"), 1))
        .collect();
    let snapshot = synthetic_snapshot(&harness, entries, Vec::new());
    let error = plan_export(&snapshot, &settings, None, Path::new("out.zip")).unwrap_err();
    assert_size_limit(&error, "file count");

    // Single file > 64 MiB.
    let snapshot = synthetic_snapshot(
        &harness,
        vec![synthetic_entry(
            "notes/big.md",
            super::MAX_CONTENT_FILE_BYTES + 1,
        )],
        Vec::new(),
    );
    let error = plan_export(&snapshot, &settings, None, Path::new("out.zip")).unwrap_err();
    assert_size_limit(&error, "single file size");

    // Single package planned bytes > part limit and `--out` is a file.
    let snapshot = synthetic_snapshot(
        &harness,
        vec![
            synthetic_entry("notes/a.md", 600 * 1024),
            synthetic_entry("notes/b.md", 600 * 1024),
        ],
        Vec::new(),
    );
    let error = plan_export(
        &snapshot,
        &settings,
        Some(1024 * 1024),
        Path::new("out.zip"),
    )
    .unwrap_err();
    assert_size_limit(&error, "oversized single target");
    assert!(
        error.message.contains("目录"),
        "oversized single target must suggest a directory: {error}"
    );

    // Total beyond backup.maxBytes.
    let mut small_total = Settings::new();
    small_total
        .set("backup.maxBytes", json!(1024 * 1024))
        .unwrap();
    let snapshot = synthetic_snapshot(
        &harness,
        vec![
            synthetic_entry("notes/a.md", 600 * 1024),
            synthetic_entry("notes/b.md", 600 * 1024),
        ],
        Vec::new(),
    );
    let error = plan_export(&snapshot, &small_total, None, Path::new("out/dir")).unwrap_err();
    assert_size_limit(&error, "backup.maxBytes");

    // Too few parts for the content.
    let mut few_parts = Settings::new();
    few_parts.set("backup.maxParts", json!(1)).unwrap();
    let entries = (0..9)
        .map(|index| synthetic_entry(&format!("notes/n{index}.md"), 200 * 1024))
        .collect();
    let snapshot = synthetic_snapshot(&harness, entries, Vec::new());
    let error = plan_export(
        &snapshot,
        &few_parts,
        Some(1024 * 1024),
        Path::new("out/dir"),
    )
    .unwrap_err();
    assert_size_limit(&error, "backup.maxParts");

    // A single file larger than one volume.
    let snapshot = synthetic_snapshot(
        &harness,
        vec![synthetic_entry("notes/huge.md", 2 * 1024 * 1024)],
        Vec::new(),
    );
    let error = plan_export(
        &snapshot,
        &settings,
        Some(1024 * 1024),
        Path::new("out/dir"),
    )
    .unwrap_err();
    assert_size_limit(&error, "file larger than part");
}

#[test]
fn planner_rejects_out_of_range_part_override() {
    let settings = Settings::new();
    let snapshot = synthetic_plan_snapshot();
    for value in [0u64, 1024, 64 * 1024 * 1024 * 1024 + 1] {
        let error =
            plan_export(&snapshot, &settings, Some(value), Path::new("out.zip")).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{value}: {error}");
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("partMaxBytes")
        );
    }
}

#[test]
fn part_name_parser_is_strict() {
    assert_eq!(limits::parse_part_file_name("part-0001.zip"), Some(1));
    assert_eq!(limits::parse_part_file_name("part-9999.zip"), Some(9999));
    for bad in [
        "part-1.zip",
        "part-00001.zip",
        "part-000x.zip",
        "part-0001.zip.tmp-1",
        "other-0001.zip",
        "part-0001.ZIP",
        ".part-0001.zip",
    ] {
        assert_eq!(limits::parse_part_file_name(bad), None, "{bad}");
    }
    assert_eq!(limits::part_file_name(7), "part-0007.zip");
    // The conservative planner bound is at least the raw payload size.
    assert!(entry_upper_bound("notes/a.md", 10) > 10);
}

// ---------------------------------------------------------------------------
// 5.2 split writing: parts, sizes, manifest references
// ---------------------------------------------------------------------------

#[test]
fn split_package_is_written_with_bounded_volumes() {
    let harness = engine();
    for index in 0..6 {
        add_note(
            &harness,
            &format!("notes/big/{index}.md"),
            &vec![b'y'; 300 * 1024],
        );
    }
    write_vault(&harness, &[("secrets/.vault/meta.json", b"{}")]);
    let out = harness.out("split-package");
    let result = export(&harness, &request(&out).with_part_max_bytes(1024 * 1024));
    let parts = result.parts.unwrap();
    assert!(parts.len() >= 2);
    assert_eq!(dir_file_names(&out), {
        let mut names: Vec<String> = parts.iter().map(|part| part.name.clone()).collect();
        names.push(BACKUP_FILE_NAME.to_string());
        names.sort();
        names
    });
    for part in &parts {
        let path = out.join(&part.name);
        let bytes = std::fs::metadata(&path).unwrap().len();
        assert!(bytes <= 1024 * 1024, "{} exceeds the part limit", part.name);
        assert_eq!(bytes, part.bytes);
        assert_eq!(file_sha256(&path), part.sha256);
        // Every volume is a readable zip of content files only.
        let view = read_archive(&path);
        for entry in &view.entries {
            assert!(
                entry.name.starts_with("notes/")
                    || entry.name.starts_with("secrets/")
                    || entry.name == AUTHORITY_FILE_NAME
            );
            assert!(!entry.name.contains('\\'));
        }
    }
    // The union of volume content equals the `files[]` set exactly.
    let manifest = read_json(&out.join(BACKUP_FILE_NAME));
    let mut manifest_paths: Vec<String> = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap().to_string())
        .collect();
    manifest_paths.sort();
    let mut volume_paths: Vec<String> = Vec::new();
    for part in &parts {
        for entry in read_archive(&out.join(&part.name)).entries {
            if entry.name != AUTHORITY_FILE_NAME {
                volume_paths.push(entry.name);
            }
        }
    }
    volume_paths.sort();
    assert_eq!(volume_paths, manifest_paths);
}

// ---------------------------------------------------------------------------
// 5.3 disk-full pre-check (zero writes) + ENOSPC cleanup for split
// ---------------------------------------------------------------------------

#[test]
fn disk_space_precheck_fails_before_writing() {
    let harness = engine_with_settings(|settings| {
        // 1 TiB is the documented maximum, far above any temporary volume's
        // free space: the pre-check fails deterministically.
        settings
            .set("storage.minFreeBytes", json!(1024u64 * 1024 * 1024 * 1024))
            .unwrap();
    });
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("precheck.zip");
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_disk_full(&error, "pre-check");
    assert!(!out.exists());
    assert_no_temp_files(&harness.output_dir());

    let split = harness.out("precheck-dir");
    let error = harness.engine.export_backup(&request(&split)).unwrap_err();
    assert_disk_full(&error, "split pre-check");
    assert!(
        !split.exists(),
        "the package directory is not created on pre-check failure"
    );
}

#[test]
fn split_disk_full_leaves_no_half_package() {
    let harness = engine();
    for index in 0..6 {
        add_note(
            &harness,
            &format!("notes/big/{index}.md"),
            &vec![b'z'; 300 * 1024],
        );
    }
    let out = harness.out("split-enospc");
    super::export::fail_next_output_after_bytes(1);
    let error = harness
        .engine
        .export_backup(&request(&out).with_part_max_bytes(1024 * 1024))
        .unwrap_err();
    assert_disk_full(&error, "split ENOSPC");
    assert!(
        !out.join(BACKUP_FILE_NAME).exists(),
        "no backup.json after a failed split export"
    );
    let leftovers = dir_file_names(&out);
    assert!(
        leftovers.is_empty(),
        "half package volumes left behind: {leftovers:?}"
    );
    assert!(harness.engine.pins().is_empty());
}

// ---------------------------------------------------------------------------
// 6.1 atomic target behaviour + directory fsync failure
// ---------------------------------------------------------------------------

#[test]
fn existing_target_requires_confirmation_and_is_unchanged() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    seed_corpus(&harness);
    let out = harness.out("target.zip");
    export(&harness, &request(&out));
    let before = std::fs::read(&out).unwrap();

    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict, "{error}");
    assert_eq!(error.reason(), Some(TARGET_EXISTS_REASON));
    assert_eq!(
        std::fs::read(&out).unwrap(),
        before,
        "target must be unchanged"
    );
    assert_no_temp_files(&harness.output_dir());

    // With `--yes` the same path is replaced successfully.
    let replaced = export(&harness, &request(&out).with_confirm(true));
    assert!(replaced.parts.is_none());
    assert!(replaced.counts.files >= 3);
    assert_no_temp_files(&harness.output_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn directory_fsync_failure_removes_the_new_product() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("fsync.zip");
    crate::platform::fail_next_dir_fsync();
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert_eq!(error.reason(), Some("dir_fsync_failed"));
    let root = harness.root().to_string_lossy().into_owned();
    assert!(
        !error.message.contains(&root),
        "dir fsync failure leaks the data dir (W5): {error}"
    );
    assert!(
        !error.message.contains(&out.to_string_lossy().into_owned()),
        "dir fsync failure leaks the absolute output path (W5): {error}"
    );
    assert!(
        !out.exists(),
        "a product whose directory entry was not persisted must not be reported as success"
    );
    assert_no_temp_files(&harness.output_dir());
}

// ---------------------------------------------------------------------------
// 6.2 `--yes` overwrite and stale split volume cleanup
// ---------------------------------------------------------------------------

#[test]
fn yes_overwrite_cleans_only_stale_old_volumes() {
    let harness = engine();
    for index in 0..6 {
        add_note(
            &harness,
            &format!("notes/big/{index}.md"),
            &vec![b'w'; 300 * 1024],
        );
    }
    let out = harness.out("overwrite");
    let first = export(&harness, &request(&out).with_part_max_bytes(1024 * 1024));
    assert!(first.parts.unwrap().len() >= 2);

    // Remove four notes -> the new package fits one volume.
    for index in 2..6 {
        harness
            .engine
            .delete_note(&format!("notes/big/{index}.md"))
            .unwrap();
    }
    // Unrelated files in the output directory must survive.
    std::fs::write(out.join("keep.txt"), b"keep me").unwrap();
    std::fs::write(out.join("part-abc.zip"), b"not ours").unwrap();

    // Without `--yes` the existing directory is refused and unchanged.
    let before_manifest = std::fs::read(out.join(BACKUP_FILE_NAME)).unwrap();
    let error = harness
        .engine
        .export_backup(&request(&out).with_part_max_bytes(1024 * 1024))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict, "{error}");
    assert_eq!(
        std::fs::read(out.join(BACKUP_FILE_NAME)).unwrap(),
        before_manifest
    );

    let second = export(
        &harness,
        &request(&out)
            .with_part_max_bytes(1024 * 1024)
            .with_confirm(true),
    );
    let new_parts = second.parts.unwrap();
    assert_eq!(new_parts.len(), 1);
    let names = dir_file_names(&out);
    assert!(names.contains(&"keep.txt".to_string()), "{names:?}");
    assert!(names.contains(&"part-abc.zip".to_string()), "{names:?}");
    assert!(
        !names.contains(&"part-0002.zip".to_string()),
        "stale old volume must be removed: {names:?}"
    );
    assert!(names.contains(&"part-0001.zip".to_string()));
    let manifest = read_json(&out.join(BACKUP_FILE_NAME));
    assert_eq!(manifest["parts"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["parts"][0]["name"], json!("part-0001.zip"));
}

// ---------------------------------------------------------------------------
// 6.3 output permissions and error redaction
// ---------------------------------------------------------------------------

#[test]
fn single_package_permissions_are_private() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("perms.zip");
    export(&harness, &request(&out));
    assert_private(&out, false);
}

#[test]
fn split_package_permissions_are_private() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("perms-dir");
    let result = export(&harness, &request(&out));
    assert_private(&out, true);
    assert_private(&out.join(BACKUP_FILE_NAME), false);
    for part in result.parts.unwrap() {
        assert_private(&out.join(part.name), false);
    }
}

fn assert_private(path: &Path, is_dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let expected = if is_dir { 0o700 } else { 0o600 };
        assert_eq!(mode, expected, "{} permissions {mode:o}", path.display());
    }
    crate::platform::verify_private(path, is_dir).unwrap();
}

#[test]
fn export_errors_do_not_leak_absolute_host_paths() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("redacted.zip");
    export(&harness, &request(&out));
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    let root = harness.root().to_string_lossy().into_owned();
    assert!(
        !error.message.contains(&root),
        "error leaks the data dir: {error}"
    );
    assert!(
        !error.message.contains(&out.to_string_lossy().into_owned()),
        "error leaks the absolute output path: {error}"
    );
    // Object corruption errors only expose the sha256 (no paths).
    let sha = add_note(&harness, "notes/corrupt.md", b"bytes");
    let snapshot = harness.engine.backup_snapshot().unwrap();
    let object_path = harness
        .root()
        .join(".grain/authority/objects")
        .join(&sha[..2])
        .join(&sha);
    std::fs::write(&object_path, b"\x00bad").unwrap();
    let bad_out = harness.out("redacted2.zip");
    let error = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&bad_out))
        .unwrap_err();
    assert!(
        !error.message.contains(&root),
        "integrity error leaks a path: {error}"
    );
}

// ---------------------------------------------------------------------------
// 6.4 pin release on every path
// ---------------------------------------------------------------------------

#[test]
fn pins_are_released_on_success_and_failure_and_cleanup_still_works() {
    let harness = engine();
    let sha = add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("pins.zip");
    export(&harness, &request(&out));
    assert!(
        harness.engine.pins().is_empty(),
        "success must release pins"
    );

    // Failure path: corrupt object.
    let snapshot = harness.engine.backup_snapshot().unwrap();
    assert_eq!(harness.engine.pins().len(), 1);
    let object_path = harness
        .root()
        .join(".grain/authority/objects")
        .join(&sha[..2])
        .join(&sha);
    std::fs::write(&object_path, b"\x00bad").unwrap();
    let failed_out = harness.out("pins-fail.zip");
    let error = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&failed_out))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(
        harness.engine.pins().is_empty(),
        "failure must release pins (local-daemon spec)"
    );

    // Cleanup is not permanently blocked: with no pins and no references, the
    // object store GC can now delete the object.
    let removed = harness.engine.objects().gc(&HashSet::new(), 0).unwrap();
    assert!(removed >= 1, "GC must run after the pin is released");
    assert!(!harness.engine.objects().has(&sha));
}

// ---------------------------------------------------------------------------
// 4.2 bounded-memory probe (child process keeps the measurement honest)
// ---------------------------------------------------------------------------

#[test]
fn large_object_export_keeps_memory_bounded() {
    let dir = tempdir().unwrap();
    let exe = std::env::current_exe().expect("current test binary");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "backup::tests::memory_probe_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("GRAIN_BACKUP_MEMORY_PROBE", "1")
        .env("GRAIN_BACKUP_MEMORY_PROBE_DIR", dir.path())
        .output()
        .expect("spawn memory probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "memory probe failed\nstdout: {stdout}\nstderr: {stderr}"
    );
    let line = stdout
        .lines()
        .find(|line| line.contains("GRAIN_MEMORY_PROBE before="))
        .and_then(|line| {
            line.find("GRAIN_MEMORY_PROBE before=")
                .map(|at| &line[at..])
        })
        .unwrap_or_else(|| panic!("probe output missing\nstdout: {stdout}\nstderr: {stderr}"));
    let before = probe_value(line, "before");
    let after = probe_value(line, "after");
    let bytes = probe_value(line, "bytes");
    println!(
        "GRAIN_BACKUP_MEMORY peakBefore={before} peakAfter={after} objectBytes={bytes} \
         delta={}",
        after.saturating_sub(before)
    );
    assert!(bytes >= 50 * 1024 * 1024);
    assert!(
        after.saturating_sub(before) < 24 * 1024 * 1024,
        "export must stream a 50 MiB object with bounded memory (peak {before} -> {after})"
    );
}

fn probe_value(line: &str, key: &str) -> u64 {
    line.split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("missing {key} in {line}"))
        .parse()
        .unwrap()
}

/// Child half of [`large_object_export_keeps_memory_bounded`]: run in a fresh
/// process so the peak working set is not polluted by other tests.
#[test]
fn memory_probe_child() {
    let Ok(enabled) = std::env::var("GRAIN_BACKUP_MEMORY_PROBE") else {
        return;
    };
    if enabled != "1" {
        return;
    }
    let root = PathBuf::from(std::env::var_os("GRAIN_BACKUP_MEMORY_PROBE_DIR").expect("probe dir"));
    let data = DataDir::resolve_with(Some(&root), None, None).unwrap();
    let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
    engine.set_lifecycle(HealthState::Ready);

    let total = 50u64 * 1024 * 1024;
    let (sha, size) = write_streamed_object(&engine, total);
    engine
        .authority()
        .upsert_file(&FileRecord {
            path: "notes/big.md".to_string(),
            domain: Domain::Notes,
            sha256: sha,
            size,
            written_by: "ai".to_string(),
            written_at: "2026-01-01T00:00:00.000Z".to_string(),
        })
        .unwrap();
    let before = peak_memory_bytes().expect("peak memory probe");
    let out = root.join("big.zip");
    let result = engine
        .export_backup(&BackupExportRequest::new(&out))
        .expect("50 MiB export");
    let after = peak_memory_bytes().expect("peak memory probe");
    assert_eq!(result.bytes, size);
    println!("GRAIN_MEMORY_PROBE before={before} after={after} bytes={size}");
}

fn write_streamed_object(engine: &Engine, total: u64) -> (String, u64) {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    // Write to a temp file while hashing so the probe's own setup never buffers
    // the whole 50 MiB object (a residual `Vec` could be reused by the allocator
    // and mask an unbounded export read).
    let temp = engine.data_dir().root().join("big-object.tmp");
    let mut file = std::fs::File::create(&temp).unwrap();
    // Object encoding: one-byte raw header + payload.
    file.write_all(&[0u8]).unwrap();
    let mut remaining = total;
    let mut seed = 0u64;
    while remaining > 0 {
        let take = remaining.min(chunk.len() as u64) as usize;
        for (index, byte) in chunk[..take].iter_mut().enumerate() {
            *byte = ((seed as usize * 31 + index * 7 + 11) % 251) as u8;
        }
        hasher.update(&chunk[..take]);
        file.write_all(&chunk[..take]).unwrap();
        remaining -= take as u64;
        seed += 1;
    }
    file.sync_all().unwrap();
    drop(file);
    let sha = hex::encode(hasher.finalize());
    let object_path = engine.data_dir().objects_dir().join(&sha[..2]).join(&sha);
    std::fs::create_dir_all(object_path.parent().unwrap()).unwrap();
    std::fs::rename(&temp, &object_path).unwrap();
    (sha, total)
}

fn peak_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: the struct is fully initialized (zeroed + cb) and lives for
        // the duration of the call; the current-process pseudo handle is valid.
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        if ok == 0 {
            None
        } else {
            Some(counters.PeakWorkingSetSize as u64)
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

// ---------------------------------------------------------------------------
// Misc invariants
// ---------------------------------------------------------------------------

#[test]
fn result_reports_counts_bytes_and_no_parts_for_a_single_package() {
    let harness = engine();
    seed_corpus(&harness);
    let out = harness.out("result.zip");
    let result = export(&harness, &request(&out));
    assert_eq!(result.counts.notes, 2);
    assert_eq!(result.counts.secrets, 3); // secret row + vault meta + wrap
    assert_eq!(result.counts.files, 5);
    assert_eq!(
        result.bytes,
        (b"note A body".len()
            + b"note B body".len()
            + b"secret ciphertext bytes".len()
            + br#"{"v":1,"vaultId":"ab"}"#.len()
            + b"wrapped dek bytes".len()) as u64
    );
    assert!(result.parts.is_none());
    assert_eq!(result.skipped, 0);
    assert!(result.created_at.len() >= 20);
}

#[test]
fn object_store_pins_api_is_shared_with_the_engine() {
    let harness = engine();
    let sha = harness.engine.objects().put(b"shared pin").unwrap();
    let guard = harness.engine.pins().pin(vec![sha.clone()]);
    assert!(harness.engine.objects().pins().contains(&sha));
    assert_eq!(harness.engine.pins().len(), 1);
    guard.release();
    assert!(harness.engine.pins().is_empty());
}

#[test]
fn snapshot_rejects_malformed_authority_rows() {
    let harness = engine();
    harness
        .engine
        .authority()
        .upsert_file(&FileRecord {
            path: "../escape.md".to_string(),
            domain: Domain::Notes,
            sha256: "a".repeat(64),
            size: 1,
            written_by: "ai".to_string(),
            written_at: "2026-01-01T00:00:00.000Z".to_string(),
        })
        .unwrap();
    let error = harness.engine.backup_snapshot().unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert!(harness.engine.pins().is_empty());
}

#[test]
fn split_manifest_parts_are_sorted_and_use_zero_padded_names() {
    let parts = vec![
        BackupPart {
            name: "part-0002.zip".to_string(),
            bytes: 2,
            sha256: "b".repeat(64),
        },
        BackupPart {
            name: "part-0001.zip".to_string(),
            bytes: 1,
            sha256: "a".repeat(64),
        },
    ];
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let snapshot = harness.engine.backup_snapshot().unwrap();
    let bytes = manifest::build_split_manifest(&snapshot, &parts).unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["parts"][0]["name"], json!("part-0001.zip"));
    assert_eq!(json["parts"][1]["name"], json!("part-0002.zip"));
}

#[test]
fn empty_data_directory_exports_manifest_and_authority() {
    let harness = engine();
    let out = harness.out("empty.zip");
    let result = export(&harness, &request(&out));
    assert_eq!(result.counts.files, 0);
    assert_eq!(result.bytes, 0);
    assert_eq!(result.skipped, 0);
    let archive = read_archive(&out);
    assert_eq!(
        archive.names(),
        vec![
            AUTHORITY_FILE_NAME.to_string(),
            MANIFEST_FILE_NAME.to_string()
        ]
    );
    let manifest = archive.json(MANIFEST_FILE_NAME);
    assert_eq!(manifest["counts"]["notes"], json!(0));
    assert_eq!(manifest["counts"]["secrets"], json!(0));
    assert!(manifest["files"].as_array().unwrap().is_empty());
    let authority = archive.json(AUTHORITY_FILE_NAME);
    assert!(authority["records"].as_array().unwrap().is_empty());
}

#[test]
fn internal_reason_constants_are_stable() {
    // Shipped in messages/context; the acceptance doc records these values.
    assert_eq!(PART_OVERFLOW_REASON, "part_overflow");
    assert_eq!(TARGET_EXISTS_REASON, "target_exists");
    assert_eq!(SIZE_LIMIT_REASON, "size_limit");
    assert_eq!(super::BACKUP_TARGET_REASON, "backup_target");
    assert_eq!(super::BACKUP_PLAN_REASON, "backup_plan");
    assert_eq!(super::BACKUP_WRITE_REASON, "backup_write");
    assert_eq!(super::BACKUP_ZIP_REASON, "backup_zip");
    assert_eq!(super::CLEANUP_FAILED_REASON, "cleanup_failed");
    assert_eq!(super::MAINTENANCE_REASON, "maintenance");
}

// ---------------------------------------------------------------------------
// W3: the 8 MiB manifest cap is user-visible at the export boundary
// ---------------------------------------------------------------------------

/// Single package: 20000 long-path content files make `manifest.json` exceed the
/// 8 MiB cap **before any write** → `E_INVALID size_limit`, no target, no temp.
#[test]
fn single_package_manifest_over_8mib_is_zero_write_size_limit() {
    let harness = engine();
    let long_segment = "n".repeat(340);
    let entries: Vec<SnapshotEntry> = (0..20_000)
        .map(|index| synthetic_entry(&format!("notes/{long_segment}/{index:05}.md"), 10))
        .collect();
    let snapshot = synthetic_snapshot(&harness, entries, Vec::new());
    let out = harness.out("manifest-over-limit.zip");
    let error = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap_err();
    assert_size_limit(&error, "manifest > 8 MiB");
    assert!(!out.exists(), "size_limit must not create the target");
    assert!(
        !harness.output_dir().exists(),
        "size_limit must not create the output directory"
    );
    assert_no_temp_files(&harness.output_dir());
}

/// Split package: if `backup.json` is found over the cap only after the volumes
/// were written, the already-written volumes must be removed again (no half
/// package, no temp files) — the mid-write cleanup branch.
#[test]
fn split_backup_json_over_limit_cleans_written_volumes() {
    let harness = engine();
    for index in 0..8 {
        add_note(
            &harness,
            &format!("notes/split-limit/{index}.md"),
            &vec![b'q'; 200 * 1024],
        );
    }
    let out = harness.out("split-limit-dir");
    let guard = super::limits::test_cap::override_cap(BACKUP_FILE_NAME, 512);
    let error = harness
        .engine
        .export_backup(&request(&out).with_part_max_bytes(1024 * 1024))
        .unwrap_err();
    drop(guard);
    assert_size_limit(&error, "backup.json > cap after volumes were written");
    assert!(
        !out.exists(),
        "a half split package must be removed (volumes, manifest and directory)"
    );
    // The parent output directory may be created by `create_dir_all`; only the
    // package directory itself (and its temp files) must be gone.
    assert_no_temp_files(&harness.output_dir());
}

// ---------------------------------------------------------------------------
// W4/S-2: backup reason set is single-sourced and matches docs/architecture.md
// §7.5 in both directions (documented-but-unimplemented also fails)
// ---------------------------------------------------------------------------

/// All `const *_REASON: &str = "..."` definitions in a source file, regardless of
/// visibility (private consts included, S-2).
fn reason_constants(source: &str) -> Vec<String> {
    let mut constants = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let Some(after_const) = trimmed.find("const ") else {
            continue;
        };
        let Some((name, value)) = trimmed[after_const..].split_once(": &str = \"") else {
            continue;
        };
        let name = name.trim();
        if !name.ends_with("_REASON") {
            continue;
        }
        if let Some(value) = value.strip_suffix("\";") {
            constants.push(value.to_string());
        }
    }
    constants
}

/// Inline literals passed to `io_reason("...")` / `with_reason("...")`; any new
/// literal must be registered in [`super::REASONS`] instead.
fn inline_reason_literals(source: &str) -> Vec<String> {
    let mut literals = Vec::new();
    for needle in ["io_reason(\"", "with_reason(\""] {
        let mut rest = source;
        while let Some(index) = rest.find(needle) {
            let after = &rest[index + needle.len()..];
            let Some(end) = after.find('"') else { break };
            literals.push(after[..end].to_string());
            rest = &after[end + 1..];
        }
    }
    literals
}

/// Extract the reason tokens documented in the §7.5 backup paragraph: every
/// backticked span split on `|` (and after a trailing `data.context.reason:`),
/// keeping only snake_case tokens (`chmod`/`mkdir` are the platform-level
/// pass-through reasons documented by the following sentence).
fn documented_reason_set(paragraph: &str) -> BTreeSet<String> {
    let mut reasons = BTreeSet::new();
    let mut rest = paragraph;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        let span = &after[..end];
        rest = &after[end + 1..];
        for part in span.split('|') {
            let token = part.rsplit(':').next().unwrap_or(part).trim();
            let snake_case = token.len() >= 3
                && token.starts_with(|ch: char| ch.is_ascii_lowercase())
                && token
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_');
            if snake_case {
                reasons.insert(token.to_string());
            }
        }
    }
    reasons
}

#[test]
fn backup_reason_set_matches_architecture() {
    const ARCHITECTURE: &str = include_str!("../../../../docs/architecture.md");
    let errors = doc_section(ARCHITECTURE, "### 7.5 错误码", "### 7.6");
    let backup_paragraph = doc_section(
        ARCHITECTURE,
        "- 备份导出（`backup.*`）",
        "- 备份导入（`backup.import`）",
    );
    assert!(
        errors.contains("- 备份导出（`backup.*`）"),
        "§7.5 must keep the backup reason paragraph"
    );

    // Registered set: every reason appears in the §7.5 paragraph and is unique.
    let mut implemented: BTreeSet<String> = BTreeSet::new();
    for reason in super::REASONS {
        assert!(
            backup_paragraph.contains(reason),
            "docs/architecture.md §7.5 备份段未记录 reason {reason}"
        );
        assert!(
            implemented.insert((*reason).to_string()),
            "REASONS 重复登记 {reason}"
        );
    }
    for shared in [
        crate::platform::DIR_FSYNC_FAILED_REASON,
        crate::storage::quota::DISK_FULL_REASON,
        super::MAINTENANCE_REASON,
    ] {
        assert!(
            super::REASONS.contains(&shared),
            "REASONS 缺少共享 reason {shared}"
        );
    }

    // S-2 reverse direction: the documented set must equal the implemented set.
    // `chmod`/`mkdir` are platform-level pass-through reasons covered by the
    // paragraph's generic sentence, not backup-owned reasons.
    let mut documented = documented_reason_set(backup_paragraph);
    assert!(
        documented.remove("chmod") && documented.remove("mkdir"),
        "§7.5 备份段必须保留平台级 reason 的通用说明（chmod/mkdir）"
    );
    assert_eq!(
        documented, implemented,
        "§7.5 备份段与 backup::REASONS 必须双向一致（文档多出未实现或实现多出未文档化都失败）"
    );

    // Every `const *_REASON` (any visibility) and every inline reason literal in
    // the backup module belongs to the single source set.
    let mut defined = HashSet::new();
    for (name, source) in [
        ("mod.rs", include_str!("mod.rs")),
        ("export.rs", include_str!("export.rs")),
        ("limits.rs", include_str!("limits.rs")),
        ("manifest.rs", include_str!("manifest.rs")),
        ("plan.rs", include_str!("plan.rs")),
        ("snapshot.rs", include_str!("snapshot.rs")),
        ("zip_writer.rs", include_str!("zip_writer.rs")),
    ] {
        for value in reason_constants(source) {
            assert!(
                super::REASONS.contains(&value.as_str()),
                "{name} 定义/使用了未登记到 REASONS 的 reason `{value}`"
            );
            assert!(
                defined.insert(value.clone()),
                "reason `{value}` 重复定义（{name}）"
            );
        }
        for literal in inline_reason_literals(source) {
            assert!(
                super::REASONS.contains(&literal.as_str()),
                "{name} 内联了未登记到 REASONS 的 reason `{literal}`"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// W5: export-boundary errors never expose absolute host paths
// ---------------------------------------------------------------------------

#[test]
fn boundary_errors_hide_absolute_host_paths_and_keep_reasons() {
    // Both an absolute Unix and an absolute Windows example must never survive.
    let fake_unix = "/home/operator/grain/out/backup.zip";
    let fake_windows = r"C:\Users\operator\grain\out\backup.zip";
    for (reason, action) in [
        ("replace_failed", "替换输出文件"),
        ("remove_failed", "删除旧分包"),
        ("chmod", "设置输出权限"),
        ("mkdir", "创建输出目录"),
        ("permissions_not_private", "校验输出权限"),
        ("dir_fsync_failed", "持久化输出目录"),
        ("disk_full", "写入输出文件"),
    ] {
        let inner = GrainError::io_reason(
            reason,
            format!("底层错误：{fake_unix} / {fake_windows}: 访问被拒绝"),
        );
        let sanitized = super::export::boundary_error_for_test(action, inner);
        assert_eq!(sanitized.code, ErrorCode::Io, "{reason}");
        assert_eq!(sanitized.reason(), Some(reason), "{reason}");
        for path in [fake_unix, fake_windows] {
            assert!(
                !sanitized.message.contains(path),
                "reason `{reason}` 的错误消息泄漏绝对路径：{sanitized}"
            );
        }
        assert!(
            !sanitized.message.contains("operator"),
            "reason `{reason}` 的错误消息泄漏用户名：{sanitized}"
        );
        assert!(
            sanitized.message.contains(action),
            "错误消息必须说明动作：{sanitized}"
        );
    }
}

/// S7: the content roots themselves (`notes/`, `secrets/`) are checked with
/// `symlink_metadata`; a symlinked root is never traversed and counts as one
/// `skipped` entry (same rule as nested entries). Unix-only because creating
/// symlinks on Windows requires privileges (recorded as unverified for Windows).
#[cfg(unix)]
#[test]
fn symlinked_content_roots_are_not_followed_and_are_counted() {
    use std::os::unix::fs::symlink;

    let harness = engine();
    add_note(&harness, "notes/registered.md", b"registered");
    let outside = harness.root().join("outside-content");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("leak.md"), b"outside bytes").unwrap();

    let data_dir = harness.engine.data_dir();
    let notes_dir = data_dir.notes_dir();
    if notes_dir.exists() {
        std::fs::remove_dir_all(&notes_dir).unwrap();
    }
    symlink(&outside, &notes_dir).unwrap();
    let secrets_dir = data_dir.secrets_dir();
    if secrets_dir.exists() {
        std::fs::remove_dir_all(&secrets_dir).unwrap();
    }
    symlink(&outside, &secrets_dir).unwrap();

    let snapshot = harness.engine.backup_snapshot().unwrap();
    assert_eq!(
        snapshot.skipped, 2,
        "each symlinked content root must be excluded and counted once"
    );
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].path, "notes/registered.md");

    let out = harness.out("symlink-root.zip");
    let result = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap();
    assert_eq!(result.skipped, 2);
    let archive = read_archive(&out);
    assert!(
        !archive.names().iter().any(|name| name.contains("leak")),
        "bytes from a symlinked content root must never be packaged: {:?}",
        archive.names()
    );
}
/// Real call-path injection: the platform layer fails the atomic replacement with
/// a genuine path-bearing `replace_failed` error; the export must surface the
/// sanitized message, remove the temp file and not create/replace the target.
#[test]
fn replace_failure_is_sanitized_and_leaves_no_partial_output() {
    let harness = engine();
    add_note(&harness, "notes/a.md", b"a");
    let out = harness.out("replace-faiI.zip");
    crate::platform::fail_next_replace();
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert_eq!(error.reason(), Some("replace_failed"), "{error}");
    let root = harness.root().to_string_lossy().into_owned();
    assert!(
        !error.message.contains(&root),
        "replace failure leaks the data dir: {error}"
    );
    assert!(
        !error.message.contains(&out.to_string_lossy().into_owned()),
        "replace failure leaks the absolute output path: {error}"
    );
    assert!(
        !out.exists(),
        "failed replacement must not create the target"
    );
    assert_no_temp_files(&harness.output_dir());
}

// ---------------------------------------------------------------------------
// W-1: a failed `--yes` re-export must not destroy the previous package
// ---------------------------------------------------------------------------

fn split_package_snapshot(dir: &Path) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let backup = std::fs::read(dir.join(BACKUP_FILE_NAME)).expect("old backup.json");
    let mut parts = Vec::new();
    for name in dir_file_names(dir) {
        if name.starts_with("part-") && name.ends_with(".zip") {
            let bytes = std::fs::read(dir.join(&name)).expect("old part bytes");
            parts.push((name, bytes));
        }
    }
    (backup, parts)
}

fn assert_no_export_residue(dir: &Path) {
    for name in dir_file_names(dir) {
        assert!(
            !name.contains(".tmp-") && !name.contains(".prev-"),
            "export residue left behind in {}: {name}",
            dir.display()
        );
    }
}

/// The previous split package must stay readable from its old `backup.json`:
/// unchanged manifest bytes, unchanged volume bytes, and every content entry
/// still hashes to what the old manifest records.
fn assert_previous_split_package_intact(dir: &Path, backup: &[u8], parts: &[(String, Vec<u8>)]) {
    assert_eq!(
        std::fs::read(dir.join(BACKUP_FILE_NAME)).expect("old backup.json still present"),
        backup,
        "a failed --yes re-export must keep the previous backup.json byte-identical"
    );
    let document: Value = serde_json::from_slice(backup).expect("old backup.json JSON");
    let documented_parts = document["parts"].as_array().expect("old parts[]");
    assert_eq!(documented_parts.len(), parts.len());
    let files: BTreeMap<&str, &str> = document["files"]
        .as_array()
        .expect("old files[]")
        .iter()
        .map(|file| {
            (
                file["path"].as_str().expect("path"),
                file["sha256"].as_str().expect("sha256"),
            )
        })
        .collect();
    let mut packaged: BTreeSet<String> = BTreeSet::new();
    for (name, bytes) in parts {
        let path = dir.join(name);
        assert!(
            path.exists(),
            "previous volume {name} must still exist after the failed re-export"
        );
        assert_eq!(
            std::fs::read(&path).expect("old volume bytes"),
            *bytes,
            "previous volume {name} must be byte-identical"
        );
        let recorded = documented_parts
            .iter()
            .find(|part| part["name"] == json!(name))
            .unwrap_or_else(|| panic!("old parts[] missing {name}"));
        assert_eq!(recorded["bytes"].as_u64().unwrap(), bytes.len() as u64);
        assert_eq!(recorded["sha256"].as_str().unwrap(), sha256_hex(bytes));
        // The volume still opens and every content entry matches old files[].
        for entry in read_archive_bytes(bytes).entries {
            if entry.name == AUTHORITY_FILE_NAME {
                continue;
            }
            let expected = files
                .get(entry.name.as_str())
                .unwrap_or_else(|| panic!("old files[] missing {}", entry.name));
            assert_eq!(
                &sha256_hex(&entry.data),
                expected,
                "{} bytes changed",
                entry.name
            );
            packaged.insert(entry.name);
        }
    }
    let expected: BTreeSet<String> = files.keys().map(|path| (*path).to_string()).collect();
    assert_eq!(packaged, expected);
    assert_no_export_residue(dir);
}

fn seed_two_volume_package(harness: &Harness) -> PathBuf {
    for index in 0..6 {
        add_note(
            harness,
            &format!("notes/w1/{index}.md"),
            &vec![b'w'; 300 * 1024],
        );
    }
    let out = harness.out("w1-package");
    let result = export(harness, &request(&out).with_part_max_bytes(1024 * 1024));
    assert_eq!(
        result.parts.as_ref().expect("split parts").len(),
        2,
        "regression needs a two-volume previous package"
    );
    out
}

fn corrupt_first_object(harness: &Harness) {
    let sha = harness
        .engine
        .authority()
        .files()
        .expect("authority rows")
        .first()
        .expect("at least one object row")
        .sha256
        .clone();
    let object_path = harness
        .root()
        .join(".grain/authority/objects")
        .join(&sha[..2])
        .join(&sha);
    let mut bytes = std::fs::read(&object_path).expect("object bytes");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&object_path, bytes).expect("tamper object");
}

#[test]
fn failed_yes_reexport_keeps_previous_split_package_on_object_corruption() {
    let harness = engine();
    let out = seed_two_volume_package(&harness);
    let (backup, parts) = split_package_snapshot(&out);
    corrupt_first_object(&harness);
    let error = harness
        .engine
        .export_backup(
            &request(&out)
                .with_part_max_bytes(1024 * 1024)
                .with_confirm(true),
        )
        .unwrap_err();
    assert_eq!(error.reason(), Some(OBJECT_INTEGRITY_REASON), "{error}");
    assert_previous_split_package_intact(&out, &backup, &parts);
}

#[test]
fn failed_yes_reexport_keeps_previous_split_package_on_replace_failure() {
    let harness = engine();
    let out = seed_two_volume_package(&harness);
    let (backup, parts) = split_package_snapshot(&out);
    crate::platform::fail_next_replace();
    let error = harness
        .engine
        .export_backup(
            &request(&out)
                .with_part_max_bytes(1024 * 1024)
                .with_confirm(true),
        )
        .unwrap_err();
    assert_eq!(error.reason(), Some("replace_failed"), "{error}");
    assert_previous_split_package_intact(&out, &backup, &parts);
}

#[test]
fn mid_publish_failure_restores_previous_split_package() {
    let harness = engine();
    let out = seed_two_volume_package(&harness);
    let (backup, parts) = split_package_snapshot(&out);
    // Two old volumes are moved aside, the first new volume is published, then
    // the second publish fails: the rollback must restore both old volumes and
    // keep the previous manifest.
    crate::platform::fail_replace_after(3);
    let error = harness
        .engine
        .export_backup(
            &request(&out)
                .with_part_max_bytes(1024 * 1024)
                .with_confirm(true),
        )
        .unwrap_err();
    assert_eq!(error.reason(), Some("replace_failed"), "{error}");
    assert_previous_split_package_intact(&out, &backup, &parts);
}

#[test]
fn failed_yes_single_reexport_keeps_previous_target_bytes() {
    let harness = engine();
    add_note(&harness, "notes/w1-single.md", &vec![b's'; 4096]);
    let out = harness.out("w1-single.zip");
    export(&harness, &request(&out));
    let before = std::fs::read(&out).expect("previous package bytes");
    corrupt_first_object(&harness);
    let error = harness
        .engine
        .export_backup(&request(&out).with_confirm(true))
        .unwrap_err();
    assert_eq!(error.reason(), Some(OBJECT_INTEGRITY_REASON), "{error}");
    assert_eq!(
        std::fs::read(&out).expect("target still present"),
        before,
        "a failed --yes single-package re-export must keep the previous target bytes"
    );
    assert_no_export_residue(&harness.output_dir());

    // A replacement failure (before any target change) keeps the target too.
    let replace_harness = engine();
    add_note(&replace_harness, "notes/w1-single.md", &vec![b's'; 4096]);
    let replace_out = replace_harness.out("w1-single.zip");
    export(&replace_harness, &request(&replace_out));
    let replace_before = std::fs::read(&replace_out).expect("previous package bytes");
    crate::platform::fail_next_replace();
    let error = replace_harness
        .engine
        .export_backup(&request(&replace_out).with_confirm(true))
        .unwrap_err();
    assert_eq!(error.reason(), Some("replace_failed"), "{error}");
    assert_eq!(
        std::fs::read(&replace_out).expect("target still present"),
        replace_before
    );
    assert_no_export_residue(&replace_harness.output_dir());
}

// ---------------------------------------------------------------------------
// W-2: temporary-output permission failures are sanitized
// ---------------------------------------------------------------------------

#[test]
fn temporary_output_permission_failure_is_sanitized() {
    let harness = engine();
    add_note(&harness, "notes/w2.md", b"w2");
    let out = harness.out("w2-perms.zip");
    crate::platform::fail_next_private_perms();
    let error = harness.engine.export_backup(&request(&out)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error}");
    assert_eq!(error.reason(), Some("chmod"), "{error}");
    assert!(
        error.message.contains("设置临时输出权限"),
        "temporary-output permission failure must name the action: {error}"
    );
    let root = harness.root().to_string_lossy().into_owned();
    assert!(
        !error.message.contains(&root),
        "permission failure leaks the data dir (W-2): {error}"
    );
    assert!(
        !error.message.contains(&out.to_string_lossy().into_owned()),
        "permission failure leaks the absolute output path (W-2): {error}"
    );
    assert!(!out.exists(), "failed export must not create the target");
    assert_no_export_residue(&harness.output_dir());
}

// ---------------------------------------------------------------------------
// POST-VERIFY WARNING-1: a double fault (publish failed AND rollback replace
// failed) must keep the moved-aside `.prev-*` copy so the old bytes survive.
// ---------------------------------------------------------------------------

#[test]
fn double_fault_rollback_keeps_previous_volume_copy_for_manual_recovery() {
    let harness = engine();
    let out = seed_two_volume_package(&harness);
    let (backup, parts) = split_package_snapshot(&out);
    // Replace-call sequence for the --yes re-export:
    //   1 old part1 -> .prev, 2 old part2 -> .prev,
    //   3 publish new part1, 4 publish new part2  <- fails,
    //   5 restore old part1 <- fails (double fault), 6 restore old part2 succeeds.
    crate::platform::fail_replace_on_calls(&[4, 5]);
    let error = harness
        .engine
        .export_backup(
            &request(&out)
                .with_part_max_bytes(1024 * 1024)
                .with_confirm(true),
        )
        .unwrap_err();
    assert_eq!(error.reason(), Some("replace_failed"), "{error}");
    assert!(
        error.message.contains("无法自动恢复") && error.message.contains(".prev-"),
        "the error must explain the kept .prev-* copies: {error}"
    );
    let root = harness.root().to_string_lossy().into_owned();
    assert!(
        !error.message.contains(&root)
            && !error.message.contains(&out.to_string_lossy().into_owned()),
        "double-fault error leaks an absolute path: {error}"
    );

    // The previous manifest is untouched.
    assert_eq!(
        std::fs::read(out.join(BACKUP_FILE_NAME)).expect("old backup.json"),
        backup
    );
    // The volume that could not be restored back to its final name is still
    // recoverable from its .prev-* copy (byte-identical to the old volume).
    let names = dir_file_names(&out);
    let prev_names: Vec<&String> = names
        .iter()
        .filter(|name| name.contains(".prev-"))
        .collect();
    assert_eq!(
        prev_names.len(),
        1,
        "exactly one unrestored .prev-* copy must be kept: {names:?}"
    );
    let kept = std::fs::read(out.join(prev_names[0])).expect("kept prev copy");
    let old_document: Value = serde_json::from_slice(&backup).expect("old backup.json JSON");
    let recorded = &old_document["parts"].as_array().expect("old parts[]")[0];
    assert_eq!(recorded["bytes"].as_u64().unwrap(), kept.len() as u64);
    assert_eq!(recorded["sha256"].as_str().unwrap(), sha256_hex(&kept));
    // The other old volume was restored to its final name unchanged.
    let second = &parts[1];
    assert_eq!(
        std::fs::read(out.join(&second.0)).expect("restored volume"),
        second.1
    );
    // No temp residue besides the intentionally kept .prev-* copy.
    for name in &names {
        assert!(!name.contains(".tmp-"), "unexpected temp residue: {name}");
    }
}

// ---------------------------------------------------------------------------
// POST-VERIFY WARNING-2: a symlinked `secrets/` root must never let the export
// read the `.vault` of the link target (bytes outside the data directory).
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn symlinked_secrets_root_does_not_leak_external_vault_bytes() {
    use std::os::unix::fs::symlink;

    let harness = engine();
    add_note(&harness, "notes/registered.md", b"registered");
    let outside = harness.root().join("outside-secrets");
    std::fs::create_dir_all(outside.join(".vault")).unwrap();
    std::fs::write(
        outside.join(".vault/meta.json"),
        br#"{"v":1,"vaultId":"outside"}"#,
    )
    .unwrap();
    std::fs::write(outside.join(".vault/leak.bin"), b"outside secret bytes").unwrap();
    std::fs::write(outside.join("leak.md"), b"outside secret note").unwrap();

    let data_dir = harness.engine.data_dir();
    let secrets_dir = data_dir.secrets_dir();
    if secrets_dir.exists() {
        std::fs::remove_dir_all(&secrets_dir).unwrap();
    }
    symlink(&outside, &secrets_dir).unwrap();

    let snapshot = harness.engine.backup_snapshot().unwrap();
    assert_eq!(
        snapshot.skipped, 1,
        "a symlinked secrets/ root counts once and its whole subtree is excluded"
    );
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].path, "notes/registered.md");

    let out = harness.out("secrets-symlink.zip");
    let result = harness
        .engine
        .export_backup_from_snapshot(snapshot, &request(&out))
        .unwrap();
    assert_eq!(result.skipped, 1);
    let archive = read_archive(&out);
    assert!(
        !archive.names().iter().any(|name| name.contains(".vault")),
        "external .vault bytes must never be packaged: {:?}",
        archive.names()
    );
    assert!(
        !archive.names().iter().any(|name| name.contains("leak")),
        "bytes from a symlinked secrets/ root must never be packaged: {:?}",
        archive.names()
    );
}
