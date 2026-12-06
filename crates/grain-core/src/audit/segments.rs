//! Audit segment paths, listing and bounded tail reads.
//!
//! Segments are `audit.jsonl` (current) and `audit.jsonl.<N>` where `.1` is the
//! newest rotated segment and higher ordinals are older
//! (`docs/architecture.md` §5.7). Numbering holes are tolerated everywhere:
//! they are normal history from an interrupted rotation, not corruption.

#[cfg(all(test, target_os = "linux"))]
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::{GrainError, Result};
use crate::platform;

use super::format::MAX_LINE_BYTES;

/// Current audit segment file name below `.grain/`.
pub(crate) const CURRENT_NAME: &str = "audit.jsonl";

const ROTATED_PREFIX: &str = "audit.jsonl.";
const TAIL_CHUNK_BYTES: u64 = 16 * 1024;

pub(crate) fn current_path(grain_dir: &Path) -> PathBuf {
    grain_dir.join(CURRENT_NAME)
}

pub(crate) fn rotated_path(grain_dir: &Path, ordinal: u64) -> PathBuf {
    grain_dir.join(format!("{ROTATED_PREFIX}{ordinal}"))
}

pub(crate) fn segment_name(ordinal: Option<u64>) -> String {
    match ordinal {
        None => CURRENT_NAME.to_string(),
        Some(ordinal) => format!("{ROTATED_PREFIX}{ordinal}"),
    }
}

/// Existing audit files in `.grain/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SegmentListing {
    /// Rotated segments by ordinal (`.1` is the newest rotated segment).
    pub rotated: BTreeMap<u64, PathBuf>,
    /// Whether a regular current file exists.
    pub has_current: bool,
}

impl SegmentListing {
    pub(crate) fn ordinals(&self) -> Vec<u64> {
        self.rotated.keys().copied().collect()
    }
}

/// List the audit files without creating or modifying anything.
pub(crate) fn list(grain_dir: &Path) -> Result<SegmentListing> {
    let mut listing = SegmentListing::default();
    let entries = match fs::read_dir(grain_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
        Err(error) => {
            return Err(GrainError::io_reason(
                "audit_list",
                format!("读取审计目录失败 {}：{error}", grain_dir.display()),
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason(
                "audit_list",
                format!("读取审计目录项失败 {}：{error}", grain_dir.display()),
            )
        })?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == CURRENT_NAME {
            if path.is_file() {
                listing.has_current = true;
            }
            continue;
        }
        let Some(ordinal_text) = name.strip_prefix(ROTATED_PREFIX) else {
            continue;
        };
        let Ok(ordinal) = ordinal_text.parse::<u64>() else {
            continue;
        };
        if ordinal >= 1 && path.is_file() {
            listing.rotated.insert(ordinal, path);
        }
    }
    Ok(listing)
}

/// One segment in a documented read order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentFile {
    /// `None` for the current segment, `Some(N)` for `audit.jsonl.N`.
    pub ordinal: Option<u64>,
    pub name: String,
    pub path: PathBuf,
}

impl SegmentFile {
    /// Sort key: rotated ordinal with the current segment at `0` (newest).
    pub(crate) fn order_key(&self) -> u64 {
        self.ordinal.unwrap_or(0)
    }
}

/// Oldest first: `.N`, …, `.1`, current (`docs/architecture.md` §5.7 read
/// order; skipped ordinals keep their position).
pub(crate) fn ordered_oldest_first(grain_dir: &Path, listing: &SegmentListing) -> Vec<SegmentFile> {
    let mut files: Vec<SegmentFile> = listing
        .rotated
        .iter()
        .rev()
        .map(|(ordinal, path)| SegmentFile {
            ordinal: Some(*ordinal),
            name: segment_name(Some(*ordinal)),
            path: path.clone(),
        })
        .collect();
    if listing.has_current {
        files.push(current_segment(grain_dir));
    }
    files
}

