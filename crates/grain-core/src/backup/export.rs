//! Backup export entry points and output safety (`docs/architecture.md` §6.8;
//! design D1/D5/D7).
//!
//! ## Two-phase API (snapshot vs streaming)
//!
//! `backup export` must not hold the write lock while it streams: the daemon
//! submits only the snapshot phase to its writer thread and runs the streaming
//! phase elsewhere. Stage A therefore exposes the boundary explicitly:
//!
//! 1. [`Engine::backup_snapshot`] — **call from the writer thread** (or offline
//!    with exclusive ownership). Reads `files` rows, hashes
//!    `secrets/.vault/**`, detects unregistered disk files and registers the
//!    snapshot pins; milliseconds of work.
//! 2. [`Engine::export_backup_from_snapshot`] — call **after the write lock has
//!    been released** (blocking pool / CLI offline process). Streams immutable
//!    objects + pinned `.vault` files, plans the package, writes temp files,
//!    fsyncs, atomically replaces the target, cleans stale split volumes and
//!    releases the pin when the snapshot is dropped.
//!
//! [`Engine::export_backup`] is the convenience composition of both phases for
//! tests and offline callers that already own the data directory; a daemon must
//! use the two-phase form so business writes are only blocked for the snapshot.
//!
//! ## Safety properties
//!
//! - an existing target without `confirm` (`--yes`) is `E_CONFLICT` and is not
//!   modified (`§6.8`);
//! - every limit is checked before the first write (`E_INVALID`/`size_limit`,
//!   zero writes);
//! - free space is pre-checked (`E_IO`/`disk_full`, zero writes); a mid-write
//!   `ENOSPC` removes the partial output;
//! - output goes to a private temp file, then `fsync` + atomic replacement; the
//!   parent directory is fsynced on Linux (`E_IO`/`dir_fsync_failed` on failure)
//!   and the new product is removed rather than reported as success;
//! - output files are `0600` (`0700` for the split package directory) on Unix
//!   and get the private Windows DACL;
//! - `--yes` overwrite only deletes old `part-<NNNN>.zip` volumes listed in the
//!   previous `backup.json.parts[]` that are no longer referenced.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::normalize_absolute;
use crate::objects::sha256_file;
use crate::platform;
use crate::storage::quota::DISK_FULL_REASON;

use super::limits::parse_part_file_name;
use super::manifest::{self, BackupPart};
use super::plan::{plan_export, ExportPlan, PackageKind, PartPlan};
use super::snapshot::{take_snapshot, BackupSnapshot, SnapshotSource};
use super::zip_writer::{self, write_zip_volume, Member, MemberData};
use super::{
    BackupCounts, AUTHORITY_FILE_NAME, BACKUP_FILE_NAME, BACKUP_PLAN_REASON, BACKUP_TARGET_REASON,
    BACKUP_WRITE_REASON, CLEANUP_FAILED_REASON, MANIFEST_FILE_NAME, PART_OVERFLOW_REASON,
    TARGET_EXISTS_REASON,
};

/// Bytes kept reserved for buffered writers when sizing the disk pre-check.
const WRITE_SLACK_BYTES: u64 = 1024 * 1024;

/// Request for one `backup export` (CLI options / IPC params, `§6.8`/§7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupExportRequest {
    /// `.zip` → single package; anything else → split package directory.
    pub out: PathBuf,
    /// `--part-max-bytes` override (documented range 1 MiB–64 GiB).
    pub part_max_bytes: Option<u64>,
    /// `--yes`: allow replacing an existing target and cleaning stale volumes.
    pub confirm: bool,
}

impl BackupExportRequest {
    pub fn new(out: impl Into<PathBuf>) -> Self {
        Self {
            out: out.into(),
            part_max_bytes: None,
            confirm: false,
        }
    }

    pub fn with_part_max_bytes(mut self, bytes: u64) -> Self {
        self.part_max_bytes = Some(bytes);
        self
    }

    pub fn with_confirm(mut self, confirm: bool) -> Self {
        self.confirm = confirm;
        self
    }
}

