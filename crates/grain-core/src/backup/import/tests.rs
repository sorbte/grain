//! Tests for the backup package reader (`p2-backup-restore` tasks 2.1–2.4).
//!
//! Every test uses a temporary directory (`AGENTS.md` §6); nothing touches the
//! operator's data directory. Malicious/corrupt packages are built directly
//! with the `zip` crate (zip-slip, symlink entries, bad hashes, ...); valid
//! fixtures are produced both from the shared manifest types and from the real
//! exporter, proving the writer and reader agree on the format.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use crate::authority::FileRecord;
use crate::backup::manifest::{
    AuthorityFile, AuthorityRecord, ManifestCounts, ManifestFile, SingleManifest, SplitManifest,
};
use crate::backup::{
    BackupExportRequest, BackupPackage, ExtractedPackage, ImportLimits, PackageKind,
    AUTHORITY_FILE_NAME, BACKUP_FILE_NAME, CURATION_PENDING_FILE_NAME, IMPORT_PARAM_FIELDS,
    IMPORT_RESULT_FIELDS, JOURNAL_FILE_NAME, MANIFEST_FILE_NAME, MANIFEST_KIND, MANIFEST_VERSION,
    MAX_CONTENT_FILES, MAX_CONTENT_FILE_BYTES, RECOVERED_AUTHORITY_FIELD, RESTORE_SITE_DIR_NAME,
};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::{ErrorCode, GrainError};
use crate::layout::DataDir;
use crate::types::{Domain, HealthState};

use super::extract::{collect_extracted_paths, verify_extracted_set};
use super::{AUTHORITY_CORRUPT_PREFIX, REASONS};

// ---------------------------------------------------------------------------
// Fixtures: valid package builders (shared manifest types + real exporter)
// ---------------------------------------------------------------------------

const BACKUP_ID: &str = "0123456789abcdef0123456789abcdef";
const CREATED_AT: &str = "2026-12-08T00:00:00.000Z";
const MIB: u64 = 1024 * 1024;

