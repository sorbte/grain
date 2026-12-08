//! Content-addressed object store: `.grain/authority/objects/<xx>/<sha256>`
//! (`docs/architecture.md` §5.5). Notes are always read from here, never from
//! the working-tree file, so external modifications cannot leak into reads.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::platform;

/// Object header identifying the on-disk encoding (`§5.5`).
const HEADER_RAW: u8 = 0x00;
const HEADER_ZSTD: u8 = 0x01;

/// zstd compression level for new objects (deterministic for stable bytes).
const ZSTD_LEVEL: i32 = 3;

// ---------------------------------------------------------------------------
// In-process snapshot pins (`§5.5`/§6.8, `p2-backup-export` design D6)
// ---------------------------------------------------------------------------

/// Process-wide pin registry for object / `.vault` bytes referenced by a
/// long-running snapshot such as a backup export.
///
/// `docs/architecture.md` §5.5 keeps an object alive while it is referenced by
/// `files`, `trash`, unfinished `intents` **or an export/share snapshot
/// manifest**; §6.8 requires that objects and `secrets/.vault/**` files
/// referenced by an export snapshot are not removed by cleanup/GC while the
/// export streams. The future object GC (`storage.objectGcDays`, P4) and any
/// cleanup implementation MUST consult this registry (see [`ObjectStore::gc`],
/// which honours it); the registry is deliberately process-local because a
/// snapshot only exists inside this process.
///
/// Tokens are opaque strings: object `sha256` values for object-store entries
/// and absolute path strings for `secrets/.vault/**` files. Pins are
/// reference-counted, so concurrent snapshots that pin the same token do not
/// release each other's protection.
#[derive(Debug, Default)]
pub struct PinSet {
    pins: Mutex<HashMap<String, u32>>,
}

impl PinSet {
    /// New empty registry. Callers normally keep one `Arc<PinSet>` per engine.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Pin every token and return a guard that releases them on `Drop`.
    ///
    /// On the `Arc<PinSet>` receiver so the guard can outlive the borrow and
    /// release from whichever thread drops it.
    pub fn pin(self: &Arc<Self>, tokens: impl IntoIterator<Item = String>) -> PinGuard {
        let tokens: Vec<String> = tokens.into_iter().collect();
        {
            let mut pins = self.pins.lock();
            for token in &tokens {
                *pins.entry(token.clone()).or_insert(0) += 1;
            }
        }
        PinGuard {
            pins: Arc::clone(self),
            tokens,
        }
    }

    /// Whether `token` is currently pinned by at least one live guard.
    pub fn contains(&self, token: &str) -> bool {
        self.pins.lock().contains_key(token)
    }

    /// Number of distinct pinned tokens.
    pub fn len(&self) -> usize {
        self.pins.lock().len()
    }

    /// True when no snapshot currently pins anything.
    pub fn is_empty(&self) -> bool {
        self.pins.lock().is_empty()
    }

    /// Snapshot of the pinned tokens (e.g. for diagnostics/contract tests).
    pub fn pinned(&self) -> HashSet<String> {
        self.pins.lock().keys().cloned().collect()
    }