/// Successful export result (`§7.4` return shape `{createdAt,counts,bytes,parts?,skipped}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupExportResult {
    pub created_at: String,
    pub counts: BackupCounts,
    /// Sum of the content file bytes (the package's payload size).
    pub bytes: u64,
    /// Split-package volumes (sorted by name); `None` for a single package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<BackupPart>>,
    /// Disk content entries excluded from the package (unregistered files,
    /// symbolic links). The package itself only contains authoritative entries.
    pub skipped: u64,
}

impl Engine {
    /// Convenience: snapshot + export in one call.
    ///
    /// The caller MUST own the write serialization for the snapshot window: the
    /// daemon uses [`Engine::backup_snapshot`] +
    /// [`Engine::export_backup_from_snapshot`] instead so the write lock covers
    /// only the snapshot (local-daemon spec: writes are blocked for
    /// milliseconds, not for the whole export).
    pub fn export_backup(&self, request: &BackupExportRequest) -> Result<BackupExportResult> {
        let target = resolve_target(&request.out)?;
        check_target(&target, request.confirm)?;
        let snapshot = self.backup_snapshot()?;
        self.export_backup_from_snapshot(snapshot, request)
    }

    /// Phase 1: take the authoritative snapshot under the writer serialization
    /// (`§6.8`; see the module docs for the exact call contract).
    pub fn backup_snapshot(&self) -> Result<BackupSnapshot> {
        take_snapshot(self)
    }

    /// Phase 2: stream and write the package, then release the snapshot pins.
    ///
    /// Safe to run off the writer thread: referenced object bytes are immutable
    /// and `.vault` bytes are re-verified against the snapshot hashes.
    pub fn export_backup_from_snapshot(
        &self,
        snapshot: BackupSnapshot,
        request: &BackupExportRequest,
    ) -> Result<BackupExportResult> {
        let target = resolve_target(&request.out)?;
        check_target(&target, request.confirm)?;
        let settings = self.effective_settings();
        let plan = plan_export(&snapshot, &settings, request.part_max_bytes, &target)?;
        ensure_export_space(self, &plan)?;
        let result = match plan.kind {
            PackageKind::Single => write_single_package(self, &plan, &snapshot),
            PackageKind::Split => write_split_package(self, &plan, &snapshot, request.confirm),
        };
        // The snapshot (and therefore its pin guard) is dropped here on every
        // path — success, error or panic — releasing the pins (`§6.8`).
        result
    }
}

/// Absolute normalized output path (`--out` may be relative).
fn resolve_target(out: &Path) -> Result<PathBuf> {
    if out.as_os_str().is_empty() {
        return Err(GrainError::invalid_field("out", "输出路径不能为空"));
    }
    let absolute = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                GrainError::io_reason(BACKUP_TARGET_REASON, format!("读取当前目录失败：{error}"))
            })?
            .join(out)
    };
    normalize_absolute(&absolute)
}

/// `--yes` gate (`§6.8`): an existing target without confirmation is
/// `E_CONFLICT`, is not modified and leaves no temp file.
fn check_target(target: &Path, confirm: bool) -> Result<()> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(GrainError::io_reason(
                BACKUP_TARGET_REASON,
                format!("无法读取输出目标（{}）：{error}", display_name(target)),
            ))
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(conflict_target(
            target,
            "输出目标是一个符号链接；为避免写到链接目标，请改用普通路径",
        ));
    }
    if !confirm {
        return Err(conflict_target(
            target,
            "目标已存在；如需覆盖请加 --yes（覆盖会替换目标内容）",
        ));
    }
    Ok(())
}

fn conflict_target(target: &Path, detail: &str) -> GrainError {
    GrainError::conflict(format!("{}：{detail}", display_name(target))).with_context(ErrorContext {
        path: Some(display_name(target)),
        reason: Some(TARGET_EXISTS_REASON.to_string()),
        ..Default::default()
    })
}