fn big_limits() -> ImportLimits {
    ImportLimits::new(128 * 1024 * MIB, 2 * 1024 * MIB, 64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn manifest_files(files: &[(String, Vec<u8>)]) -> Vec<ManifestFile> {
    let mut out: Vec<ManifestFile> = files
        .iter()
        .map(|(path, bytes)| ManifestFile {
            path: path.clone(),
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
        })
        .collect();
    out.sort_by(|left, right| left.path.cmp(&right.path));
    out
}

fn valid_single_manifest(files: &[(String, Vec<u8>)]) -> SingleManifest {
    let files = manifest_files(files);
    let notes = files
        .iter()
        .filter(|file| file.path.starts_with("notes/"))
        .count() as u64;
    let total = files.len() as u64;
    SingleManifest {
        kind: MANIFEST_KIND.to_string(),
        v: MANIFEST_VERSION,
        backup_id: BACKUP_ID.to_string(),
        created_at: CREATED_AT.to_string(),
        counts: ManifestCounts {
            notes,
            secrets: total - notes,
            files: None,
        },
        files,
    }
}

fn valid_split_manifest(files: &[(String, Vec<u8>)]) -> SplitManifest {
    let files = manifest_files(files);
    let notes = files
        .iter()
        .filter(|file| file.path.starts_with("notes/"))
        .count() as u64;
    let total = files.len() as u64;
    SplitManifest {
        kind: MANIFEST_KIND.to_string(),
        v: MANIFEST_VERSION,
        backup_id: BACKUP_ID.to_string(),
        created_at: CREATED_AT.to_string(),
        counts: ManifestCounts {
            notes,
            secrets: total - notes,
            files: Some(total),
        },
        files,
        parts: Vec::new(),
    }
}

fn valid_authority(files: &[(String, Vec<u8>)]) -> AuthorityFile {
    let mut records: Vec<AuthorityRecord> = files
        .iter()
        .filter(|(path, _)| !path.starts_with("secrets/.vault/"))
        .map(|(path, bytes)| AuthorityRecord {
            path: path.clone(),
            domain: if path.starts_with("notes/") {
                Domain::Notes
            } else {
                Domain::Secrets
            },
            sha256: sha256_hex(bytes),
            size: bytes.len() as u64,
            written_by: "kb_store".to_string(),
            written_at: CREATED_AT.to_string(),
        })
        .collect();
    records.sort_by(|left, right| left.path.cmp(&right.path));
    AuthorityFile { v: 1, records }
}

/// One raw zip entry used by the hostile-package builders.
enum ZipEntry<'a> {
    File(&'a str, &'a [u8]),
    Symlink(&'a str, &'a str),
    Dir(&'a str),
}

fn write_zip_mixed(path: &Path, entries: &[ZipEntry<'_>]) {
    let file = fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for entry in entries {
        match entry {
            ZipEntry::File(name, bytes) => {
                zip.start_file(*name, options).unwrap();
                zip.write_all(bytes).unwrap();
            }
            ZipEntry::Symlink(name, target) => {
                zip.add_symlink(*name, *target, options).unwrap();
            }
            ZipEntry::Dir(name) => {
                zip.add_directory(*name, options).unwrap();
            }
        }
    }
    zip.finish().unwrap();
}

fn write_zip(path: &Path, entries: &[(String, Vec<u8>)]) {
    let refs: Vec<ZipEntry<'_>> = entries
        .iter()
        .map(|(name, bytes)| ZipEntry::File(name.as_str(), bytes.as_slice()))
        .collect();
    write_zip_mixed(path, &refs);
}

fn read_zip(path: &Path) -> Vec<(String, Vec<u8>)> {
    let file = fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().to_string();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.push((name, bytes));
    }
    entries
}

fn valid_single_entries(files: &[(String, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
    let mut entries = files.to_vec();
    entries.push((
        AUTHORITY_FILE_NAME.to_string(),
        serde_json::to_vec(&valid_authority(files)).unwrap(),
    ));
    entries.push((
        MANIFEST_FILE_NAME.to_string(),
        serde_json::to_vec(&valid_single_manifest(files)).unwrap(),
    ));
    entries
}

fn build_single(dir: &Path, name: &str, files: &[(String, Vec<u8>)]) -> PathBuf {
    let path = dir.join(name);
    write_zip(&path, &valid_single_entries(files));
    path
}

/// Build a split package from explicit volume contents; the manifest (and
/// `parts[]` bytes/sha256) are derived from `manifest_files` and the written
/// volumes.
fn build_split(
    dir: &Path,
    manifest_files: &[(String, Vec<u8>)],
    volumes: Vec<Vec<(String, Vec<u8>)>>,
) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let mut manifest = serde_json::to_value(valid_split_manifest(manifest_files)).unwrap();
    let authority = serde_json::to_vec(&valid_authority(manifest_files)).unwrap();
    let mut parts = Vec::new();
    for (index, volume) in volumes.iter().enumerate() {
        let name = format!("part-{:04}.zip", index + 1);
        let path = dir.join(&name);
        let mut entries = volume.clone();
        if index == 0 {
            entries.push((AUTHORITY_FILE_NAME.to_string(), authority.clone()));
        }
        write_zip(&path, &entries);
        let bytes = fs::read(&path).unwrap();
        parts.push(json!({
            "name": name,
            "bytes": bytes.len(),
            "sha256": sha256_hex(&bytes),
        }));
    }
    manifest["parts"] = Value::Array(parts);
    fs::write(
        dir.join(BACKUP_FILE_NAME),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    dir.to_path_buf()
}

/// Build a valid split package with `volume_count` balanced volumes.
fn build_valid_split(dir: &Path, files: &[(String, Vec<u8>)], volume_count: usize) -> PathBuf {
    let mut sorted = files.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    let volumes: Vec<Vec<(String, Vec<u8>)>> = if sorted.is_empty() {
        vec![Vec::new()]
    } else {
        let count = volume_count.clamp(1, sorted.len());
        let chunk = sorted.len().div_ceil(count);
        sorted.chunks(chunk).map(|chunk| chunk.to_vec()).collect()
    };
    build_split(dir, &sorted, volumes)
}

fn rewrite_manifest(path: &Path, mutate: impl FnOnce(&mut Value)) {
    let mut mutate = Some(mutate);
    let mut entries = read_zip(path);
    for (name, bytes) in entries.iter_mut() {
        if name == MANIFEST_FILE_NAME {
            let mut value: Value = serde_json::from_slice(bytes).unwrap();
            if let Some(mutate) = mutate.take() {
                mutate(&mut value);
            }
            *bytes = serde_json::to_vec(&value).unwrap();
        }
    }
    write_zip(path, &entries);
}

fn rewrite_authority(path: &Path, mutate: impl FnOnce(&mut Value)) {
    let mut mutate = Some(mutate);
    let mut entries = read_zip(path);
    for (name, bytes) in entries.iter_mut() {
        if name == AUTHORITY_FILE_NAME {
            let mut value: Value = serde_json::from_slice(bytes).unwrap();
            if let Some(mutate) = mutate.take() {
                mutate(&mut value);
            }
            *bytes = serde_json::to_vec(&value).unwrap();
        }
    }
    write_zip(path, &entries);
}

fn patch_json(path: &Path, mutate: impl FnOnce(&mut Value)) {
    let mut value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    mutate(&mut value);
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn sample_files() -> Vec<(String, Vec<u8>)> {
    vec![
        ("notes/grain/a.md".to_string(), b"note A body".to_vec()),
        ("notes/grain/b.md".to_string(), b"note B body".to_vec()),
        (
            "secrets/example.md".to_string(),
            b"secret ciphertext bytes".to_vec(),
        ),
        (
            "secrets/.vault/meta.json".to_string(),
            br#"{"v":1,"vaultId":"ab"}"#.to_vec(),
        ),
        (
            "secrets/.vault/wraps/wrap1.json".to_string(),
            b"wrapped dek bytes".to_vec(),
        ),
    ]
}

// ---------------------------------------------------------------------------
// Assertion helpers
// ---------------------------------------------------------------------------

fn open(path: &Path) -> crate::error::Result<BackupPackage> {
    BackupPackage::open(path, big_limits())
}

fn open_with(path: &Path, limits: ImportLimits) -> crate::error::Result<BackupPackage> {
    BackupPackage::open(path, limits)
}

fn expect_open_error(path: &Path) -> GrainError {
    match open(path) {
        Ok(package) => panic!("package must be rejected, got {:?}", package),
        Err(error) => error,
    }
}

fn assert_error(error: &GrainError, code: ErrorCode, reason: &str) {
    assert_eq!(error.code, code, "unexpected code: {error}");
    assert_eq!(error.reason(), Some(reason), "unexpected reason: {error}");
}

fn extract(package: &BackupPackage, dir: &Path) -> ExtractedPackage {
    package.extract_to(dir).expect("extraction must succeed")
}

fn find_file(dir: &Path, relative: &str) -> Vec<u8> {
    let path = dir.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    fs::read(&path).unwrap_or_else(|error| panic!("missing extracted file {relative}: {error}"))
}

// ---------------------------------------------------------------------------
// 2.1 single package: happy path + every invalid manifest
// ---------------------------------------------------------------------------

#[test]
fn valid_single_package_opens_extracts_and_matches_the_manifest() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let zip = build_single(dir.path(), "backup.zip", &files);
    let package = open(&zip).unwrap();
    assert_eq!(package.kind(), PackageKind::Single);
    assert_eq!(package.backup_id(), BACKUP_ID);
    assert_eq!(package.created_at(), CREATED_AT);
    assert_eq!(
        package.counts(),
        crate::backup::BackupCounts {
            notes: 2,
            secrets: 3,
            files: 5
        }
    );
    assert_eq!(package.files().len(), 5);
    assert_eq!(package.manifest_sha256().len(), 64);
    assert_eq!(package.source_set_sha256().len(), 64);

    let target = dir.path().join("extracted");
    let extracted = extract(&package, &target);
    assert_eq!(extracted.kind, PackageKind::Single);
    assert_eq!(extracted.files.len(), 5);
    for (path, bytes) in &files {
        assert_eq!(&find_file(&target, path), bytes, "content mismatch: {path}");
    }
    // The manifest and authority projection are metadata, not package content.
    assert!(!target.join(MANIFEST_FILE_NAME).exists());
    assert!(!target.join(AUTHORITY_FILE_NAME).exists());

    // Deterministic curation-binding hash (design D7) and source-set stability.
    assert_eq!(package.source_set_sha256(), extracted.source_set_sha256);
    let mut reversed = files.clone();
    reversed.reverse();
    assert_eq!(
        crate::backup::import::source_set_sha256(
            &manifest_files(&reversed)
                .into_iter()
                .map(|file| crate::backup::PackageFile {
                    path: file.path,
                    sha256: file.sha256,
                    bytes: file.bytes,
                    domain: None,
                })
                .collect::<Vec<_>>()
        ),
        package.source_set_sha256(),
        "the binding hash must be path-ordered"
    );
}

#[test]
fn empty_package_is_valid_and_extracts_to_an_empty_directory() {
    let dir = tempdir().unwrap();
    let zip = build_single(dir.path(), "empty.zip", &[]);
    let package = open(&zip).unwrap();
    assert_eq!(package.counts().files, 0);
    let target = dir.path().join("extracted");
    let extracted = extract(&package, &target);
    assert_eq!(extracted.files.len(), 0);
    assert_eq!(
        collect_extracted_paths(&target).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn missing_manifest_json_is_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("no-manifest.zip");
    let files = sample_files();
    let entries: Vec<(String, Vec<u8>)> = valid_single_entries(&files)
        .into_iter()
        .filter(|(name, _)| name != MANIFEST_FILE_NAME)
        .collect();
    write_zip(&path, &entries);
    let error = expect_open_error(&path);
    assert_error(&error, ErrorCode::Invalid, "manifest_invalid");
}

#[test]
fn non_zip_package_is_an_io_error() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("garbage.zip");
    fs::write(&path, b"this is not a zip archive").unwrap();
    let error = expect_open_error(&path);
    assert_error(&error, ErrorCode::Io, "package_read");
}

#[test]
fn missing_backup_json_is_rejected() {
    let dir = tempdir().unwrap();
    let split = dir.path().join("split");
    fs::create_dir_all(&split).unwrap();
    fs::write(split.join("part-0001.zip"), b"not a zip").unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Invalid, "manifest_invalid");
}

#[test]
fn malformed_manifest_json_is_rejected() {
    let dir = tempdir().unwrap();
    let zip = build_single(dir.path(), "broken.zip", &sample_files());
    let mut entries = read_zip(&zip);
    for (name, bytes) in entries.iter_mut() {
        if name == MANIFEST_FILE_NAME {
            *bytes = b"{not json".to_vec();
        }
    }
    write_zip(&zip, &entries);
    let error = expect_open_error(&zip);
    assert_error(&error, ErrorCode::Invalid, "manifest_invalid");
}

#[test]
fn wrong_kind_version_and_backup_id_are_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    let kind = build_single(dir.path(), "kind.zip", &files);
    rewrite_manifest(&kind, |value| value["kind"] = json!("share"));
    assert_error(
        &expect_open_error(&kind),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let future = build_single(dir.path(), "future.zip", &files);
    rewrite_manifest(&future, |value| value["v"] = json!(2));
    assert_error(
        &expect_open_error(&future),
        ErrorCode::Unsupported,
        "manifest_version",
    );

    let zero = build_single(dir.path(), "zero.zip", &files);
    rewrite_manifest(&zero, |value| value["v"] = json!(0));
    assert_error(
        &expect_open_error(&zero),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    for bad_id in ["XYZ", "0123456789ABCDEF0123456789abcdef", "0123"] {
        let path = build_single(dir.path(), "id.zip", &files);
        let bad_id = bad_id.to_string();
        rewrite_manifest(&path, move |value| value["backupId"] = json!(bad_id));
        assert_error(
            &expect_open_error(&path),
            ErrorCode::Invalid,
            "manifest_invalid",
        );
    }

    let no_created = build_single(dir.path(), "created.zip", &files);
    rewrite_manifest(&no_created, |value| {
        value.as_object_mut().unwrap().remove("createdAt");
    });
    assert_error(
        &expect_open_error(&no_created),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    // A field with the wrong JSON type is a format error too.
    let bad_type = build_single(dir.path(), "bad-type.zip", &files);
    rewrite_manifest(&bad_type, |value| {
        value["files"][0]["bytes"] = json!("not-a-number");
    });
    assert_error(
        &expect_open_error(&bad_type),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    // Split package `v>1` is `E_UNSUPPORTED` as well.
    let split = build_valid_split(&dir.path().join("future-split"), &files, 1);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value["v"] = json!(2);
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Unsupported,
        "manifest_version",
    );
}

#[test]
fn unsorted_or_duplicate_files_are_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    let unsorted = build_single(dir.path(), "unsorted.zip", &files);
    rewrite_manifest(&unsorted, |value| {
        value["files"].as_array_mut().unwrap().reverse();
    });
    assert_error(
        &expect_open_error(&unsorted),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let duplicate = build_single(dir.path(), "duplicate.zip", &files);
    rewrite_manifest(&duplicate, |value| {
        let first = value["files"][0].clone();
        value["files"].as_array_mut().unwrap().insert(1, first);
    });
    assert_error(
        &expect_open_error(&duplicate),
        ErrorCode::Invalid,
        "manifest_invalid",
    );
}

#[test]
fn counts_mismatch_is_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    let single = build_single(dir.path(), "counts.zip", &files);
    rewrite_manifest(&single, |value| {
        value["counts"]["notes"] = json!(99);
    });
    assert_error(
        &expect_open_error(&single),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let split = build_valid_split(&dir.path().join("counts-split"), &files, 1);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value["counts"].as_object_mut().unwrap().remove("files");
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let split_mismatch = build_valid_split(&dir.path().join("counts-split2"), &files, 1);
    patch_json(&split_mismatch.join(BACKUP_FILE_NAME), |value| {
        value["counts"]["files"] = json!(99);
    });
    assert_error(
        &expect_open_error(&split_mismatch),
        ErrorCode::Invalid,
        "manifest_invalid",
    );
}

#[test]
fn invalid_sha256_or_declared_file_size_is_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    let sha = build_single(dir.path(), "sha.zip", &files);
    rewrite_manifest(&sha, |value| {
        value["files"][0]["sha256"] = json!("A".repeat(64));
    });
    assert_error(
        &expect_open_error(&sha),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let short_sha = build_single(dir.path(), "sha2.zip", &files);
    rewrite_manifest(&short_sha, |value| {
        value["files"][0]["sha256"] = json!("abc");
    });
    assert_error(
        &expect_open_error(&short_sha),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let too_large = build_single(dir.path(), "large.zip", &files);
    rewrite_manifest(&too_large, |value| {
        value["files"][0]["bytes"] = json!(MAX_CONTENT_FILE_BYTES + 1);
    });
    let error = expect_open_error(&too_large);
    assert_error(&error, ErrorCode::Invalid, "size_limit");
    assert!(error.message.contains("单文件上限"), "{error}");
}

#[test]
fn path_matrix_is_rejected_at_manifest_level() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    for bad in [
        "notes/../evil.md",
        "/absolute/evil.md",
        "notes\\evil.md",
        "other/evil.md",
        "notes/evil.txt",
        "secrets/.vault",
        "secrets/nested/evil.md",
    ] {
        let path = build_single(dir.path(), "path.zip", &files);
        let bad = bad.to_string();
        rewrite_manifest(&path, move |value| {
            value["files"][0]["path"] = json!(bad);
            // Keep the file list sorted after the mutation.
            let mut files = value["files"].as_array().unwrap().clone();
            files.sort_by(|left, right| {
                left["path"]
                    .as_str()
                    .unwrap()
                    .cmp(right["path"].as_str().unwrap())
            });
            value["files"] = Value::Array(files);
        });
        let error = expect_open_error(&path);
        assert_error(&error, ErrorCode::Invalid, "path_escape");
    }
}

#[test]
fn nfc_casefold_duplicates_are_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let path = build_single(dir.path(), "nfc.zip", &files);
    rewrite_manifest(&path, |value| {
        // `notes/grain/B.md` vs `notes/grain/b.md`: same casefolded key.
        let mut files = value["files"].as_array().unwrap().clone();
        files.push(json!({
            "path": "notes/grain/B.md",
            "sha256": "a".repeat(64),
            "bytes": 3
        }));
        files.sort_by(|left, right| {
            left["path"]
                .as_str()
                .unwrap()
                .cmp(right["path"].as_str().unwrap())
        });
        value["files"] = Value::Array(files);
        value["counts"]["notes"] = json!(3);
        value["counts"]["secrets"] = json!(3);
    });
    let error = expect_open_error(&path);
    assert_error(&error, ErrorCode::Invalid, "path_escape");
    assert!(error.message.contains("NFC"), "{error}");
}

#[test]
fn file_count_and_total_byte_limits_are_enforced() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    // > 20000 files (validation runs before the archive is enumerated).
    let too_many = build_single(dir.path(), "too-many.zip", &files);
    rewrite_manifest(&too_many, |value| {
        let mut files = Vec::new();
        for index in 0..(MAX_CONTENT_FILES + 1) {
            files.push(json!({
                "path": format!("notes/bulk/{index:05}.md"),
                "sha256": "a".repeat(64),
                "bytes": 1
            }));
        }
        value["files"] = Value::Array(files);
        value["counts"]["notes"] = json!(MAX_CONTENT_FILES + 1);
        value["counts"]["secrets"] = json!(0);
    });
    let error = expect_open_error(&too_many);
    assert_error(&error, ErrorCode::Invalid, "size_limit");
    assert!(error.message.contains("20000"), "{error}");

    // Declared total bytes over `backup.maxBytes`.
    let limits = ImportLimits::new(10, 2 * 1024 * MIB, 64);
    let total = {
        let path = dir.path().join("total.zip");
        let small = vec![
            ("notes/a.md".to_string(), vec![b'a'; 8]),
            ("notes/b.md".to_string(), vec![b'b'; 8]),
        ];
        write_zip(&path, &valid_single_entries(&small));
        path
    };
    let error = open_with(&total, limits).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "size_limit");
}

#[test]
fn oversize_manifest_and_authority_are_rejected_without_reading_them() {
    let dir = tempdir().unwrap();

    // Single package: a 9 MiB `manifest.json` entry (declared size is checked
    // before reading).
    let big = dir.path().join("big-manifest.zip");
    write_zip_mixed(
        &big,
        &[ZipEntry::File(
            MANIFEST_FILE_NAME,
            &vec![b'x'; 9 * MIB as usize],
        )],
    );
    let error = expect_open_error(&big);
    assert_error(&error, ErrorCode::Invalid, "size_limit");

    // Split package: an oversized `backup.json` file is rejected from metadata.
    let split = dir.path().join("big-split");
    fs::create_dir_all(&split).unwrap();
    fs::write(split.join(BACKUP_FILE_NAME), vec![b'x'; 9 * MIB as usize]).unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Invalid, "size_limit");
}

#[test]
fn single_package_over_part_limit_is_rejected() {
    let dir = tempdir().unwrap();
    let zip = build_single(dir.path(), "big.zip", &sample_files());
    let limits = ImportLimits::new(128 * 1024 * MIB, 64, 64);
    let error = open_with(&zip, limits).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "size_limit");
}

