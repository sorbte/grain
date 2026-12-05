//! Content-addressed object store: `.grain/authority/objects/<xx>/<sha256>`
//! (`docs/architecture.md` §5.5). Notes are always read from here, never from
//! the working-tree file, so external modifications cannot leak into reads.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::platform;

/// Object header identifying the on-disk encoding (`§5.5`).
const HEADER_RAW: u8 = 0x00;
const HEADER_ZSTD: u8 = 0x01;

/// zstd compression level for new objects (deterministic for stable bytes).
const ZSTD_LEVEL: i32 = 3;

/// Object store rooted at `.grain/authority/objects`.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
    zstd: bool,
}

impl ObjectStore {
    pub fn new(root: PathBuf, zstd: bool) -> Self {
        Self { root, zstd }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn object_path(&self, sha256: &str) -> PathBuf {
        let bucket = &sha256[..2];
        self.root.join(bucket).join(sha256)
    }

    /// Store `bytes`, returning their lowercase hex sha256. Idempotent.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let sha256 = sha256_hex(bytes);
        let path = self.object_path(&sha256);
        // Dedupe: an existing object wins, but a corrupt leftover is repaired so
        // a stored hash always resolves to the matching bytes.
        if path.is_file() {
            if let Ok(existing) = self.read_object(&path, &sha256) {
                if existing == bytes {
                    return Ok(sha256);
                }
            }
        }
        let encoded = encode_object(bytes, self.zstd)?;
        platform::atomic_write(&path, &encoded)?;
        Ok(sha256)
    }

    /// Read and integrity-check an object; missing/mismatch returns
    /// `E_IO` with `context.reason = object_integrity`.
    pub fn get(&self, sha256: &str) -> Result<Vec<u8>> {
        if !is_sha256_hex(sha256) {
            return Err(integrity_error(format!("对象 ID 非法：{sha256}")));
        }
        let path = self.object_path(sha256);
        self.read_object(&path, sha256)
    }

