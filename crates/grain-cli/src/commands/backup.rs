//! `grain backup` command group (`docs/architecture.md` §6.8/§7.1/§7.7).
//!
//! The CLI only translates options to the `backup.export` IPC call and renders
//! the result; all packaging work happens in the daemon (`grain-core::backup`).
//! Export is a write command: it does not register `--json` (an unknown option,
//! exit 2), and it is a long task with no global request timeout.
//!
//! Human output prints the output path, file counts, payload bytes and the part
//! count. It never prints note/secret bodies or `secrets/.vault` content. When
//! `skipped > 0` it points the operator at `grain index rebuild
//! --accept-external` (unregistered disk files are not exported, §6.8).

use grain_core::backup::{BackupExportResult, BACKUP_TARGET_REASON};
use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::BackupExportParams;

use crate::output;
use crate::BackupSub;

use super::{call, to_params, M_BACKUP_EXPORT};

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
            let absolute_out = if out.is_absolute() {
                out.clone()
            } else {
                std::env::current_dir()
                    .map_err(|error| {
                        GrainError::io_reason(
                            BACKUP_TARGET_REASON,
                            format!("读取当前目录失败，无法解析输出路径：{error}"),
                        )
                    })?
                    .join(out)
            };
            let params = BackupExportParams {
                out: absolute_out.display().to_string(),
                part_max_bytes: *part_max_bytes,
                confirm: *yes,
            };
            let result: BackupExportResult = call(data_dir, M_BACKUP_EXPORT, to_params(&params)?)?;
            print_result(&absolute_out, &result);
            Ok(0)
        }
    }
}

/// Human-readable summary (`§7.3`): path, counts, bytes and part count, plus the
/// `skipped` hint. Never prints file bodies, secrets or their absolute paths.
fn print_result(out: &std::path::Path, result: &BackupExportResult) {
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