// ---------------------------------------------------------------------------
// 2.2 split-volume verification
// ---------------------------------------------------------------------------

#[test]
fn valid_split_package_verifies_every_volume_and_extracts() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let split = build_valid_split(&dir.path().join("split"), &files, 2);
    let package = open(&split).unwrap();
    assert_eq!(package.kind(), PackageKind::Split);
    assert_eq!(package.files().len(), files.len());

    let target = dir.path().join("extracted");
    extract(&package, &target);
    for (path, bytes) in &files {
        assert_eq!(&find_file(&target, path), bytes, "content mismatch: {path}");
    }
    assert_eq!(
        fs::read_dir(&split)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("part-"))
            .count(),
        2
    );
}

#[test]
fn missing_split_volume_is_an_io_error() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let split = build_valid_split(&dir.path().join("split"), &files, 2);
    fs::remove_file(split.join("part-0002.zip")).unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Io, "part_integrity");
    assert!(error.message.contains("part-0002.zip"), "{error}");
}

#[test]
fn split_volume_byte_count_mismatch_is_an_io_error() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let split = build_valid_split(&dir.path().join("split"), &files, 2);
    let path = split.join("part-0002.zip");
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(0);
    fs::write(&path, bytes).unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Io, "part_integrity");
}

#[test]
fn split_volume_sha256_mismatch_is_an_io_error() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let split = build_valid_split(&dir.path().join("split"), &files, 2);
    let path = split.join("part-0002.zip");
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&path, bytes).unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Io, "part_integrity");
}

