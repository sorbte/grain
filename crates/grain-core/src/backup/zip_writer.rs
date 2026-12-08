//! Deterministic streaming zip writer for backup package volumes
//! (`docs/architecture.md` §6.8; design D3).
//!
//! Every entry is written with explicitly fixed metadata so the same content
//! produces the same bytes on repeated runs and across Windows/Linux:
//!
//! - entry order is the caller's order (the planner/manifest view is sorted by
//!   `path` code point, so all entries of a volume are emitted in that order);
//! - mtime fixed to the package `createdAt` (DOS time, 2-second resolution;
//!   before 1980 clamps to 1980-01-01);
//! - permissions fixed to `0644`;
//! - `version made by` system byte fixed to `System::Unix` (otherwise the crate
//!   writes the host system: Dos on Windows, Unix on Linux — a cross-platform
//!   byte difference);
//! - fixed `Deflated` method + compression level 6;
//! - forward-slash names, no entry comments, no platform extra fields;
//! - `large_file(true)` (Zip64) only when the configured part limit exceeds the
//!   classic 4 GiB threshold.
//!
//! Object bytes are streamed and hashed while being written; the whole package
//! never lives in memory (§9.2).

use std::io::{Read, Seek, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::objects::ObjectStore;
use crate::storage::quota::DISK_FULL_REASON;

use super::limits::is_disk_full;
use super::snapshot::verify_vault_bytes;
use super::{
    BACKUP_WRITE_REASON, BACKUP_ZIP_REASON, OBJECT_INTEGRITY_REASON, SNAPSHOT_READ_REASON,
    VAULT_INTEGRITY_REASON,
};

/// Fixed DEFLATE level (design D3): keeps bytes deterministic and fast enough
/// for 2 GiB volumes.
pub(super) const DEFLATE_LEVEL: i64 = 6;

/// Unix file mode stored in every entry (`§6.8`: files `0644`; directories are
/// not written as entries).
pub(super) const ENTRY_PERMISSIONS: u32 = 0o644;

/// Bounded streaming buffer; at most one buffer exists per volume write.
pub(super) const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Where one archive member's bytes come from.
#[derive(Debug)]
pub(super) enum MemberData<'a> {
    /// Immutable content object read by `sha256` from the object store.
    Object,
    /// `secrets/.vault/**` file re-read from disk (bytes verified against the
    /// snapshot hash).
    VaultFile(&'a Path),
    /// In-memory metadata file (`manifest.json`, `backup.json`,
    /// `authority.json`).
    Inline(&'a [u8]),
}

/// One archive member (the `files[]` fields plus a byte source).
#[derive(Debug)]
pub(super) struct Member<'a> {
    pub(super) path: &'a str,
    pub(super) sha256: &'a str,
    pub(super) size: u64,
    pub(super) data: MemberData<'a>,
}

/// Write one complete zip volume and return the underlying writer (so the
/// caller can `sync_all` a file); errors are stable `E_IO` codes with no
/// absolute host paths in the message.
pub(super) fn write_zip_volume<W: Write + Seek>(
    writer: W,
    members: &[Member<'_>],
    objects: &ObjectStore,
    created_at: &str,
    large_file: bool,
) -> Result<W> {
    let modified = dos_datetime(created_at)?;
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(DEFLATE_LEVEL))
        .unix_permissions(ENTRY_PERMISSIONS)
        .last_modified_time(modified)
        // `version made by` is written into the central directory; pinning it to
        // Unix keeps Windows and Linux archives byte-identical (design D3).
        .system(zip::System::Unix)
        .large_file(large_file);
    let mut zip = zip::ZipWriter::new(writer);
    let mut buffer = vec![0u8; STREAM_BUFFER_BYTES];
    for member in members {
        zip.start_file(member.path, options).map_err(zip_error)?;
        match &member.data {
            MemberData::Inline(bytes) => {
                if bytes.len() as u64 != member.size {
                    return Err(GrainError::io_reason(
                        BACKUP_WRITE_REASON,
                        format!("清单 {} 大小与计划不一致", member.path),
                    ));
                }
                zip.write_all(bytes).map_err(io_error)?;
            }
            MemberData::Object => {
                write_verified_object(&mut zip, member, objects, &mut buffer)?;
            }
            MemberData::VaultFile(path) => {
                write_verified_vault(&mut zip, member, path, &mut buffer)?;
            }
        }
        maybe_hold_streaming_for_test();
    }
    zip.finish().map_err(zip_error)
}

/// Debug-build-only deterministic seam for the local-daemon spec scenario
/// "Long export does not block writes" (task W2).
///
/// When `GRAIN_TEST_BACKUP_STREAM_HOLD=<prefix>` is set, the first archive entry
/// written by the process signals `<prefix>.started` and then waits (bounded) for
/// `<prefix>.release` to appear. An e2e test uses the pause to prove a concurrent
/// business write succeeds while the export streams. Release builds compile this
/// to nothing (`debug_assertions` off), so production behavior is unchanged.
fn maybe_hold_streaming_for_test() {
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HELD: AtomicBool = AtomicBool::new(false);
        let Ok(prefix) = std::env::var("GRAIN_TEST_BACKUP_STREAM_HOLD") else {
            return;
        };
        if prefix.is_empty() || HELD.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = std::fs::write(format!("{prefix}.started"), b"1");
        let release = format!("{prefix}.release");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !Path::new(&release).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Stream frozen `createdAt` into a DOS timestamp (2 s resolution, 1980 clamp).
pub(super) fn dos_datetime(created_at: &str) -> Result<zip::DateTime> {
    use chrono::{Datelike, Timelike};

    let parsed = chrono::DateTime::parse_from_rfc3339(created_at).map_err(|error| {
        GrainError::io_reason(
            SNAPSHOT_READ_REASON,
            format!("备份时间戳非法（{created_at}）：{error}"),
        )
    })?;
    let utc = parsed.with_timezone(&chrono::Utc);
    let (year, month, day, hour, minute, second) = if utc.year() < 1980 {
        (1980, 1, 1, 0, 0, 0)
    } else if utc.year() > 2107 {
        (2107, 12, 31, 23, 59, 58)
    } else {
        (
            utc.year(),
            utc.month(),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second(),
        )
    };
    zip::DateTime::from_date_and_time(
        year as u16,
        month as u8,
        day as u8,
        hour as u8,
        minute as u8,
        second as u8,
    )
    .map_err(|error| {
        GrainError::io_reason(
            SNAPSHOT_READ_REASON,
            format!("备份时间戳无法表示为 zip 时间（{created_at}）：{error}"),
        )
    })
}

fn write_verified_object<R: Write + Seek>(
    zip: &mut zip::ZipWriter<R>,
    member: &Member<'_>,
    objects: &ObjectStore,
    buffer: &mut [u8],
) -> Result<()> {
    let mut reader = objects.stream(member.sha256)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let read = reader.read(buffer).map_err(|error| {
            GrainError::io_reason(
                OBJECT_INTEGRITY_REASON,
                format!(
                    "读取权威对象失败（sha256={}）；已删除半成品：{error}",
                    member.sha256
                ),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
        zip.write_all(&buffer[..read]).map_err(io_error)?;
    }
    let actual = hex::encode(hasher.finalize());
    if actual != member.sha256 || total != member.size {
        return Err(GrainError::io_reason(
            OBJECT_INTEGRITY_REASON,
            format!(
                "权威对象哈希不匹配（记录 {}，实际 {actual}；记录大小 {}，实际 {total}）；\
                 已删除半成品，请先修复权威库或从文件重建",
                member.sha256, member.size
            ),
        ));
    }
    Ok(())
}

fn write_verified_vault<R: Write + Seek>(
    zip: &mut zip::ZipWriter<R>,
    member: &Member<'_>,
    path: &Path,
    buffer: &mut [u8],
) -> Result<()> {
    let mut file = std::fs::File::open(path).map_err(|error| {
        GrainError::io_reason(
            VAULT_INTEGRITY_REASON,
            format!(
                "读取 vault 文件失败（{}）；已删除半成品：{error}",
                member.path
            ),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let read = file.read(buffer).map_err(|error| {
            GrainError::io_reason(
                VAULT_INTEGRITY_REASON,
                format!(
                    "读取 vault 文件失败（{}）；已删除半成品：{error}",
                    member.path
                ),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
        zip.write_all(&buffer[..read]).map_err(io_error)?;
    }
    let actual = hex::encode(hasher.finalize());
    verify_vault_bytes(member.path, member.sha256, &actual, member.size, total)
}

/// Map a raw write error: `ENOSPC`/`ERROR_DISK_FULL` become the documented
/// `E_IO disk_full`; everything else keeps an actionable I/O message.
pub(super) fn io_error(error: std::io::Error) -> GrainError {
    if is_disk_full(&error) {
        return GrainError::io_reason(
            DISK_FULL_REASON,
            format!("磁盘空间不足，导出已中止并删除半成品：{error}"),
        );
    }
    GrainError::io_reason(BACKUP_WRITE_REASON, format!("写出备份包失败：{error}"))
}

fn zip_error(error: zip::result::ZipError) -> GrainError {
    match error {
        zip::result::ZipError::Io(error) => io_error(error),
        other => GrainError::io_reason(BACKUP_ZIP_REASON, format!("写出 zip 失败：{other}")),
    }
}
