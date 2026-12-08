//! Package limits and planning arithmetic (`docs/architecture.md` §6.8).
//!
//! Every limit is checked against the snapshot **before** the first byte is
//! written, so a limit violation is a zero-write `E_INVALID` (`size_limit`).
//! The planner works with conservative upper bounds (uncompressed bytes + the
//! worst-case DEFLATE expansion + zip header/bookkeeping overhead); the writer
//! still asserts the real file size afterwards and refuses to ship an oversized
//! part (design D4).

use std::io;

use crate::config::Settings;
use crate::error::{ErrorContext, GrainError, Result};

use super::snapshot::SnapshotEntry;
use super::{
    MAX_CONTENT_FILES, MAX_CONTENT_FILE_BYTES, MAX_MANIFEST_BYTES, MAX_PART_MAX_BYTES,
    MIN_PART_MAX_BYTES, PART_FILE_PREFIX, PART_FILE_SUFFIX, SIZE_LIMIT_REASON,
};

/// Serialized bytes of the zip central directory + EOCD + slack per volume.
pub(super) const PART_TAIL_BYTES: u64 = 1024;

/// Worst-case DEFLATE expansion of `data` bytes (raw deflate adds about 5 bytes
/// per 16 KiB block) plus a fixed safety margin.
fn deflate_slack(data_len: u64) -> u64 {
    data_len / 16_384 * 5 + 12
}

/// Conservative upper bound of one archive entry: data bytes + worst-case
/// compression expansion + local header (30) + central header (46) + two name
/// copies + slack.
pub(super) fn entry_upper_bound(name: &str, data_len: u64) -> u64 {
    let name_len = name.len() as u64;
    data_len
        .saturating_add(deflate_slack(data_len))
        .saturating_add(76 + 2 * name_len + 128)
}

/// `size_limit` error (`E_INVALID`, `data.context.reason = size_limit`).
pub(super) fn size_limit(message: impl Into<String>) -> GrainError {
    GrainError::invalid(message).with_context(ErrorContext {
        reason: Some(SIZE_LIMIT_REASON.to_string()),
        ..Default::default()
    })
}

/// Enforce the documented 8 MiB manifest cap on an already-serialized file.
pub(super) fn enforce_manifest_limit(kind: &str, len: usize) -> Result<()> {
    let cap = manifest_cap(kind);
    if len as u64 > cap {
        let cap_text = if cap == MAX_MANIFEST_BYTES {
            "8 MiB".to_string()
        } else {
            format!("{cap} 字节（测试注入上限）")
        };
        return Err(size_limit(format!(
            "{kind} 超过 {cap_text} 上限（实际 {len} 字节）；请减少内容文件数量后重试"
        )));
    }
    Ok(())
}

/// Effective manifest cap for `kind`; tests may lower it per file name to
/// exercise the post-volume-write `backup.json` failure path (task W3).
fn manifest_cap(kind: &str) -> u64 {
    #[cfg(test)]
    if let Some(cap) = test_cap::get(kind) {
        return cap;
    }
    let _ = kind;
    MAX_MANIFEST_BYTES
}

/// Test-only manifest cap override (thread local: one export at a time per test
/// thread). Production builds have no override.
#[cfg(test)]
pub(super) mod test_cap {
    use std::cell::RefCell;

    thread_local! {
        static CAP: RefCell<Option<(&'static str, u64)>> = const { RefCell::new(None) };
    }

    pub(crate) fn get(kind: &str) -> Option<u64> {
        CAP.with(|cap| match *cap.borrow() {
            Some((name, limit)) if name == kind => Some(limit),
            _ => None,
        })
    }

    /// Override the cap of one manifest file for this test thread; returns a
    /// guard that restores the production value on drop.
    pub(crate) fn override_cap(kind: &'static str, limit: u64) -> CapGuard {
        CAP.with(|cap| *cap.borrow_mut() = Some((kind, limit)));
        CapGuard
    }

    pub(crate) struct CapGuard;

    impl Drop for CapGuard {
        fn drop(&mut self) {
            CAP.with(|cap| *cap.borrow_mut() = None);
        }
    }
}

/// Limits resolved once per export: settings defaults plus the optional
/// `--part-max-bytes` override (which must stay inside appendix A's range).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EffectiveLimits {
    pub(super) part_max_bytes: u64,
    pub(super) max_bytes: u64,
    pub(super) max_parts: u64,
    pub(super) min_free_bytes: u64,
    /// Zip64 is needed when the configured part limit itself may exceed the
    /// classic 4 GiB archive bounds (`§6.8`).
    pub(super) zip64: bool,
}

pub(super) fn resolve_limits(
    settings: &Settings,
    part_max_override: Option<u64>,
) -> Result<EffectiveLimits> {
    let part_max_bytes = match part_max_override {
        Some(value) => {
            if !(MIN_PART_MAX_BYTES..=MAX_PART_MAX_BYTES).contains(&value) {
                return Err(GrainError::invalid_field(
                    "partMaxBytes",
                    format!(
                        "partMaxBytes 必须在 {MIN_PART_MAX_BYTES}..={MAX_PART_MAX_BYTES} 字节之间\
                         （1 MiB–64 GiB），实际 {value}"
                    ),
                ));
            }
            value
        }
        None => settings.backup_part_max_bytes(),
    };
    Ok(EffectiveLimits {
        part_max_bytes,
        max_bytes: settings.backup_max_bytes(),
        max_parts: settings.backup_max_parts(),
        min_free_bytes: settings.storage_min_free_bytes(),
        zip64: part_max_bytes > super::ZIP64_THRESHOLD_BYTES,
    })
}

/// Count/size limits that must hold before planning (`§6.8`).
pub(super) fn validate_content_limits(entries: &[SnapshotEntry]) -> Result<()> {
    if entries.len() as u64 > MAX_CONTENT_FILES {
        return Err(size_limit(format!(
            "内容文件数 {} 超过上限 {MAX_CONTENT_FILES}（§6.8）；请减少文件或拆分备份",
            entries.len()
        )));
    }
    for entry in entries {
        if entry.size > MAX_CONTENT_FILE_BYTES {
            return Err(size_limit(format!(
                "文件 {} 大小 {} 字节超过单文件上限 {MAX_CONTENT_FILE_BYTES}（§6.8）",
                entry.path, entry.size
            )));
        }
    }
    Ok(())
}

/// `part-<四种零填充序号>.zip` (`part-0001.zip`): the only volume naming the
/// writer/cleaner may create or delete (`§6.8`).
pub(super) fn part_file_name(index: usize) -> String {
    format!("{PART_FILE_PREFIX}{index:04}{PART_FILE_SUFFIX}")
}

/// Strict volume-name parser: `part-` + exactly four ASCII digits + `.zip`.
/// Anything else (including `part-0001.zip.tmp-x`) is someone else's file and
/// must never be deleted by the stale-parts cleanup.
pub(super) fn parse_part_file_name(name: &str) -> Option<usize> {
    let rest = name
        .strip_prefix(PART_FILE_PREFIX)?
        .strip_suffix(PART_FILE_SUFFIX)?;
    if rest.len() != 4 || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Map a raw OS write error to the documented `disk_full` reason. Returns
/// `false` for any other I/O error so the caller keeps the real cause.
pub(super) fn is_disk_full(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        // ENOSPC
        matches!(error.raw_os_error(), Some(28))
    }
    #[cfg(windows)]
    {
        // ERROR_HANDLE_DISK_FULL (39) / ERROR_DISK_FULL (112)
        matches!(error.raw_os_error(), Some(39) | Some(112))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}