#[test]
fn split_part_manifest_limits_are_enforced() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    // Part count above `backup.maxParts`.
    let split = build_valid_split(&dir.path().join("many"), &files, 2);
    let error = open_with(
        &split,
        ImportLimits::new(128 * 1024 * MIB, 2 * 1024 * MIB, 1),
    )
    .unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "size_limit");
    assert!(error.message.contains("maxParts"), "{error}");

    // Declared part bytes above `backup.partMaxBytes`.
    let split = build_valid_split(&dir.path().join("big-part"), &files, 1);
    let error = open_with(&split, ImportLimits::new(128 * 1024 * MIB, 16, 64)).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "size_limit");

    // Bad volume name / unsorted / duplicate `parts[]`.
    let split = build_valid_split(&dir.path().join("bad-name"), &files, 1);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value["parts"][0]["name"] = json!("part-1.zip");
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let split = build_valid_split(&dir.path().join("unsorted"), &files, 2);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value["parts"].as_array_mut().unwrap().reverse();
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    let split = build_valid_split(&dir.path().join("empty-parts"), &files, 1);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value["parts"] = json!([]);
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Invalid,
        "manifest_invalid",
    );

    // Missing required `parts` field (serde required field).
    let split = build_valid_split(&dir.path().join("no-parts"), &files, 1);
    patch_json(&split.join(BACKUP_FILE_NAME), |value| {
        value.as_object_mut().unwrap().remove("parts");
    });
    assert_error(
        &expect_open_error(&split),
        ErrorCode::Invalid,
        "manifest_invalid",
    );
}