/// Newest first: current, `.1`, …, `.N`.
pub(crate) fn ordered_newest_first(grain_dir: &Path, listing: &SegmentListing) -> Vec<SegmentFile> {
    let mut files: Vec<SegmentFile> = Vec::new();
    if listing.has_current {
        files.push(current_segment(grain_dir));
    }
    files.extend(listing.rotated.iter().map(|(ordinal, path)| SegmentFile {
        ordinal: Some(*ordinal),
        name: segment_name(Some(*ordinal)),
        path: path.clone(),
    }));
    files
}

fn current_segment(grain_dir: &Path) -> SegmentFile {
    SegmentFile {
        ordinal: None,
        name: CURRENT_NAME.to_string(),
        path: current_path(grain_dir),
    }
}

/// Shape of the bytes after the last newline of the current segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrailingState {
    /// Zero-length file.
    Empty,
    /// File ends with `\n`: every line is complete.
    EndsWithNewline,
    /// File ends with a fragment that is not newline-terminated.
    Fragment {
        /// Offset just after the last `\n` (0 when the file has no newline).
        complete_len: u64,
        /// Bytes of the fragment, empty when `too_long`.
        bytes: Vec<u8>,
        too_long: bool,
    },
}

impl TrailingState {
    /// Length of the newline-terminated prefix of the file.
    pub(crate) fn complete_len(&self, file_len: u64) -> u64 {
        match self {
            Self::Empty => 0,
            Self::EndsWithNewline => file_len,
            Self::Fragment { complete_len, .. } => *complete_len,
        }
    }
}

/// Inspect how the current segment ends, without modifying it.
pub(crate) fn inspect_trailing(path: &Path) -> Result<TrailingState> {
    let mut file = File::open(path).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("打开审计文件失败 {}：{error}", path.display()),
        )
    })?;
    let len = file
        .metadata()
        .map_err(|error| {
            GrainError::io_reason(
                "audit_read",
                format!("读取审计文件元数据失败 {}：{error}", path.display()),
            )
        })?
        .len();
    if len == 0 {
        return Ok(TrailingState::Empty);
    }
    let last_byte = read_at(&mut file, len - 1, 1, path)?;
    if last_byte.as_slice() == b"\n" {
        return Ok(TrailingState::EndsWithNewline);
    }
    let last_newline = find_last_newline(&mut file, len, path)?;
    let complete_len = last_newline.map(|offset| offset + 1).unwrap_or(0);
    let fragment_len = len - complete_len;
    if fragment_len > MAX_LINE_BYTES as u64 {
        return Ok(TrailingState::Fragment {
            complete_len,
            bytes: Vec::new(),
            too_long: true,
        });
    }
    let bytes = read_at(&mut file, complete_len, fragment_len as usize, path)?;
    Ok(TrailingState::Fragment {
        complete_len,
        bytes,
        too_long: false,
    })
}

/// Last newline-terminated line of a segment, without its newline.
///
/// `None` when the file has no complete line. The trailing (possibly partial)
/// bytes after the last newline are ignored; a complete line longer than
/// [`MAX_LINE_BYTES`] is rejected so a corrupt file cannot force an unbounded
/// allocation.
pub(crate) fn last_complete_line(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut file = File::open(path).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("打开审计文件失败 {}：{error}", path.display()),
        )
    })?;
    let len = file
        .metadata()
        .map_err(|error| {
            GrainError::io_reason(
                "audit_read",
                format!("读取审计文件元数据失败 {}：{error}", path.display()),
            )
        })?
        .len();
    if len == 0 {
        return Ok(None);
    }
    let Some(last_newline) = find_last_newline(&mut file, len, path)? else {
        return Ok(None);
    };
    let previous_newline = find_last_newline(&mut file, last_newline, path)?;
    let start = previous_newline.map(|offset| offset + 1).unwrap_or(0);
    let line_len = last_newline - start;
    if line_len > MAX_LINE_BYTES as u64 {
        return Err(GrainError::io_reason(
            "audit_line_too_long",
            format!(
                "审计行超过 {MAX_LINE_BYTES} 字节，无法安全读取：{}",
                path.display()
            ),
        ));
    }
    Ok(Some(read_at(&mut file, start, line_len as usize, path)?))
}

