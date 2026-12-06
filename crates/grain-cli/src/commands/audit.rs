//! `grain audit tail|summary` — read-only audit queries
//! (`docs/architecture.md` §7.1/§7.4/§7.7).
//!
//! Both commands are strictly read-only: the daemon only scans the retained
//! segments (no append/rotate/repair), the CLI never creates the user skeleton
//! and JSON success output is exactly one object on stdout. Invalid limits are
//! rejected with `E_INVALID` (exit 2); a damaged/unreadable audit trail returns
//! `E_IO` (exit 3) instead of a partial-looking result.
//!
//! `audit summary` human output always ends with the documented non-tamper-proof
//! statement: the audit log is not tamper-proof, a same-user process can rewrite
//! it, and the hash chain only detects truncation/deletion (§5.7/§9 D9).

use grain_core::audit::{MAX_TAIL_LIMIT, TAIL_LIMIT_DEFAULT};
use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::{
    AuditSummaryParams, AuditSummaryResult, AuditTailParams, AuditTailResult,
};

use crate::output;
use crate::AuditSub;

use super::{call, to_params, M_AUDIT_SUMMARY, M_AUDIT_TAIL};

/// Fixed limitation statement required in `grain audit summary` human output.
pub(crate) const AUDIT_NOT_TAMPER_PROOF: &str =
    "审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。";

pub(crate) fn run(data_dir: &DataDir, sub: &AuditSub) -> Result<i32> {
    match sub {
        AuditSub::Tail { limit, json } => tail(data_dir, *limit, *json),
        AuditSub::Summary { json } => summary(data_dir, *json),
    }
}

/// Validate the documented `--limit` bounds before any IPC call
/// (default 100, maximum 1000; both are the shared list-command limits).
fn validated_limit(limit: Option<usize>) -> Result<Option<usize>> {
    match limit {
        Some(value) if value == 0 || value > MAX_TAIL_LIMIT => Err(GrainError::invalid_field(
            "limit",
            format!("limit 必须在 1..={MAX_TAIL_LIMIT} 之间"),
        )
        .with_reason("limit_out_of_range")),
        other => Ok(other),
    }
}

fn tail(data_dir: &DataDir, limit: Option<usize>, json: bool) -> Result<i32> {
    let limit = validated_limit(limit)?;
    let params = AuditTailParams { limit };
    let result: AuditTailResult = call(data_dir, M_AUDIT_TAIL, to_params(&params)?)?;
    if json {
        output::print_json(&result)?;
        return Ok(0);
    }
    for line in &result.lines {
        output::print_line(&format!(
            "{}\t{}\t{}\t{}\t{}",
            line.ts, line.channel, line.entry, line.op, line.result
        ));
    }
    let requested = limit.unwrap_or(TAIL_LIMIT_DEFAULT);
    output::print_line(&format!(
        "共 {} 条（时间升序；请求 limit={requested}，默认 {TAIL_LIMIT_DEFAULT}，上限 {MAX_TAIL_LIMIT}）",
        result.lines.len()
    ));
    Ok(0)
}

fn summary(data_dir: &DataDir, json: bool) -> Result<i32> {
    let params = AuditSummaryParams { since: None };
    let result: AuditSummaryResult = call(data_dir, M_AUDIT_SUMMARY, to_params(&params)?)?;
    if json {
        output::print_json(&result)?;
        return Ok(0);
    }
    output::print_line(&format!("total: {}", result.total));
    if result.by_channel.is_empty() {
        output::print_line("byChannel: {}");
    } else {
        for (channel, count) in &result.by_channel {
            output::print_line(&format!("channel {channel}: {count}"));
        }
    }
    if result.by_op.is_empty() {
        output::print_line("byOp: {}");
    } else {
        for (op, count) in &result.by_op {
            output::print_line(&format!("op {op}: {count}"));
        }
    }
    output::print_line(&format!(
        "lastAt: {}",
        result.last_at.as_deref().unwrap_or("null")
    ));
    output::print_line(AUDIT_NOT_TAMPER_PROOF);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_limits_are_rejected_before_ipc() {
        for value in [Some(0), Some(MAX_TAIL_LIMIT + 1), Some(usize::MAX)] {
            let error = validated_limit(value).unwrap_err();
            assert_eq!(error.code, grain_core::error::ErrorCode::Invalid);
            assert_eq!(error.reason(), Some("limit_out_of_range"));
        }
        for value in [
            None,
            Some(1),
            Some(TAIL_LIMIT_DEFAULT),
            Some(MAX_TAIL_LIMIT),
        ] {
            validated_limit(value).unwrap_or_else(|error| panic!("{value:?}: {error}"));
        }
    }

    #[test]
    fn non_tamper_statement_is_the_documented_wording() {
        assert!(AUDIT_NOT_TAMPER_PROOF.contains("不是防篡改日志"));
        assert!(AUDIT_NOT_TAMPER_PROOF.contains("同用户进程可改写"));
        assert!(AUDIT_NOT_TAMPER_PROOF.contains("截断/删除"));
    }
}