#[test]
fn split_entry_set_must_equal_files() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    // Extra entry not listed in files[].
    let extra = build_split(
        &dir.path().join("extra"),
        &files,
        vec![{
            let mut volume = files.clone();
            volume.push(("notes/extra.md".to_string(), b"x".to_vec()));
            volume
        }],
    );
    let error = expect_open_error(&extra);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");

    // Missing entry: the volume omits one content file.
    let missing = build_split(
        &dir.path().join("missing"),
        &files,
        vec![files[1..].to_vec()],
    );
    let error = expect_open_error(&missing);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(error.message.contains("缺少"), "{error}");

    // The same entry in two volumes (non-overlapping rule).
    let overlap = build_split(
        &dir.path().join("overlap"),
        &files,
        vec![
            vec![files[0].clone(), files[1].clone()],
            vec![
                files[0].clone(),
                files[2].clone(),
                files[3].clone(),
                files[4].clone(),
            ],
        ],
    );
    let error = expect_open_error(&overlap);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(error.message.contains("重复"), "{error}");

    // authority.json only in the first volume.
    let late_authority = build_split(
        &dir.path().join("late-authority"),
        &files,
        vec![files[0..2].to_vec(), files[2..].to_vec()],
    );
    let authority_path = late_authority.join("part-0001.zip");
    let mut first = read_zip(&authority_path);
    first.retain(|(name, _)| name != AUTHORITY_FILE_NAME);
    write_zip(&authority_path, &first);
    let second_path = late_authority.join("part-0002.zip");
    let mut second = read_zip(&second_path);
    second.push((
        AUTHORITY_FILE_NAME.to_string(),
        serde_json::to_vec(&valid_authority(&files)).unwrap(),
    ));
    write_zip(&second_path, &second);
    // Keep parts[] hashes consistent with the rewritten volumes.
    let mut parts = Vec::new();
    for name in ["part-0001.zip", "part-0002.zip"] {
        let bytes = fs::read(late_authority.join(name)).unwrap();
        parts.push(json!({
            "name": name,
            "bytes": bytes.len(),
            "sha256": sha256_hex(&bytes),
        }));
    }
    patch_json(&late_authority.join(BACKUP_FILE_NAME), |value| {
        value["parts"] = Value::Array(parts);
    });
    let error = expect_open_error(&late_authority);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(error.message.contains("第 1 卷"), "{error}");

    // A manifest inside a volume is never allowed.
    let manifest_inside = build_split(
        &dir.path().join("manifest-inside"),
        &files[..1],
        vec![vec![
            files[0].clone(),
            (
                MANIFEST_FILE_NAME.to_string(),
                serde_json::to_vec(&valid_split_manifest(&files[..1])).unwrap(),
            ),
        ]],
    );
    let error = expect_open_error(&manifest_inside);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
}

#[test]
fn hostile_zip_entries_are_rejected() {
    let dir = tempdir().unwrap();
    let files = vec![("notes/a.md".to_string(), b"note body".to_vec())];
    let entries = valid_single_entries(&files);

    // zip-slip entry name.
    let path = dir.path().join("slip.zip");
    let mut slip: Vec<ZipEntry<'_>> = entries
        .iter()
        .map(|(name, bytes)| ZipEntry::File(name.as_str(), bytes.as_slice()))
        .collect();
    slip.push(ZipEntry::File("../evil.md", b"escaped"));
    write_zip_mixed(&path, &slip);
    assert_error(&expect_open_error(&path), ErrorCode::Invalid, "path_escape");

    // Absolute entry name.
    let path = dir.path().join("absolute.zip");
    let mut absolute: Vec<ZipEntry<'_>> = entries
        .iter()
        .map(|(name, bytes)| ZipEntry::File(name.as_str(), bytes.as_slice()))
        .collect();
    absolute.push(ZipEntry::File("/tmp/evil.md", b"escaped"));
    write_zip_mixed(&path, &absolute);
    assert_error(&expect_open_error(&path), ErrorCode::Invalid, "path_escape");

    // Symlink entry replacing a content file.
    let path = dir.path().join("symlink.zip");
    let mut symlink: Vec<ZipEntry<'_>> = entries
        .iter()
        .filter(|(name, _)| name != "notes/a.md")
        .map(|(name, bytes)| ZipEntry::File(name.as_str(), bytes.as_slice()))
        .collect();
    symlink.push(ZipEntry::Symlink("notes/a.md", "/etc/passwd"));
    write_zip_mixed(&path, &symlink);
    let error = expect_open_error(&path);
    assert_error(&error, ErrorCode::Invalid, "path_escape");
    assert!(error.message.contains("符号链接"), "{error}");

    // Directory entry.
    let path = dir.path().join("dir.zip");
    let mut with_dir: Vec<ZipEntry<'_>> = entries
        .iter()
        .map(|(name, bytes)| ZipEntry::File(name.as_str(), bytes.as_slice()))
        .collect();
    with_dir.push(ZipEntry::Dir("notes/sub"));
    write_zip_mixed(&path, &with_dir);
    assert_error(
        &expect_open_error(&path),
        ErrorCode::Invalid,
        "package_integrity",
    );

    // Duplicate archive entries: the `zip` writer already refuses to create two
    // entries with the same name (`start_file` errors), and the reader's
    // duplicate check is the defense-in-depth counterpart. Cross-volume
    // duplicates are covered by `split_entry_set_must_equal_files`.
    let path = dir.path().join("duplicate-entry.zip");
    let file = fs::File::create(&path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("notes/a.md", options).unwrap();
    zip.write_all(b"note body").unwrap();
    assert!(
        zip.start_file("notes/a.md", options).is_err(),
        "the zip writer must refuse duplicate filenames"
    );
    drop(zip);
}

#[cfg(unix)]
#[test]
fn symlinked_split_volume_is_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let split = build_valid_split(&dir.path().join("split"), &files, 2);
    let outside = dir.path().join("part-0002.zip");
    fs::copy(split.join("part-0002.zip"), &outside).unwrap();
    fs::remove_file(split.join("part-0002.zip")).unwrap();
    std::os::unix::fs::symlink(&outside, split.join("part-0002.zip")).unwrap();
    let error = expect_open_error(&split);
    assert_error(&error, ErrorCode::Invalid, "path_escape");
}

// ---------------------------------------------------------------------------
// 2.3/2.4 extraction: content replacement, authority consistency, cleanup
// ---------------------------------------------------------------------------

