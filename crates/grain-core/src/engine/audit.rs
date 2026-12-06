//! Engine-level audit façade (`docs/architecture.md` §5.7/§6.6/§8.5).
//!
//! The daemon's `Engine` owns one [`AuditLog`]. This module exposes it to the
//! plaintext-read paths (`p1-secrets-agent`) and to the read-only IPC/CLI/doctor
//! surfaces without leaking the on-disk record type:
//!
//! - [`Engine::append_read_audit`] is the only append entry point. It is
//!   fail-closed: `Ok` means the record is durably persisted, and a caller that
//!   is about to return plaintext MUST return `E_IO` on any error and MUST NOT
//!   return the plaintext.
//! - [`Engine::announce_audit_repair`] is called by the daemon after the event
//!   sink is installed and before `ready`; it writes the structured
//!   `audit.repair` event to `daemon.log` at most once per startup.
//! - Read-only accessors (`audit_status`/`audit_tail`/`audit_summary`/
//!   `audit_verify`) never mutate the audit files.

use crate::audit::{
    AuditChainReport, AuditChannel, AuditFailure, AuditOp, AuditRepairReport, AuditResult,
    AuditStatus, AuditSummary, AuditTail, TAIL_LIMIT_DEFAULT,
};
use crate::error::{GrainError, Result};

use super::Engine;

impl Engine {
    /// Append one plaintext-read audit event (`§6.6`/§8.5).
    ///
    /// The caller MUST return plaintext only after this reports success; on
    /// failure it MUST return the `E_IO` error (and no plaintext). This is true
    /// for every channel (`cli`/`mcp`/`mcp-agent-<label>`/`share`).
    pub fn append_read_audit(
        &self,
        channel: AuditChannel,
        entry: &str,
        op: AuditOp,
        result: AuditResult,
    ) -> Result<()> {
        match &self.audit {
            Some(log) => log.append_read(channel, entry, op, result),
            None => Err(self.audit_unavailable_error()),
        }
    }

    /// Live audit state: startup repair report, fail-closed reason, cached
    /// rotation anomaly and the current segment size (`§10.3`).
    ///
    /// Audit damage/unwritability is reported here and by `doctor`; it does not
    /// change the daemon's global `ready`/`degraded` lifecycle (`§10.2`
    /// clarification for this change).
    pub fn audit_status(&self) -> AuditStatus {
        if let Some(log) = &self.audit {
            return log.status();
        }
        let state = self.state.lock();
        AuditStatus {
            healthy: false,
            failure: Some(
                state
                    .audit_failure
                    .clone()
                    .unwrap_or_else(|| AuditFailure::new("audit_unavailable", "审计日志未打开")),
            ),
            damage: Vec::new(),
            repair: state.audit_repair.clone(),
            rotation_anomaly: None,
            current_bytes: 0,
        }
    }

    /// Most recent audit records in chronological order (`audit.tail`).
    pub fn audit_tail(&self, limit: Option<usize>) -> Result<AuditTail> {
        let log = self
            .audit
            .as_ref()
            .ok_or_else(|| self.audit_unavailable_error())?;
        log.tail(limit.unwrap_or(TAIL_LIMIT_DEFAULT))
    }

    /// Aggregate the retained audit trail (`audit.summary`).
    pub fn audit_summary(&self, since: Option<&str>) -> Result<AuditSummary> {
        let log = self
            .audit
            .as_ref()
            .ok_or_else(|| self.audit_unavailable_error())?;
        log.summary(since)
    }

    /// Full audit chain verification (`doctor check --deep`); read-only.
    pub fn audit_verify(&self) -> Result<AuditChainReport> {
        let log = self
            .audit
            .as_ref()
            .ok_or_else(|| self.audit_unavailable_error())?;
        log.verify()
    }

    /// Emit the startup `audit.repair` event, if a repair happened and it has
    /// not been announced yet.
    ///
    /// Returns `true` exactly once when an event was written through the daemon
    /// log sink. A failed/incomplete repair (fail-closed) never produces this
    /// success event; the daemon logs the fail-closed reason separately and
    /// `doctor` surfaces the actionable recovery instruction.
    pub fn announce_audit_repair(&self) -> bool {
        let Some(log) = &self.audit else {
            return false;
        };
        let Some(report): Option<AuditRepairReport> = log.take_repair_report() else {
            return false;
        };
        self.state.lock().audit_repair = None;
        self.emit_log_line(&report.log_event().to_string());
        true
    }