/// Test-only access to [`boundary_error`] for the error-sanitizer unit test
/// (task W5); never compiled into production builds.
#[cfg(test)]
pub(super) fn boundary_error_for_test(action: &str, error: GrainError) -> GrainError {
    boundary_error(action, error)
}

/// Error/context-safe target name: never exposes the absolute host path in an
/// error (`backup-package` spec error surface).
fn display_name(target: &Path) -> String {
    target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "目标".to_string())
}

/// Rewrite a platform/output-safety error into an actionable message that never
/// contains an absolute host path (`backup-package` spec: "SHALL NOT expose
/// absolute host paths in errors"; task W5).
///
/// The stable `data.context.reason` (e.g. `replace_failed`, `remove_failed`,
/// `chmod`, `mkdir`, `permissions_not_private`, `dir_fsync_failed`) and the
/// error code are preserved; only the platform-generated message text (which
/// embeds `path.display()`) is replaced.
fn boundary_error(action: &str, error: GrainError) -> GrainError {
    let reason = error.reason().unwrap_or(BACKUP_WRITE_REASON).to_string();
    let hint = match reason.as_str() {
        "replace_failed" => {
            "目标文件可能被其它程序占用、只读或权限不足；请关闭占用该文件的程序后重试"
        }
        "remove_failed" => "无法删除输出目录中的文件（可能被占用或权限不足）；请关闭占用程序后重试",
        "chmod" | "permissions_not_private" => {
            "无法把输出权限限制为仅当前用户可访问；请检查输出目录的 ACL/umask 后重试"
        }
        "mkdir" | "not_a_directory" => "无法创建或使用输出目录；请检查该路径可写且不是同名文件",
        "dir_fsync_failed" => "输出已写入但目录持久化失败（磁盘/文件系统异常）；请检查后重试",
        "disk_full" => "磁盘剩余空间不足；请释放磁盘空间后重试",
        _ => "输出文件操作失败（共享冲突/权限不足/磁盘错误）；请检查后重试",
    };
    GrainError::new(error.code, format!("{action}失败：{hint}")).with_context(ErrorContext {
        reason: Some(reason),
        ..Default::default()
    })
}

/// `§10.2`/design D7: free space must cover the planned package plus
/// `storage.minFreeBytes`; failure is `E_IO`/`disk_full` **before any write**.
/// A failed probe is logged as `disk_space.unknown` and lets the OS `ENOSPC`
/// path decide (same policy as the content write pre-check).
fn ensure_export_space(engine: &Engine, plan: &ExportPlan) -> Result<()> {
    let min_free = plan.limits.min_free_bytes;
    if min_free == 0 {
        return Ok(());
    }
    let probe_dir = nearest_existing_ancestor(&plan.target);
    let needed = plan.estimated_total_bytes.saturating_add(WRITE_SLACK_BYTES);
    match fs2::available_space(&probe_dir) {
        Ok(free) => {
            if free < needed.saturating_add(min_free) {
                return Err(GrainError::io_reason(
                    DISK_FULL_REASON,
                    format!(
                        "磁盘剩余空间不足：可用 {free} 字节 < 本次导出预计 {needed} 字节 + \
                         storage.minFreeBytes={min_free} 字节；请释放磁盘空间或更换输出目录"
                    ),
                ));
            }
            Ok(())
        }
        Err(_) => {
            engine.log_disk_space_unknown("write");
            Ok(())
        }
    }
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut current = if path.is_dir() {
        path.to_path_buf()
    } else {
        match path.parent() {
            Some(parent) => parent.to_path_buf(),
            None => path.to_path_buf(),
        }
    };
    loop {
        if current.exists() {
            return current;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return current,
        }
    }
}

// ---------------------------------------------------------------------------
// Temp files / private output permissions
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp path in the output directory that removes itself on drop unless it
/// was renamed into place. `--yes` failures must not leave temp files behind.
struct TempPath {
    path: PathBuf,
    armed: bool,
}