#[test]
fn replaced_content_fails_integrity_and_cleans_the_extraction_dir() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let zip = build_single(dir.path(), "replaced.zip", &files);
    // Same length, different bytes: the manifest/authority still claim the
    // original sha256, so only the post-extraction hash check can catch it.
    let mut entries = read_zip(&zip);
    for (name, bytes) in entries.iter_mut() {
        if name == "notes/grain/a.md" {
            *bytes = b"NOTE A BODY".to_vec();
        }
    }
    write_zip(&zip, &entries);
    let package = open(&zip).unwrap();
    let target = dir.path().join("extracted");
    let error = package.extract_to(&target).unwrap_err();
    assert_error(&error, ErrorCode::Io, "part_integrity");
    assert!(
        !target.exists(),
        "a failed extraction must remove its temporary directory"
    );
}

#[test]
fn inconsistent_authority_is_rejected_and_cleans_up() {
    let dir = tempdir().unwrap();
    let files = sample_files();

    // Record sha256 disagrees with files[].
    let zip = build_single(dir.path(), "authority-sha.zip", &files);
    rewrite_authority(&zip, |value| {
        value["records"][0]["sha256"] = json!("b".repeat(64));
    });
    let package = open(&zip).unwrap();
    let target = dir.path().join("extracted-sha");
    let error = package.extract_to(&target).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(!target.exists());

    // Extra record (a `.vault` file has no authority row).
    let zip = build_single(dir.path(), "authority-extra.zip", &files);
    rewrite_authority(&zip, |value| {
        let mut records = value["records"].as_array().unwrap().clone();
        records.push(json!({
            "path": "secrets/.vault/meta.json",
            "domain": "secrets",
            "sha256": "c".repeat(64),
            "size": 1,
            "writtenBy": "kb_store",
            "writtenAt": CREATED_AT
        }));
        value["records"] = Value::Array(records);
    });
    let package = open(&zip).unwrap();
    let target = dir.path().join("extracted-extra");
    let error = package.extract_to(&target).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(!target.exists());

    // Record `domain` disagrees with the path (`notes/...` must be `notes`).
    let zip = build_single(dir.path(), "authority-domain.zip", &files);
    rewrite_authority(&zip, |value| {
        value["records"][0]["domain"] = json!("secrets");
    });
    let package = open(&zip).unwrap();
    let target = dir.path().join("extracted-domain");
    let error = package.extract_to(&target).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(!target.exists());

    // Higher authority format version (`v>1` → `E_UNSUPPORTED`).
    let zip = build_single(dir.path(), "authority-version.zip", &files);
    rewrite_authority(&zip, |value| value["v"] = json!(2));
    let package = open(&zip).unwrap();
    let target = dir.path().join("extracted-version");
    let error = package.extract_to(&target).unwrap_err();
    assert_error(&error, ErrorCode::Unsupported, "manifest_version");
    assert!(!target.exists());
}

#[test]
fn missing_authority_is_rejected() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let path = dir.path().join("no-authority.zip");
    let entries: Vec<(String, Vec<u8>)> = valid_single_entries(&files)
        .into_iter()
        .filter(|(name, _)| name != AUTHORITY_FILE_NAME)
        .collect();
    write_zip(&path, &entries);
    let error = expect_open_error(&path);
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
}

#[test]
fn existing_extraction_target_is_refused_and_left_untouched() {
    let dir = tempdir().unwrap();
    let files = sample_files();
    let zip = build_single(dir.path(), "backup.zip", &files);
    let package = open(&zip).unwrap();
    let target = dir.path().join("occupied");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("keep.txt"), b"keep").unwrap();
    let error = package.extract_to(&target).unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn extracted_set_mismatch_is_rejected() {
    let dir = tempdir().unwrap();
    let files = manifest_files(&sample_files());
    let package_files: Vec<crate::backup::PackageFile> = files
        .into_iter()
        .map(|file| crate::backup::PackageFile {
            path: file.path,
            sha256: file.sha256,
            bytes: file.bytes,
            domain: Some(Domain::Notes),
        })
        .collect();
    let root = dir.path().join("content");
    let expected: Vec<String> = package_files.iter().map(|file| file.path.clone()).collect();
    for path in &expected {
        let target = root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"bytes").unwrap();
    }
    verify_extracted_set(&expected, &package_files).unwrap();

    let mut missing = expected.clone();
    missing.pop();
    assert_error(
        &verify_extracted_set(&missing, &package_files).unwrap_err(),
        ErrorCode::Invalid,
        "package_integrity",
    );

    let mut extra = expected.clone();
    extra.push("notes/extra.md".to_string());
    let error = verify_extracted_set(&extra, &package_files).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "package_integrity");
    assert!(error.message.contains("多出"), "{error}");
}

#[cfg(unix)]
#[test]
fn symlink_inside_the_extracted_tree_is_rejected() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("content");
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::write(root.join("notes/a.md"), b"body").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", root.join("notes/link.md")).unwrap();
    let error = collect_extracted_paths(&root).unwrap_err();
    assert_error(&error, ErrorCode::Invalid, "path_escape");
}

#[test]
fn a_rejected_package_leaves_another_data_directory_unchanged() {
    let dir = tempdir().unwrap();
    // A stand-in "user data directory" that the reader must never touch.
    let user_data = dir.path().join("user-data");
    fs::create_dir_all(user_data.join("notes")).unwrap();
    fs::create_dir_all(user_data.join("secrets")).unwrap();
    fs::create_dir_all(user_data.join(".grain/authority")).unwrap();
    fs::write(user_data.join("notes/a.md"), b"user note").unwrap();
    fs::write(user_data.join("secrets/example.md"), b"user secret").unwrap();
    fs::write(user_data.join(".grain/authority/authority.db"), b"db").unwrap();
    let before = tree_snapshot(&user_data);

    // A corrupt package: the failure happens after extraction started.
    let zip = build_single(dir.path(), "replaced.zip", &sample_files());
    let mut entries = read_zip(&zip);
    for (name, bytes) in entries.iter_mut() {
        if name == "notes/grain/a.md" {
            *bytes = b"NOTE A BODY".to_vec();
        }
    }
    write_zip(&zip, &entries);
    let package = open(&zip).unwrap();
    let target = dir.path().join("restore-site/data");
    assert!(package.extract_to(&target).is_err());

    assert_eq!(
        before,
        tree_snapshot(&user_data),
        "user data must not change"
    );
    assert!(!target.exists());
}

fn tree_snapshot(root: &Path) -> Vec<(String, u64, String)> {
    let mut entries = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if file_type.is_dir() {
                entries.push((format!("{name}/"), 0, String::new()));
                stack.push(entry.path());
            } else {
                let bytes = fs::read(entry.path()).unwrap();
                entries.push((name, bytes.len() as u64, sha256_hex(&bytes)));
            }
        }
    }
    entries.sort();
    entries
}