    fn audit_unavailable_error(&self) -> GrainError {
        let failure = self
            .state
            .lock()
            .audit_failure
            .clone()
            .unwrap_or_else(|| AuditFailure::new("audit_unavailable", "审计日志未打开"));
        GrainError::io_reason(
            failure.reason,
            format!("审计日志不可用（fail-closed）：{}", failure.message),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use crate::audit::AuditStatus;
    use crate::config::Settings;
    use crate::error::ErrorCode;
    use crate::layout::DataDir;
    use crate::types::ListQuery;

    use super::*;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        data
    }

    /// Test-only "return plaintext" probe: plaintext is observable only when the
    /// fail-closed audit append succeeded first (`§6.6`/§8.5).
    fn probe_plaintext_read(engine: &Engine, entry: &str) -> Result<String> {
        engine.append_read_audit(AuditChannel::Mcp, entry, AuditOp::Read, AuditResult::Ok)?;
        Ok("PLAINTEXT-ONLY-AFTER-AUDIT".to_string())
    }

    #[test]
    fn plaintext_probe_follows_append_fail_closed() {
        let dir = tempdir().expect("tempdir");
        let data = data_dir(&dir);
        let engine = Engine::open(data.clone()).expect("open engine");

        // Healthy: the append is durable before the plaintext is returned.
        assert_eq!(
            probe_plaintext_read(&engine, "secrets/a.md").expect("audited read"),
            "PLAINTEXT-ONLY-AFTER-AUDIT"
        );
        let tail = engine.audit_tail(None).expect("tail");
        assert_eq!(tail.records.len(), 1);
        assert_eq!(tail.records[0].entry, "secrets/a.md");
        assert!(engine.audit_status().healthy);
        drop(engine);

        // Fail-closed: damage the current segment, reopen the engine.
        let mut bytes = fs::read(data.audit_path()).expect("read audit");
        bytes.extend_from_slice(b"garbage-line\n");
        fs::write(data.audit_path(), &bytes).expect("write damage");
        let engine = Engine::open(data.clone()).expect("engine still starts");
        let status: AuditStatus = engine.audit_status();
        assert!(!status.healthy, "damage must be fail-closed");
        assert_eq!(
            status
                .failure
                .as_ref()
                .map(|failure| failure.reason.as_str()),
            Some("audit_damaged")
        );
        let error = probe_plaintext_read(&engine, "secrets/a.md").unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        // Notes/search surfaces stay available (`§10.3`).
        engine
            .list_notes(&ListQuery::default())
            .expect("notes list must not be blocked by audit damage");
        assert!(engine.audit_tail(None).is_err());
        assert!(engine.audit_summary(None).is_err());
    }

    #[test]
    fn startup_repair_is_announced_once_to_daemon_log() {
        let dir = tempdir().expect("tempdir");
        let data = data_dir(&dir);
        {
            let engine = Engine::open(data.clone()).expect("open engine");
            engine
                .append_read_audit(
                    AuditChannel::Cli,
                    "secrets/a.md",
                    AuditOp::Read,
                    AuditResult::Ok,
                )
                .unwrap();
            engine
                .append_read_audit(
                    AuditChannel::Cli,
                    "secrets/b.md",
                    AuditOp::Read,
                    AuditResult::Ok,
                )
                .unwrap();
        }
        // Simulate a crash while writing the tail of the second line.
        let bytes = fs::read(data.audit_path()).expect("read audit");
        fs::write(data.audit_path(), &bytes[..bytes.len() - 5]).expect("truncate tail");

        let engine = Engine::open(data.clone()).expect("open engine");
        let status = engine.audit_status();
        assert!(
            status.healthy,
            "a repairable tail is repaired, not fail-closed"
        );
        assert!(status.repair.is_some(), "repair report must be exposed");
        assert!(
            engine.announce_audit_repair(),
            "first announce writes the event"
        );
        assert!(
            !engine.announce_audit_repair(),
            "event is announced at most once"
        );
        assert_eq!(engine.audit_tail(None).expect("tail").records.len(), 1);

        let log = fs::read_to_string(data.daemon_log_path()).expect("daemon.log");
        let events: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("\"event\":\"audit.repair\""))
            .collect();
        assert_eq!(events.len(), 1, "exactly one audit.repair event: {log}");
        let event: serde_json::Value = serde_json::from_str(events[0]).expect("event json");
        assert_eq!(event["event"], "audit.repair");
        assert_eq!(event["segment"], "audit.jsonl");
        assert_eq!(event["reason"], "partial_tail");
        assert!(event["truncatedBytes"].as_u64().unwrap() > 0);
        assert_eq!(event["v"].as_u64(), Some(1));
    }

    #[test]
    fn audit_queries_are_read_only_and_shaped_for_ipc() {
        let dir = tempdir().expect("tempdir");
        let data = data_dir(&dir);
        let engine = Engine::open(data.clone()).expect("open engine");
        engine
            .append_read_audit(
                AuditChannel::Cli,
                "secrets/a.md",
                AuditOp::Read,
                AuditResult::Ok,
            )
            .unwrap();
        engine
            .append_read_audit(
                AuditChannel::Agent("codex".to_string()),
                "secrets/b.md",
                AuditOp::Resolve,
                AuditResult::Denied,
            )
            .unwrap();
        let before = fs::read(data.audit_path()).expect("read audit before");

        let tail = engine.audit_tail(None).expect("tail");
        assert_eq!(tail.records.len(), 2);
        let summary = engine.audit_summary(None).expect("summary");
        assert_eq!(summary.total, 2);
        assert_eq!(summary.by_channel.get("mcp-agent-codex"), Some(&1));
        assert_eq!(summary.by_op.get("resolve"), Some(&1));
        let report = engine.audit_verify().expect("verify");
        assert!(!report.damage);
        assert_eq!(report.records, 2);
        assert_eq!(
            fs::read(data.audit_path()).expect("read audit after"),
            before
        );
        assert_eq!(
            engine.audit_tail(Some(0)).unwrap_err().code,
            ErrorCode::Invalid
        );
    }

    #[test]
    fn engine_opens_with_settings_and_exposes_limits() {
        let dir = tempdir().expect("tempdir");
        let data = data_dir(&dir);
        let engine = Engine::open_with_settings(data, Settings::new()).expect("open engine");
        let status = engine.audit_status();
        assert!(status.healthy);
        assert!(status.failure.is_none());
        assert!(engine.audit().is_some());
    }
}