    fn read_object(&self, path: &Path, sha256: &str) -> Result<Vec<u8>> {
        let encoded = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(integrity_error(format!(
                    "权威对象缺失（sha256={sha256}）；请从备份或 notes/ 文件重建"
                )))
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    "object_integrity",
                    format!("读取权威对象失败（sha256={sha256}）：{error}"),
                ))
            }
        };
        let payload = decode_object(&encoded, sha256)?;
        let actual = sha256_hex(&payload);
        if actual != sha256 {
            return Err(integrity_error(format!(
                "权威对象哈希不匹配（记录 {sha256}，实际 {actual}）；索引/健康状态将降级"
            )));
        }
        Ok(payload)
    }

    pub fn has(&self, sha256: &str) -> bool {
        is_sha256_hex(sha256) && self.object_path(sha256).is_file()
    }

    /// Size of the original (decoded) object bytes.
    pub fn size_of(&self, sha256: &str) -> Result<u64> {
        Ok(self.get(sha256)?.len() as u64)
    }

    /// Delete unreferenced objects older than the grace period. Refuses when a
    /// complete reference scan was not supplied (§5.5).
    ///
    /// The caller MUST pass the complete reference set (files + trash +
    /// unfinished intents). This function cannot verify completeness, so callers
    /// that cannot scan every table must not call it at all; the grace period is
    /// a second safety net for in-flight writes.
    pub fn gc(&self, referenced: &HashSet<String>, grace_days: u64) -> Result<usize> {
        if !self.root.is_dir() {
            return Ok(0);
        }
        let grace = std::time::Duration::from_secs(grace_days.saturating_mul(24 * 60 * 60));
        let now = std::time::SystemTime::now();
        let mut removed = 0usize;
        let bucket_entries = fs::read_dir(&self.root).map_err(|error| {
            GrainError::io_reason("object_gc", format!("读取对象目录失败：{error}"))
        })?;
        for bucket in bucket_entries {
            let bucket = bucket.map_err(|error| {
                GrainError::io_reason("object_gc", format!("读取对象桶失败：{error}"))
            })?;
            let bucket_path = bucket.path();
            if !bucket
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let entries = fs::read_dir(&bucket_path).map_err(|error| {
                GrainError::io_reason("object_gc", format!("读取对象桶失败：{error}"))
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    GrainError::io_reason("object_gc", format!("读取对象条目失败：{error}"))
                })?;
                let file_type = entry.file_type().map_err(|error| {
                    GrainError::io_reason("object_gc", format!("读取对象类型失败：{error}"))
                })?;
                if !file_type.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if referenced.contains(&name) {
                    continue;
                }
                if grace_days > 0 {
                    let modified = entry
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    let age = now.duration_since(modified).unwrap_or_default();
                    if age < grace {
                        continue;
                    }
                }
                fs::remove_file(entry.path()).map_err(|error| {
                    GrainError::io_reason(
                        "object_gc",
                        format!("删除无引用对象失败 {}: {error}", entry.path().display()),
                    )
                })?;
                removed += 1;
            }
            // Best effort: an empty bucket adds no value.
            let _ = fs::remove_dir(&bucket_path);
        }
        Ok(removed)
    }

    /// Total bytes of all object files (as stored on disk, including headers).
    pub fn total_bytes(&self) -> Result<u64> {
        if !self.root.is_dir() {
            return Ok(0);
        }
        let mut total = 0u64;
        let buckets = fs::read_dir(&self.root).map_err(|error| {
            GrainError::io_reason("object_usage", format!("读取对象目录失败：{error}"))
        })?;
        for bucket in buckets {
            let bucket = bucket.map_err(|error| {
                GrainError::io_reason("object_usage", format!("读取对象桶失败：{error}"))
            })?;
            if !bucket
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let entries = fs::read_dir(bucket.path()).map_err(|error| {
                GrainError::io_reason("object_usage", format!("读取对象桶失败：{error}"))
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    GrainError::io_reason("object_usage", format!("读取对象条目失败：{error}"))
                })?;
                if entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                {
                    total += entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
                }
            }
        }
        Ok(total)
    }
}

/// True when `value` is a lowercase 64-char hex SHA-256 string.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn integrity_error(message: impl Into<String>) -> GrainError {
    GrainError::io_reason("object_integrity", message)
}

/// Encode bytes with the documented one-byte header.
fn encode_object(bytes: &[u8], zstd: bool) -> Result<Vec<u8>> {
    if zstd {
        let compressed = zstd::encode_all(bytes, ZSTD_LEVEL).map_err(|error| {
            GrainError::io_reason("object_write", format!("zstd 压缩失败：{error}"))
        })?;
        let mut encoded = Vec::with_capacity(compressed.len() + 1);
        encoded.push(HEADER_ZSTD);
        encoded.extend_from_slice(&compressed);
        Ok(encoded)
    } else {
        let mut encoded = Vec::with_capacity(bytes.len() + 1);
        encoded.push(HEADER_RAW);
        encoded.extend_from_slice(bytes);
        Ok(encoded)
    }
}