// ---------------------------------------------------------------------------
// Writer/reader format agreement: a real export is a valid import fixture
// ---------------------------------------------------------------------------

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
    let settings = Settings::new();
    settings.save(&data.settings_path()).unwrap();
    let engine = Engine::open(data).unwrap();
    engine.set_lifecycle(HealthState::Ready);
    Harness { _dir: dir, engine }
}

fn add_row(harness: &Harness, path: &str, domain: Domain, body: &[u8]) {
    let sha256 = harness.engine.objects().put(body).unwrap();
    harness
        .engine
        .authority()
        .upsert_file(&FileRecord {
            path: path.to_string(),
            domain,
            sha256,
            size: body.len() as u64,
            written_by: "kb_store".to_string(),
            written_at: "2026-01-01T00:00:00.000Z".to_string(),
        })
        .unwrap();
}

fn write_vault_file(harness: &Harness, relative: &str, bytes: &[u8]) {
    let path = harness.root().join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn seeded_export_files(harness: &Harness) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for record in harness.engine.authority().files().unwrap() {
        let mut reader = harness.engine.objects().stream(&record.sha256).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        files.push((record.path, bytes));
    }
    for relative in [
        "secrets/.vault/meta.json",
        "secrets/.vault/wraps/wrap1.json",
    ] {
        files.push((
            relative.to_string(),
            fs::read(harness.root().join(relative)).unwrap(),
        ));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

#[test]
fn real_single_export_imports_back_with_the_same_content() {
    let harness = harness();
    add_row(&harness, "notes/grain/a.md", Domain::Notes, b"note A body");
    add_row(&harness, "notes/grain/b.md", Domain::Notes, b"note B body");
    add_row(
        &harness,
        "secrets/example.md",
        Domain::Secrets,
        b"secret ciphertext",
    );
    write_vault_file(&harness, "secrets/.vault/meta.json", br#"{"v":1}"#);
    write_vault_file(
        &harness,
        "secrets/.vault/wraps/wrap1.json",
        b"wrapped dek bytes",
    );
    let expected = seeded_export_files(&harness);

    let out = harness.root().join("output/backup.zip");
    harness
        .engine
        .export_backup(&BackupExportRequest::new(&out))
        .unwrap();

    let limits = ImportLimits::from_settings(harness.engine.settings());
    let package = BackupPackage::open(&out, limits).unwrap();
    assert_eq!(package.kind(), PackageKind::Single);
    assert_eq!(package.counts().files, expected.len() as u64);
    let target = harness.root().join("restore-data");
    package.extract_to(&target).unwrap();
    for (path, bytes) in &expected {
        assert_eq!(&find_file(&target, path), bytes, "content mismatch: {path}");
    }
}

#[test]
fn real_split_export_imports_back_with_the_same_content() {
    let harness = harness();
    for index in 0..6 {
        add_row(
            &harness,
            &format!("notes/grain/{index}.md"),
            Domain::Notes,
            &vec![b'x'; 300 * 1024],
        );
    }
    write_vault_file(&harness, "secrets/.vault/meta.json", br#"{"v":1}"#);
    write_vault_file(
        &harness,
        "secrets/.vault/wraps/wrap1.json",
        b"wrapped dek bytes",
    );
    let expected = seeded_export_files(&harness);

    let out = harness.root().join("output/split");
    let result = harness
        .engine
        .export_backup(&BackupExportRequest::new(&out).with_part_max_bytes(1024 * 1024))
        .unwrap();
    let parts = result.parts.expect("split package parts");
    assert!(parts.len() >= 2, "6 x 300 KiB must span multiple volumes");

    let limits = ImportLimits::from_settings(harness.engine.settings());
    let package = BackupPackage::open(&out, limits).unwrap();
    assert_eq!(package.kind(), PackageKind::Split);
    assert_eq!(package.counts().files, expected.len() as u64);
    let target = harness.root().join("restore-data");
    package.extract_to(&target).unwrap();
    for (path, bytes) in &expected {
        assert_eq!(&find_file(&target, path), bytes, "content mismatch: {path}");
    }
}

// ---------------------------------------------------------------------------
// Contract ↔ docs/architecture.md (single source, both directions)
// ---------------------------------------------------------------------------

fn doc_section<'a>(document: &'a str, start: &str, end: &str) -> &'a str {
    let from = document
        .find(start)
        .unwrap_or_else(|| panic!("docs/architecture.md 缺少锚点 {start}"));
    let rest = &document[from..];
    match rest.find(end) {
        Some(to) => &rest[..to],
        None => rest,
    }
}

/// All `const *_REASON: &str = "..."` definitions in a source file, regardless
/// of visibility.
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
/// literal must be registered in [`REASONS`] instead.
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

/// Extract the reason tokens documented in the §7.5 backup-import paragraph.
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
fn import_reason_set_matches_architecture() {
    const ARCHITECTURE: &str = include_str!("../../../../../docs/architecture.md");
    let paragraph = doc_section(
        ARCHITECTURE,
        "- 备份导入（`backup.import`）",
        "### 7.6 退出码",
    );
    let mut implemented: BTreeSet<String> = BTreeSet::new();
    for reason in REASONS {
        assert!(
            paragraph.contains(reason),
            "docs/architecture.md §7.5 备份导入段未记录 reason {reason}"
        );
        assert!(
            implemented.insert((*reason).to_string()),
            "REASONS 重复登记 {reason}"
        );
    }
    for shared in [
        crate::backup::SIZE_LIMIT_REASON,
        crate::storage::quota::DISK_FULL_REASON,
    ] {
        assert!(
            REASONS.contains(&shared),
            "REASONS 缺少共享 reason {shared}"
        );
    }
    assert_eq!(
        documented_reason_set(paragraph),
        implemented,
        "§7.5 备份导入段与 backup::import::REASONS 必须双向一致"
    );

    // Every `const *_REASON` (any visibility) and every inline reason literal in
    // the import module belongs to the single source set.
    let mut defined = HashSet::new();
    for (name, source) in [
        ("mod.rs", include_str!("mod.rs")),
        ("manifest.rs", include_str!("manifest.rs")),
        ("package.rs", include_str!("package.rs")),
        ("paths.rs", include_str!("paths.rs")),
        ("extract.rs", include_str!("extract.rs")),
        ("site.rs", include_str!("site.rs")),
        ("journal.rs", include_str!("journal.rs")),
        ("secrets.rs", include_str!("secrets.rs")),
        ("vault.rs", include_str!("vault.rs")),
        ("merge.rs", include_str!("merge.rs")),
        ("replace.rs", include_str!("replace.rs")),
        ("curate.rs", include_str!("curate.rs")),
        ("offline.rs", include_str!("offline.rs")),
    ] {
        for value in reason_constants(source) {
            assert!(
                REASONS.contains(&value.as_str()),
                "{name} 定义/使用了未登记到 REASONS 的 reason `{value}`"
            );
            assert!(
                defined.insert(value.clone()),
                "reason `{value}` 重复定义（{name}）"
            );
        }
        for literal in inline_reason_literals(source) {
            assert!(
                REASONS.contains(&literal.as_str()),
                "{name} 内联了未登记到 REASONS 的 reason `{literal}`"
            );
        }
    }
}

#[test]
fn contract_clarifications_match_architecture() {
    const ARCHITECTURE: &str = include_str!("../../../../../docs/architecture.md");

    // Task 1.1: §6.8 clarifications (overwrite → trash, curate add skip, E_LOCKED,
    // offline authority quarantine + recoveredAuthority, path matrix).
    let section_68 = doc_section(ARCHITECTURE, "### 6.8 备份导出与导入", "### 6.9 分享出站");
    assert!(
        section_68.contains("reason=overwrite"),
        "§6.8 必须写明 merge/curate 覆盖进 trash（reason=overwrite）"
    );
    assert!(
        section_68.contains("计入结果 `skipped`"),
        "§6.8 必须写明 --curate 的 add 跳过并计数"
    );
    assert!(
        section_68.contains("E_LOCKED"),
        "§6.8 必须写明 --offline 的 E_LOCKED 语义"
    );
    assert!(
        section_68.contains(&format!("{AUTHORITY_CORRUPT_PREFIX}<ts>")),
        "§6.8 必须写明权威损坏隔离目录 {AUTHORITY_CORRUPT_PREFIX}<ts>"
    );
    assert!(
        section_68.contains(RECOVERED_AUTHORITY_FIELD),
        "§6.8 必须写明 {RECOVERED_AUTHORITY_FIELD} 报告项"
    );

    // Task 1.2: §7.4 `backup.import` param/return registration + offline CLI-only.
    let section_74 = doc_section(ARCHITECTURE, "### 7.4 本机 IPC 协议", "### 7.5 错误码");
    let start = section_74
        .find("**`backup.import`（`p2-backup-restore` 登记")
        .expect("§7.4 必须登记 backup.import");
    let tail = &section_74[start..];
    let paragraph = &tail[..tail.find('\n').unwrap_or(tail.len())];
    for field in IMPORT_PARAM_FIELDS {
        assert!(
            paragraph.contains(field),
            "§7.4 backup.import 参数缺少 {field}"
        );
    }
    for field in IMPORT_RESULT_FIELDS {
        assert!(
            paragraph.contains(field),
            "§7.4 backup.import 返回缺少 {field}"
        );
    }
    assert!(
        paragraph.contains("只存在于 CLI"),
        "§7.4 必须注明 offline 仅 CLI"
    );

    // Task 1.3: §5.10 restore-site naming/cleanup rules.
    let section_510 = doc_section(
        ARCHITECTURE,
        "### 5.10 备份、分享与暂存目录",
        "### 5.11 运行时状态文件",
    );
    assert!(section_510.contains(RESTORE_SITE_DIR_NAME));
    assert!(section_510.contains("E_CONFLICT"));
    assert!(section_510.contains("-2"));
    assert!(section_510.contains(CURATION_PENDING_FILE_NAME));

    // §6.13 step 4 and the §5.13 journal phase table must list the same phases.
    let section_513 = doc_section(ARCHITECTURE, "### 5.13 控制文件格式", "### 6.1 ");
    let phase_table = doc_section(
        section_513,
        "**备份 replace 的 `journal.json`**",
        "**合并笔记的 provenance**",
    );
    let section_613 = doc_section(ARCHITECTURE, "### 6.13 恢复状态机", "#### 6.13.1");
    let step4 = section_613
        .lines()
        .find(|line| line.starts_with("4. **备份现场**"))
        .expect("§6.13 第 4 步（备份现场）必须存在");
    for phase in [
        "staging",
        "validated",
        "moving-aside",
        "applying",
        "rebuilding-index",
        "completed",
        "rolling-back",
        "rolled-back",
    ] {
        assert!(
            phase_table.contains(&format!("`{phase}`")),
            "§5.13 journal 相位表缺少 {phase}"
        );
        assert!(
            step4.contains(phase),
            "§6.13 第 4 步未按相位表写明 {phase} 的收敛动作"
        );
        assert!(
            section_510.contains(phase),
            "§5.10 清理规则未写明相位 {phase}"
        );
    }
    assert!(step4.contains(JOURNAL_FILE_NAME));
    assert!(step4.contains(CURATION_PENDING_FILE_NAME));
}

#[test]
fn restore_id_is_derived_from_the_manifest_backup_id() {
    let dir = tempdir().unwrap();
    let zip = build_single(dir.path(), "package.zip", &sample_files());
    let package = open(&zip).unwrap();
    assert_eq!(
        crate::backup::restore_id_for(&package),
        BACKUP_ID,
        "restoreId 必须是清单 backupId（32 hex）"
    );

    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    data.ensure_runtime().unwrap();
    let site =
        crate::backup::plan_restore_site(&data, crate::backup::restore_id_for(&package)).unwrap();
    assert_eq!(site.restore_id(), BACKUP_ID);
    assert_eq!(site.name(), BACKUP_ID);
    assert_eq!(site.path(), data.backup_dir().join(BACKUP_ID));
    assert_eq!(
        crate::backup::ImportMode::Replace.as_str(),
        crate::backup::MODE_REPLACE,
        "journal mode 常量必须与 ImportMode 单一来源一致"
    );
}

#[test]
fn contract_constants_are_stable_and_match_layout() {
    assert_eq!(RESTORE_SITE_DIR_NAME, "backup-restore");
    assert_eq!(JOURNAL_FILE_NAME, "journal.json");
    assert_eq!(CURATION_PENDING_FILE_NAME, "curation-pending.json");
    assert_eq!(AUTHORITY_CORRUPT_PREFIX, "authority-corrupt-");
    assert_eq!(RECOVERED_AUTHORITY_FIELD, "recoveredAuthority");
    assert_eq!(crate::authority::trash_reason::OVERWRITE, "overwrite");
    assert_eq!(IMPORT_PARAM_FIELDS.len(), 7);
    assert_eq!(IMPORT_RESULT_FIELDS.len(), 7);

    let dir = tempdir().unwrap();
    let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
    assert_eq!(
        data.backup_dir().file_name().unwrap().to_str().unwrap(),
        RESTORE_SITE_DIR_NAME
    );
}