impl TempPath {
    fn create(target: &Path) -> Result<Self> {
        let parent = target.parent().ok_or_else(|| {
            GrainError::io_reason(
                BACKUP_TARGET_REASON,
                format!("输出路径没有父目录：{}", display_name(target)),
            )
        })?;
        let name = target
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "backup".to_string());
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let path = parent.join(format!(
            ".{name}.tmp-{}-{counter:08x}{nanos:08x}",
            std::process::id()
        ));
        Ok(Self { path, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.armed {
            // Best effort: a locked/in-use temp file is retried below by the
            // explicit cleanup paths; never panic while unwinding.
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Create a temp file that is readable only by the current user (`0600` on
/// Unix, private DACL on Windows) before any bytes are written.
fn create_private_temp(path: &Path) -> Result<OutputSink> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|error| {
        GrainError::io_reason(BACKUP_TARGET_REASON, format!("创建临时输出失败：{error}"))
    })?;
    // Unix: enforce even with a permissive umask. Windows: private DACL. All
    // output-boundary errors are sanitized (never echo absolute host paths, W5).
    platform::set_private_perms(path, false)
        .map_err(|error| boundary_error("设置临时输出权限", error))?;
    Ok(OutputSink {
        file,
        #[cfg(test)]
        written: 0,
    })
}

/// File output for zip/JSON writes with an ENOSPC fault-injection hook (tests
/// only; production builds reduce to the wrapped `File`).
struct OutputSink {
    file: File,
    #[cfg(test)]
    written: u64,
}

impl OutputSink {
    fn sync_all(&self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

impl Write for OutputSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        fault::before_write()?;
        let written = self.file.write(bytes)?;
        #[cfg(test)]
        {
            self.written += written as u64;
            fault::after_write(written as u64);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Seek for OutputSink {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}

// ---------------------------------------------------------------------------
// Single package
// ---------------------------------------------------------------------------

fn write_single_package(
    engine: &Engine,
    plan: &ExportPlan,
    snapshot: &BackupSnapshot,
) -> Result<BackupExportResult> {
    let target = &plan.target;
    let parent = target.parent().ok_or_else(|| {
        GrainError::io_reason(
            BACKUP_TARGET_REASON,
            format!("输出路径没有父目录：{}", display_name(target)),
        )
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        GrainError::io_reason(BACKUP_TARGET_REASON, format!("创建输出目录失败：{error}"))
    })?;

    let mut temp = TempPath::create(target)?;
    let part = plan
        .parts
        .first()
        .ok_or_else(|| GrainError::io_reason(BACKUP_PLAN_REASON, "单包计划缺少卷定义"))?;
    let members = build_members(plan, snapshot, part);
    let sink = create_private_temp(&temp.path)?;
    let buffered = BufWriter::with_capacity(64 * 1024, sink);
    let buffered = write_zip_volume(
        buffered,
        &members,
        engine.objects(),
        &snapshot.created_at,
        part.large_file,
    )?;
    let sink = buffered.into_inner().map_err(|error| {
        GrainError::io_reason(
            BACKUP_WRITE_REASON,
            format!("刷新输出缓冲失败：{}", error.error()),
        )
    })?;
    sink.sync_all().map_err(zip_writer::io_error)?;
    drop(sink);

    let written = fs::metadata(&temp.path)
        .map_err(|error| {
            GrainError::io_reason(BACKUP_WRITE_REASON, format!("读取产物大小失败：{error}"))
        })?
        .len();
    if written > plan.limits.part_max_bytes {
        return Err(GrainError::io_reason(
            PART_OVERFLOW_REASON,
            format!(
                "单包实际大小 {written} 字节超过 backup.partMaxBytes={}；已删除产物",
                plan.limits.part_max_bytes
            ),
        ));
    }

    let had_previous = target.exists();
    platform::replace_with_retry(&temp.path, target)
        .map_err(|error| boundary_error("替换输出文件", error))?;
    temp.disarm();
    enforce_output_permissions(target, false)?;
    // Design D5: a failed directory fsync means the entry is not durable, so the
    // new product is removed rather than reported as success (Linux only; the
    // Windows flush is best effort and never fails). When this export replaced an
    // existing package, removing the new (complete) product would also destroy
    // the previous backup; keep it and report the durability error instead
    // (`§6.8`: a failed `--yes` re-export must not destroy the previous package).
    if let Err(error) = platform::persist_parent_after_rename(target) {
        if !had_previous {
            let _ = platform::remove_file_retry(target);
        }
        return Err(boundary_error("持久化输出目录", error));
    }
    Ok(build_result(snapshot, None))
}

// ---------------------------------------------------------------------------
// Split package
// ---------------------------------------------------------------------------

fn write_split_package(
    engine: &Engine,
    plan: &ExportPlan,
    snapshot: &BackupSnapshot,
    confirm: bool,
) -> Result<BackupExportResult> {
    let dir = plan.target.clone();
    let dir_existed = dir.exists();
    if dir_existed {
        if !dir.is_dir() {
            return Err(GrainError::invalid_field(
                "out",
                "输出目标已存在但不是目录；分包输出需要一个目录",
            ));
        }
        platform::set_private_perms(&dir, true)
            .map_err(|error| boundary_error("设置分包输出目录权限", error))?;
    } else {
        platform::ensure_private_dir(&dir)
            .map_err(|error| boundary_error("创建分包输出目录", error))?;
    }

    // `--yes`: remember the old volume list before any new volume replaces it,
    // so stale-volume cleanup only ever touches files that the previous
    // manifest actually referenced (`§6.8`).
    let stale_parts = if confirm && dir_existed {
        read_old_parts(&dir)
    } else {
        None
    };

    let mut temps: Vec<TempPath> = Vec::new();
    let mut renamed: Vec<PathBuf> = Vec::new();
    // Previous volumes moved aside while the new package is published. They are
    // restored on failure and deleted only after the new `backup.json` has been
    // published (`§6.8`: a failed `--yes` re-export must not destroy the previous
    // package; W-1).
    let mut previous: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut manifest_published = false;
    let outcome = (|| -> Result<Vec<BackupPart>> {
        let mut part_paths: Vec<(PathBuf, u64)> = Vec::with_capacity(plan.parts.len());
        for part in &plan.parts {
            let final_path = dir.join(&part.name);
            let temp = TempPath::create(&final_path)?;
            let members = build_members(plan, snapshot, part);
            let sink = create_private_temp(&temp.path)?;
            let buffered = BufWriter::with_capacity(64 * 1024, sink);
            let buffered = write_zip_volume(
                buffered,
                &members,
                engine.objects(),
                &snapshot.created_at,
                part.large_file,
            )?;
            let sink = buffered.into_inner().map_err(|error| {
                GrainError::io_reason(
                    BACKUP_WRITE_REASON,
                    format!("刷新输出缓冲失败：{}", error.error()),
                )
            })?;
            sink.sync_all().map_err(zip_writer::io_error)?;
            drop(sink);
            let written = fs::metadata(&temp.path)
                .map_err(|error| {
                    GrainError::io_reason(BACKUP_WRITE_REASON, format!("读取产物大小失败：{error}"))
                })?
                .len();
            if written > plan.limits.part_max_bytes {
                return Err(GrainError::io_reason(
                    PART_OVERFLOW_REASON,
                    format!(
                        "分包 {} 实际大小 {written} 字节超过 backup.partMaxBytes={}；已删除产物",
                        part.name, plan.limits.part_max_bytes
                    ),
                ));
            }
            // Verify the restricted permissions on the *temp* file: a permission
            // failure here cannot destroy the previous package (W-1/W-2).
            enforce_output_permissions(&temp.path, false)?;
            part_paths.push((final_path, written));
            temps.push(temp);
        }

        // Move any previous volume aside only after every new volume has been
        // streamed successfully; the new volumes are then published under their
        // final names and `backup.json` is replaced last (design D4).
        for (final_path, _) in &part_paths {
            if final_path.exists() {
                let prev = previous_path(final_path)?;
                platform::replace_with_retry(final_path, &prev)
                    .map_err(|error| boundary_error("暂存旧分包卷", error))?;
                previous.push((prev, final_path.clone()));
            }
        }
        for (index, (final_path, _)) in part_paths.iter().enumerate() {
            platform::replace_with_retry(&temps[index].path, final_path)
                .map_err(|error| boundary_error("替换分包卷", error))?;
            temps[index].disarm();
            renamed.push(final_path.clone());
        }

        // Whole-volume sha256 for `backup.json.parts[]` (read back streaming;
        // never kept in memory).
        let mut parts = Vec::with_capacity(part_paths.len());
        for (path, bytes) in &part_paths {
            let sha256 =
                sha256_file(path).map_err(|error| boundary_error("计算分包卷哈希", error))?;
            parts.push(BackupPart {
                name: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                bytes: *bytes,
                sha256,
            });
        }
        let backup_json = manifest::build_split_manifest(snapshot, &parts)?;
        let backup_path = dir.join(BACKUP_FILE_NAME);
        let mut temp = TempPath::create(&backup_path)?;
        let mut sink = create_private_temp(&temp.path)?;
        sink.write_all(&backup_json).map_err(zip_writer::io_error)?;
        sink.sync_all().map_err(zip_writer::io_error)?;
        drop(sink);
        enforce_output_permissions(&temp.path, false)?;
        platform::replace_with_retry(&temp.path, &backup_path)
            .map_err(|error| boundary_error("替换 backup.json", error))?;
        temp.disarm();
        manifest_published = true;
        Ok(parts)
    })();

    match outcome {
        Ok(parts) => {
            let backup_path = dir.join(BACKUP_FILE_NAME);
            if let Err(error) = platform::persist_parent_after_rename(&backup_path) {
                // The new manifest is already published (and valid); the old one
                // cannot be restored. Persist nothing new, drop the moved-aside
                // copies and report the durability error (no false success).
                let _ = remove_previous(&previous);
                return Err(boundary_error("持久化输出目录", error));
            }
            remove_previous(&previous)?;
            cleanup_stale_parts(&dir, &parts, stale_parts, &plan.parts)?;
            Ok(build_result(snapshot, Some(parts)))
        }
        Err(error) => {
            // Roll back only this export's new volumes and restore the old volume
            // bytes moved aside. The previous `backup.json` was never modified
            // before the new manifest was published, so the previous package stays
            // readable (`§6.8`/W-1).
            drop(temps);
            for path in &renamed {
                let _ = platform::remove_file_retry(path);
            }
            let rollback_failures = restore_previous(previous);
            if !dir_existed && !manifest_published {
                let _ = fs::remove_dir(&dir);
            }
            if rollback_failures > 0 {
                // A double fault (publish failed AND restoring an old volume
                // failed): keep the `.prev-*` copies so the previous bytes are
                // still recoverable by hand; never silently delete them.
                let reason = error.reason().map(str::to_string);
                let message = format!(
                    "{}；另有 {rollback_failures} 个旧卷暂存文件无法自动恢复，已保留目录内 .prev-* 副本\
                     （旧卷字节未丢失），请手动改回原卷名后重试",
                    error.message
                );
                let mut annotated = GrainError::new(error.code, message);
                if let Some(reason) = reason {
                    annotated = annotated.with_context(ErrorContext {
                        reason: Some(reason),
                        ..Default::default()
                    });
                }
                return Err(annotated);
            }
            Err(error)
        }
    }
}

static PREV_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique non-volume temp name used to move an existing volume aside during a
/// `--yes` re-export. It never matches `part-<NNNN>.zip`, so readers and stale
/// cleanup ignore it while it exists.
fn previous_path(final_path: &Path) -> Result<PathBuf> {
    let parent = final_path.parent().ok_or_else(|| {
        GrainError::io_reason(BACKUP_TARGET_REASON, "输出卷没有父目录，无法暂存旧分包")
    })?;
    let name = final_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".to_string());
    let counter = PREV_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{name}.prev-{}-{counter:08x}", std::process::id())))
}

/// Put every moved-aside previous volume back in place (failure rollback). Best
/// effort: the caller already reports the original error and a failed restore
/// must not mask it.
///
/// Returns the number of volumes that could not be restored. A successfully
/// restored volume's `.prev-*` copy is deleted; a failed restore keeps the copy —
/// deleting it would destroy the only surviving copy of the previous volume
/// (`WARNING-1`).
fn restore_previous(previous: Vec<(PathBuf, PathBuf)>) -> u32 {
    let mut failures = 0;
    for (prev, final_path) in previous {
        let _ = platform::remove_file_retry(&final_path);
        match platform::replace_with_retry(&prev, &final_path) {
            Ok(()) => {
                let _ = platform::remove_file_retry(&prev);
            }
            Err(_) => failures += 1,
        }
    }
    failures
}

/// Delete the moved-aside previous volumes after the new manifest is published
/// (the new package is already valid, so a failure here is `cleanup_failed`).
fn remove_previous(previous: &[(PathBuf, PathBuf)]) -> Result<()> {
    for (prev, _) in previous {
        if !prev.exists() {
            continue;
        }
        platform::remove_file_retry(prev).map_err(|_error| {
            GrainError::io_reason(
                CLEANUP_FAILED_REASON,
                "新备份包已生成，但旧卷暂存文件清理失败；请手动删除目录内 .prev- 残留文件",
            )
        })?;
    }
    Ok(())
}

/// Apply/enforce the private output permissions and turn a failure into `E_IO`
/// (never a silent success).
fn enforce_output_permissions(path: &Path, is_dir: bool) -> Result<()> {
    #[cfg(unix)]
    {
        platform::set_private_perms(path, is_dir)
            .map_err(|error| boundary_error("设置输出权限", error))?;
        platform::verify_private(path, is_dir)
            .map_err(|error| boundary_error("校验输出权限", error))
    }
    #[cfg(windows)]
    {
        platform::set_private_perms(path, is_dir)
            .map_err(|error| boundary_error("设置输出权限", error))?;
        platform::verify_private(path, is_dir)
            .map_err(|error| boundary_error("校验输出权限", error))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

/// Read `parts[].name` from a previous `backup.json` (only names that are
/// strict `part-<NNNN>.zip` volumes). An unreadable/invalid old manifest simply
/// means "nothing to clean": the new export still replaces it.
fn read_old_parts(dir: &Path) -> Option<Vec<String>> {
    let bytes = fs::read(dir.join(BACKUP_FILE_NAME)).ok()?;
    let document: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let parts = document.get("parts")?.as_array()?;
    Some(
        parts
            .iter()
            .filter_map(|part| part.get("name").and_then(|name| name.as_str()))
            .filter(|name| parse_part_file_name(name).is_some())
            .map(str::to_string)
            .collect(),
    )
}

/// Delete only old `part-<NNNN>.zip` volumes from the previous manifest that the
/// new manifest no longer references; never touches unrelated files (`§6.8`).
fn cleanup_stale_parts(
    dir: &Path,
    parts: &[BackupPart],
    stale_parts: Option<Vec<String>>,
    plan_parts: &[PartPlan],
) -> Result<()> {
    let Some(stale) = stale_parts else {
        return Ok(());
    };
    let current: std::collections::HashSet<String> =
        parts.iter().map(|part| part.name.clone()).collect();
    let planned: std::collections::HashSet<&str> =
        plan_parts.iter().map(|part| part.name.as_str()).collect();
    for name in stale {
        if current.contains(&name) || planned.contains(name.as_str()) {
            continue;
        }
        // The manifest is untrusted input even in our own output directory.
        if parse_part_file_name(&name).is_none() {
            continue;
        }
        let path = dir.join(&name);
        if path.exists() {
            platform::remove_file_retry(&path).map_err(|error| {
                // Never echo the absolute output path; the volume name and the
                // stable `cleanup_failed` reason are actionable enough (`§7.5`).
                let hint = match error.reason() {
                    Some("remove_failed") => "文件可能被占用或权限不足",
                    _ => "文件可能被占用或磁盘错误",
                };
                GrainError::io_reason(
                    CLEANUP_FAILED_REASON,
                    format!("新备份包已生成，但清理旧分包 {name} 失败（{hint}）；请手动删除残留卷"),
                )
            })?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Archive members / result
// ---------------------------------------------------------------------------

/// Build the sorted archive member list of one volume: content entries by path
/// code point plus the metadata files (also sorted by path — `authority.json`
/// and `manifest.json` sort among content names, keeping the rule
/// "entries sorted by path" unambiguous).
fn build_members<'a>(
    plan: &'a ExportPlan,
    snapshot: &'a BackupSnapshot,
    part: &PartPlan,
) -> Vec<Member<'a>> {
    let mut members: Vec<Member<'a>> = Vec::with_capacity(part.entry_indices.len() + 2);
    for index in &part.entry_indices {
        let entry = &snapshot.entries[*index];
        let data = match &entry.source {
            SnapshotSource::Object => MemberData::Object,
            SnapshotSource::VaultFile(path) => MemberData::VaultFile(path),
        };
        members.push(Member {
            path: &entry.path,
            sha256: &entry.sha256,
            size: entry.size,
            data,
        });
    }
    if part.includes_authority {
        members.push(Member {
            path: AUTHORITY_FILE_NAME,
            sha256: "",
            size: plan.authority_bytes.len() as u64,
            data: MemberData::Inline(&plan.authority_bytes),
        });
    }
    if part.includes_manifest {
        if let Some(manifest_bytes) = plan.manifest_bytes.as_deref() {
            members.push(Member {
                path: MANIFEST_FILE_NAME,
                sha256: "",
                size: manifest_bytes.len() as u64,
                data: MemberData::Inline(manifest_bytes),
            });
        }
    }
    members.sort_by(|left, right| left.path.cmp(right.path));
    members
}

fn build_result(snapshot: &BackupSnapshot, parts: Option<Vec<BackupPart>>) -> BackupExportResult {
    BackupExportResult {
        created_at: snapshot.created_at.clone(),
        counts: snapshot.counts,
        bytes: snapshot.content_bytes,
        parts,
        skipped: snapshot.skipped,
    }
}

// ---------------------------------------------------------------------------
// ENOSPC fault injection (tests only)
// ---------------------------------------------------------------------------

/// Test hook: make the next output write on this thread fail with `ENOSPC`
/// after `bytes` bytes (no disk needs to be filled; §5.3 debugging knob).
#[cfg(test)]
pub(super) fn fail_next_output_after_bytes(bytes: u64) {
    fault::fail_next_output_after_bytes(bytes);
}

#[cfg(test)]
mod fault {
    use std::cell::RefCell;

    #[derive(Default)]
    struct State {
        fail_after: Option<u64>,
        written: u64,
    }

    thread_local! {
        static STATE: RefCell<State> = RefCell::new(State::default());
    }

    /// The next output write on this thread fails with a real `ENOSPC`
    /// (`ERROR_DISK_FULL` on Windows) once `bytes` have been written.
    pub(super) fn fail_next_output_after_bytes(bytes: u64) {
        STATE.with(|state| {
            *state.borrow_mut() = State {
                fail_after: Some(bytes),
                written: 0,
            }
        });
    }

    pub(super) fn before_write() -> std::io::Result<()> {
        #[cfg(unix)]
        const DISK_FULL: i32 = 28; // ENOSPC
        #[cfg(windows)]
        const DISK_FULL: i32 = 112; // ERROR_DISK_FULL
        #[cfg(not(any(unix, windows)))]
        const DISK_FULL: i32 = 28;
        STATE.with(|state| {
            let state = state.borrow();
            match state.fail_after {
                Some(limit) if state.written >= limit => {
                    Err(std::io::Error::from_raw_os_error(DISK_FULL))
                }
                _ => Ok(()),
            }
        })
    }

    pub(super) fn after_write(written: u64) {
        STATE.with(|state| state.borrow_mut().written += written);
    }
}
