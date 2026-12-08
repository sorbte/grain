//! `grain backup` command group (`docs/architecture.md` §6.8/§7.1/§7.7).
//!
//! Export translates options to the `backup.export` IPC call; export is a write
//! command, so it does not register `--json` (unknown option, exit 2) and it is a
//! long task with no global request timeout.
//!
//! Import follows the documented split (`§6.8`/`§7.4`, `p2-backup-restore` tasks
//! 9.1/9.3):
//!
//! - the default path is the `backup.import` IPC call: the daemon runs the same
//!   engine entry (`Engine::import_backup`) on its writer thread while holding
//!   the write lock + maintenance gate (`§6.8`; reads keep serving the current
//!   generation, business writes answer `E_BUSY`);
//! - `--offline` never goes through IPC: it opens the data directory **in this
//!   process** under the same exclusive `daemon.lock` the daemon uses
//!   ([`grain_core::backup::OfflineSession`]) and runs the import there.
//!
//! Human output prints restore id, mode, counts, skipped, `curationPath`,
//! `awaiting` and the authority-quarantine note. It never prints note/secret
//! bodies or `secrets/.vault` content.

use grain_core::backup::{
    ConflictPolicy, ImportMode, ImportRequest, ImportResult, OfflineSession, BACKUP_TARGET_REASON,
    CURATION_FILE_NAME,
};
use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::{BackupExportParams, BackupImportParams};

use crate::output;
use crate::BackupSub;

use super::{call, to_params, M_BACKUP_EXPORT, M_BACKUP_IMPORT};

pub(crate) fn run(data_dir: &DataDir, sub: &BackupSub) -> Result<i32> {
    match sub {
        BackupSub::Export {
            out,
            part_max_bytes,
            yes,
        } => {
            // `--out` is resolved against the *user's* current directory here:
            // the daemon's working directory is unrelated to the CLI invocation,
            // so a relative path must never be shipped over IPC as-is.
            let absolute_out = absolute_path(out)?;
            let params = BackupExportParams {
                out: absolute_out.display().to_string(),
                part_max_bytes: *part_max_bytes,
                confirm: *yes,
            };
            let result: grain_core::backup::BackupExportResult =
                call(data_dir, M_BACKUP_EXPORT, to_params(&params)?)?;
            print_result(&absolute_out, &result);
            Ok(0)
        }
        BackupSub::Import {
            from,
            resume,
            mode,
            on_conflict,
            curate,
            offline,
            yes,
        } => {
            // Both the daemon and the offline path take an absolute `--from`
            // (the CLI resolves it against the operator's current directory).
            let from = from.as_deref().map(absolute_path).transpose()?;
            if *offline {
                let request = ImportRequest {
                    from,
                    resume: resume.clone(),
                    mode: parse_mode(mode)?,
                    on_conflict: parse_on_conflict(on_conflict)?,
                    curate: *curate,
                    offline: true,
                    confirm: *yes,
                };
                // In-process single writer: the CLI owns the same daemon.lock the
                // daemon takes and releases it when the session is dropped.
                let session = OfflineSession::open(data_dir.clone())?;
                let quarantine = session.quarantine_path().map(|path| path.to_path_buf());
                let result = session.import_backup(&request);
                drop(session);
                let result = result?;
                print_import_result(&result, quarantine.as_deref());
                Ok(0)
            } else {
                // Default path: the daemon owns the write lock/maintenance gate
                // (`§6.8`); `offline` stays false and never crosses IPC.
                let params = BackupImportParams {
                    from: from.as_ref().map(|path| path.display().to_string()),
                    resume: resume.clone(),
                    mode: mode.clone(),
                    on_conflict: on_conflict.clone(),
                    curate: *curate,
                    offline: false,
                    confirm: *yes,
                };
                let result: ImportResult = call(data_dir, M_BACKUP_IMPORT, to_params(&params)?)?;
                print_import_result(&result, None);
                Ok(0)
            }
        }
    }
}