    fn release(&self, tokens: &[String]) {
        let mut pins = self.pins.lock();
        for token in tokens {
            if let Some(count) = pins.get_mut(token) {
                if *count <= 1 {
                    pins.remove(token);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

/// RAII guard returned by [`PinSet::pin`]; releases its tokens on `Drop` so
/// every success/failure/cancellation/panic path releases the pin.
#[derive(Debug)]
pub struct PinGuard {
    pins: Arc<PinSet>,
    tokens: Vec<String>,
}

impl PinGuard {
    /// Release the pins now instead of waiting for `Drop`. Idempotent.
    pub fn release(mut self) {
        self.release_inner();
    }

    /// Tokens protected by this guard.
    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    fn release_inner(&mut self) {
        if !self.tokens.is_empty() {
            let tokens = std::mem::take(&mut self.tokens);
            self.pins.release(&tokens);
        }
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// Object store rooted at `.grain/authority/objects`.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
    zstd: bool,
    pins: Arc<PinSet>,
}

impl ObjectStore {
    pub fn new(root: PathBuf, zstd: bool) -> Self {
        Self::with_pins(root, zstd, PinSet::new())
    }

    /// Store sharing an existing pin registry (the engine keeps one so snapshot
    /// guards and object GC see the same pins).
    pub fn with_pins(root: PathBuf, zstd: bool, pins: Arc<PinSet>) -> Self {
        Self { root, zstd, pins }
    }

    /// The snapshot pin registry consulted by [`ObjectStore::gc`].
    pub fn pins(&self) -> &Arc<PinSet> {
        &self.pins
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

    /// Open an object for streaming reads, decoding the storage encoding
    /// (raw/zstd) without loading the whole object into memory (§5.5/§9.2).
    ///
    /// The returned reader yields the original bytes (object header stripped);
    /// **the caller MUST hash what it reads and fail when it does not match the
    /// requested `sha256`** (the export does this while writing the zip entry).
    pub fn stream(&self, sha256: &str) -> Result<Box<dyn Read + Send>> {
        if !is_sha256_hex(sha256) {
            return Err(integrity_error(format!("对象 ID 非法：{sha256}")));
        }
        let path = self.object_path(sha256);
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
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
        let mut header = [0u8; 1];
        file.read_exact(&mut header).map_err(|error| {
            integrity_error(format!("权威对象为空或不可读（sha256={sha256}）：{error}"))
        })?;
        let buffered = std::io::BufReader::with_capacity(64 * 1024, file);
        match header[0] {
            HEADER_RAW => Ok(Box::new(buffered)),
            HEADER_ZSTD => zstd::stream::read::Decoder::new(buffered)
                .map(|decoder| Box::new(decoder) as Box<dyn Read + Send>)
                .map_err(|error| {
                    integrity_error(format!("权威对象解压失败（sha256={sha256}）：{error}"))
                }),
            other => Err(integrity_error(format!(
                "权威对象头非法 0x{other:02x}（sha256={sha256}）；对象已损坏"
            ))),
        }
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
    ///
    /// **Cleanup MUST respect snapshot pins** (`§5.5`/§6.8): an object whose
    /// `sha256` is pinned in this store's [`PinSet`] (e.g. by an in-flight backup
    /// export or share snapshot) is never deleted, even when absent from
    /// `referenced` and past the grace period.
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
                if self.pins.contains(&name) {
                    // A live snapshot (backup/share export) references these
                    // bytes; deleting them now would corrupt that snapshot.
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

    // -----------------------------------------------------------------------
    // Snapshot pins (`p2-backup-export` task 2.2): cleanup must respect pins.
    // -----------------------------------------------------------------------

    /// GC skips a pinned object even with an empty reference set and zero grace;
    /// dropping the guard (or releasing it explicitly) makes it collectable.
    #[test]
    fn gc_respects_snapshot_pins_until_guard_drop() {
        let (_dir, store) = store();
        let pinned = store.put(b"export snapshot bytes").unwrap();
        let orphan = store.put(b"unreferenced").unwrap();
        let refs: HashSet<String> = HashSet::new();

        let guard = store.pins().pin(vec![pinned.clone()]);
        assert!(store.pins().contains(&pinned));
        assert_eq!(store.pins().len(), 1);

        // Zero grace and no authority reference: only the pin keeps the object.
        assert_eq!(store.gc(&refs, 0).unwrap(), 1);
        assert!(store.has(&pinned), "pinned object must survive GC");
        assert!(!store.has(&orphan));

        drop(guard);
        assert!(store.pins().is_empty());
        assert_eq!(store.gc(&refs, 0).unwrap(), 1);
        assert!(!store.has(&pinned), "unpinned object becomes collectable");
    }

    /// Explicit `PinGuard::release` is equivalent to dropping the guard.
    #[test]
    fn pin_guard_release_is_idempotent() {
        let (_dir, store) = store();
        let sha = store.put(b"released").unwrap();
        let guard = store.pins().pin(vec![sha.clone()]);
        assert!(store.pins().contains(&sha));
        guard.release();
        assert!(store.pins().is_empty());
        assert_eq!(store.gc(&HashSet::new(), 0).unwrap(), 1);
        assert!(!store.has(&sha));
    }

    /// Pins are reference counted: overlapping exports that pin the same object
    /// do not release each other's protection, and concurrent pin/release from
    /// multiple threads leaves a consistent registry.
    #[test]
    fn pins_are_reference_counted_and_thread_safe() {
        let pins = PinSet::new();
        let token = "a".repeat(64);
        let first = pins.pin(vec![token.clone()]);
        let second = pins.pin(vec![token.clone()]);
        drop(first);
        assert!(
            pins.contains(&token),
            "second snapshot still pins the token"
        );
        drop(second);
        assert!(pins.is_empty());

        let shared = PinSet::new();
        let mut handles = Vec::new();
        for index in 0..8 {
            let pins = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                let token = format!("token-{index}");
                let guard = pins.pin(vec![token.clone()]);
                assert!(pins.contains(&token));
                drop(guard);
            }));
        }
        for handle in handles {
            handle.join().expect("pin worker");
        }
        assert!(shared.is_empty());
    }
}