fn read_at(file: &mut File, offset: u64, len: usize, path: &Path) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; len];
    file.seek(SeekFrom::Start(offset)).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("定位审计文件失败 {}：{error}", path.display()),
        )
    })?;
    file.read_exact(&mut bytes).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("读取审计文件失败 {}：{error}", path.display()),
        )
    })?;
    Ok(bytes)
}

/// Rightmost `\n` at an offset `< before`, scanning backwards in bounded chunks.
fn find_last_newline(file: &mut File, before: u64, path: &Path) -> Result<Option<u64>> {
    let mut end = before;
    let mut chunk = vec![0u8; TAIL_CHUNK_BYTES as usize];
    while end > 0 {
        let start = end.saturating_sub(TAIL_CHUNK_BYTES);
        let len = (end - start) as usize;
        file.seek(SeekFrom::Start(start)).map_err(|error| {
            GrainError::io_reason(
                "audit_read",
                format!("定位审计文件失败 {}：{error}", path.display()),
            )
        })?;
        file.read_exact(&mut chunk[..len]).map_err(|error| {
            GrainError::io_reason(
                "audit_read",
                format!("读取审计文件失败 {}：{error}", path.display()),
            )
        })?;
        if let Some(position) = chunk[..len].iter().rposition(|byte| *byte == b'\n') {
            return Ok(Some(start + position as u64));
        }
        end = start;
    }
    Ok(None)
}

/// Persist the directory entry of a newly created or rotated audit segment.
///
/// Linux: a failure is reported as `E_IO`/`dir_fsync_failed` and the caller MUST
/// NOT report the append as durable (`docs/architecture.md` §5.11). Windows has
/// no documented directory fsync: the flush is best effort only and the §5.11
/// power-loss window is documented instead of being claimed as durable.
pub(crate) fn sync_dir(grain_dir: &Path) -> Result<()> {
    #[cfg(all(test, target_os = "linux"))]
    if take_injected_dir_fsync_failure() {
        return Err(GrainError::io_reason(
            platform::DIR_FSYNC_FAILED_REASON,
            format!(
                "审计目录 fsync 失败（测试注入），写入未持久化：{}",
                grain_dir.display()
            ),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        platform::fsync_dir(grain_dir).map_err(|error| {
            GrainError::io_reason(
                platform::DIR_FSYNC_FAILED_REASON,
                format!(
                    "审计目录 fsync 失败，写入未持久化（不报告成功）：{}：{}",
                    grain_dir.display(),
                    error.message
                ),
            )
        })
    }
    #[cfg(windows)]
    {
        // Best effort only (§5.11/C-13): never report Windows directory
        // persistence as durable.
        let _ = platform::fsync_dir(grain_dir);
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = platform::fsync_dir(grain_dir);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static FAIL_DIR_FSYNC: Cell<u32> = const { Cell::new(0) };
}

/// Test-only fault injection: the next `count` audit directory fsyncs on this
/// thread fail with `E_IO`/`dir_fsync_failed` (`§11.2` acceptance 22).
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn fail_next_dir_fsync() {
    fail_next_dir_fsync_n(1);
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn fail_next_dir_fsync_n(count: u32) {
    FAIL_DIR_FSYNC.with(|flag| flag.set(count));
}

#[cfg(all(test, target_os = "linux"))]
fn take_injected_dir_fsync_failure() -> bool {
    FAIL_DIR_FSYNC.with(|flag| {
        let remaining = flag.get();
        if remaining == 0 {
            return false;
        }
        flag.set(remaining - 1);
        true
    })
}