/// Parse `--mode` locally for the offline path (the daemon path sends the raw
/// value so the documented `E_INVALID`/`field=mode` comes from the same engine
/// parser used by IPC callers).
fn parse_mode(mode: &Option<String>) -> Result<ImportMode> {
    mode.as_deref()
        .map(ImportMode::parse)
        .transpose()
        .map(|mode| mode.unwrap_or(ImportMode::Merge))
}

/// Parse `--on-conflict` locally for the offline path.
fn parse_on_conflict(policy: &Option<String>) -> Result<Option<ConflictPolicy>> {
    policy.as_deref().map(ConflictPolicy::parse).transpose()
}

/// Resolve a user-supplied path against the CLI's current directory (the process
/// that runs the import, not the daemon), so `--from` means what the operator
/// typed.
fn absolute_path(path: &std::path::Path) -> Result<std::path::PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()
        .map_err(|error| {
            GrainError::io_reason(
                BACKUP_TARGET_REASON,
                format!("读取当前目录失败，无法解析路径：{error}"),
            )
        })?
        .join(path))
}

/// Human-readable summary (`§7.3`): restore id, mode, package counts, skipped
/// entries, curation path/awaiting and the quarantine note. Never prints file
/// bodies, secrets or their absolute paths.
fn print_import_result(result: &ImportResult, quarantine: Option<&std::path::Path>) {
    output::print_line(&format!("导入完成：restoreId={}", result.restore_id));
    output::print_line(&format!("  模式：{}", result.mode.as_str()));
    output::print_line(&format!(
        "  包内容：{} 个文件（notes={}，secrets={}）",
        result.counts.files, result.counts.notes, result.counts.secrets
    ));
    if let Some(skipped) = result.skipped {
        output::print_line(&format!("  跳过：{skipped} 个条目（已存在/显式 skip）"));
    }
    if let Some(awaiting) = &result.awaiting {
        output::print_line(&format!(
            "  等待：{awaiting}（写 curation.json 后执行 --resume）"
        ));
    }
    if let Some(curation_path) = &result.curation_path {
        output::print_line(&format!(
            "  curationPath：{curation_path}（写入 {} 后执行 --resume {}）",
            CURATION_FILE_NAME, result.restore_id
        ));
    }
    if result.recovered_authority {
        let location = quarantine
            .and_then(|path| path.file_name())
            .map(|name| format!(".grain/{}", name.to_string_lossy()))
            .unwrap_or_else(|| ".grain/authority-corrupt-<ts>/".to_string());
        output::print_line(&format!(
            "  警告：权威库不可读/损坏，已隔离到 {location}（recoveredAuthority=true）；\
             隔离目录保留为证据，未删除"
        ));
    }
}

/// Human-readable export summary (`§7.3`): path, counts, bytes and part count,
/// plus the `skipped` hint. Never prints file bodies, secrets or their absolute
/// paths.
fn print_result(out: &std::path::Path, result: &grain_core::backup::BackupExportResult) {
    output::print_line(&format!("备份包已导出：{}", out.display()));
    output::print_line(&format!(
        "  内容文件：{}（notes={}，secrets={}）",
        result.counts.files, result.counts.notes, result.counts.secrets
    ));
    output::print_line(&format!(
        "  内容字节：{}（{} 字节）",
        crate::human::format_bytes(result.bytes),
        result.bytes
    ));
    match &result.parts {
        Some(parts) if !parts.is_empty() => {
            output::print_line(&format!("  分包卷数：{}", parts.len()));
            for part in parts {
                output::print_line(&format!(
                    "    - {}（{}，sha256={}）",
                    part.name,
                    crate::human::format_bytes(part.bytes),
                    short_hash(&part.sha256)
                ));
            }
        }
        _ => output::print_line("  包类型：单包（1 个 zip）"),
    }
    if result.skipped > 0 {
        output::print_line(&format!(
            "提示：有 {} 个未登记/不可导出的磁盘条目未进入包；如属应备份内容，请先运行 \
             `grain index rebuild --accept-external` 收编后再备份",
            result.skipped
        ));
    }
    output::print_line(&format!("createdAt: {}", result.created_at));
}

/// Show a stable short prefix of a sha256 (the full value stays in the package).
fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}