fn decode_object(encoded: &[u8], sha256: &str) -> Result<Vec<u8>> {
    let Some((&header, payload)) = encoded.split_first() else {
        return Err(integrity_error(format!(
            "权威对象为空（sha256={sha256}）；对象已损坏"
        )));
    };
    match header {
        HEADER_RAW => Ok(payload.to_vec()),
        HEADER_ZSTD => zstd::decode_all(payload).map_err(|error| {
            integrity_error(format!("权威对象解压失败（sha256={sha256}）：{error}"))
        }),
        other => Err(integrity_error(format!(
            "权威对象头非法 0x{other:02x}（sha256={sha256}）；对象已损坏"
        ))),
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// SHA-256 of a file's bytes, streaming (used for drift classification).
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).map_err(|error| {
        GrainError::io_reason("io", format!("读取文件失败 {}: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            GrainError::io_reason("io", format!("读取文件失败 {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempdir().unwrap();
        let store = ObjectStore::new(dir.path().join("objects"), false);
        (dir, store)
    }

    #[test]
    fn put_is_content_addressed_and_dedupes() {
        let (_dir, store) = store();
        let sha = store.put(b"hello").unwrap();
        assert_eq!(sha, sha256_hex(b"hello"));
        assert!(store.has(&sha));
        assert_eq!(store.get(&sha).unwrap(), b"hello");
        assert_eq!(store.size_of(&sha).unwrap(), 5);

        let again = store.put(b"hello").unwrap();
        assert_eq!(again, sha);
        let bucket = store.root().join(&sha[..2]);
        let files: Vec<_> = std::fs::read_dir(bucket).unwrap().collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn missing_object_returns_io_object_integrity() {
        let (_dir, store) = store();
        let missing = sha256_hex(b"never stored");
        let error = store.get(&missing).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("object_integrity"));
    }

    #[test]
    fn corrupt_object_returns_io_object_integrity() {
        let (_dir, store) = store();
        let sha = store.put(b"original").unwrap();
        let path = store.object_path(&sha);
        std::fs::write(&path, b"\x00tampered").unwrap();
        let error = store.get(&sha).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("object_integrity"));

        // put repairs the corrupt object instead of silently deduping to it.
        let repaired = store.put(b"original").unwrap();
        assert_eq!(repaired, sha);
        assert_eq!(store.get(&sha).unwrap(), b"original");
    }

    #[test]
    fn object_with_bad_header_is_rejected() {
        let (_dir, store) = store();
        let sha = store.put(b"payload").unwrap();
        std::fs::write(store.object_path(&sha), b"\x7fpayload").unwrap();
        let error = store.get(&sha).unwrap_err();
        assert_eq!(error.reason(), Some("object_integrity"));
    }

    #[test]
    fn zstd_objects_round_trip_and_keep_raw_size() {
        let dir = tempdir().unwrap();
        let store = ObjectStore::new(dir.path().join("objects"), true);
        let payload = b"compressed payload ".repeat(1000);
        let sha = store.put(&payload).unwrap();
        assert_eq!(store.get(&sha).unwrap(), payload);
        assert_eq!(store.size_of(&sha).unwrap(), payload.len() as u64);
        // On-disk size carries the header and the compressed stream.
        assert!(store.total_bytes().unwrap() < payload.len() as u64);
    }

    #[test]
    fn gc_keeps_referenced_and_fresh_unreferenced_objects() {
        let (_dir, store) = store();
        let referenced = store.put(b"referenced").unwrap();
        let orphan = store.put(b"orphan").unwrap();
        let refs: HashSet<String> = [referenced.clone()].into_iter().collect();

        // grace: fresh orphan is kept.
        assert_eq!(store.gc(&refs, 7).unwrap(), 0);
        assert!(store.has(&orphan));

        // zero grace: orphan removed, referenced kept.
        assert_eq!(store.gc(&refs, 0).unwrap(), 1);
        assert!(!store.has(&orphan));
        assert!(store.has(&referenced));
    }

    #[test]
    fn total_bytes_and_sha256_file_are_consistent() {
        let dir = tempdir().unwrap();
        let store = ObjectStore::new(dir.path().join("objects"), false);
        assert_eq!(store.total_bytes().unwrap(), 0);
        store.put(b"abc").unwrap();
        // raw object = 1-byte header + payload
        assert_eq!(store.total_bytes().unwrap(), 4);

        let file = dir.path().join("file.bin");
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(sha256_file(&file).unwrap(), sha256_hex(b"abc"));
        assert!(sha256_file(&dir.path().join("missing.bin")).is_err());
    }

    #[test]
    fn invalid_sha_is_rejected_without_touching_the_filesystem() {
        let (_dir, store) = store();
        assert!(!store.has("../../etc/passwd"));
        let error = store.get("../escape").unwrap_err();
        assert_eq!(error.reason(), Some("object_integrity"));
    }
}
