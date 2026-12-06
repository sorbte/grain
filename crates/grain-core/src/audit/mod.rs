//! Audit log core (`docs/architecture.md` §5.7/§5.12/§8.5/§10.1/§10.3).
//!
//! Every plaintext secret read is appended here before the caller may return the
//! plaintext. [`AuditLog::append_read`] is fail-closed: it returns `Ok` only
//! after the complete line and the audit file have been synced (plus the
//! directory on Linux when a file is created or rotated). Any failure is
//! `E_IO`, the caller MUST NOT return plaintext, and the event is never
//! silently dropped.
//!
//! ## Format v1
//!
//! One compact JSON object per line in `.grain/audit.jsonl` (rotated segments
//! `.1..N`):
//!
//! ```text
//! {"channel":"cli","entry":"secrets/a.md","hash":"…","op":"read",
//!  "prev_hash":"000…","result":"ok","ts":"2026-01-02T03:04:05.678Z","v":1}
//! ```
//!
//! Keys are serialized in alphabetical order. `ts` is RFC3339 UTC with
//! milliseconds. `channel` ∈ `cli|mcp|mcp-agent-<label>|share`,
//! `op` ∈ `read|resolve|merge_read|snapshot_read`,
//! `result` ∈ `ok|denied|error`. `entry` is a data-directory-relative path and
//! never contains a title, field value, secret plaintext or token.
//!
//! `hash = sha256(prev_hash + "\n" + compact JSON of the record without
//! "hash")`; `prev_hash` is the previous record's `hash` and 64 ASCII `0` for
//! the first record of a fresh chain. Rotation carries the last hash of the
//! rotated segment into the new segment's first record.
//!
//! ## Guarantees and boundaries
//!
//! - **Not tamper-proof** (§5.7): a same-user process can rewrite the file; the
//!   hash chain can only detect truncation/deletion, it is not integrity proof.
//! - **Startup repair** ([`AuditLog::open`]): a trailing partial line is
//!   truncated to the last newline and fsynced; a trailing complete record that
//!   only lacks its newline is preserved by adding the newline. Mid-file damage
//!   is never truncated or rewritten: the log becomes fail-closed and the
//!   repair report is returned to the caller, which records the structured
//!   `audit.repair` event in `daemon.log` (this module never writes
//!   `daemon.log`). Repair is idempotent.
//! - **Damage** (unparseable line, unknown `v`, `prev_hash` mismatch, broken
//!   record hash) is reported as a hole with segment/line information. Read-only
//!   queries return `E_IO` when their scanned range contains damage instead of
//!   presenting a partial trail as complete; a numbering hole left by an
//!   interrupted rotation is normal rotation history, not corruption.
//! - **Rotation** keeps `audit.maxBytes`/`audit.keepFiles` (soft threshold, old
//!   segments first, destinations never overwritten); after a crash the
//!   surviving segment set is classified and the interrupted rotation resumes
//!   without deleting retained records. Unclassifiable state preserves every
//!   file, keeps appending to the current segment (the size threshold becomes
//!   soft) and exposes [`AuditRotationAnomaly`] for `doctor`.
//! - **Platform**: Linux fsyncs the file and the directory; Windows flushes the
//!   file with `FlushFileBuffers` and has no documented directory fsync, so the
//!   documented §5.11 power-loss window applies (process-crash consistency, not
//!   power-loss durability).
//!
//! The module performs no I/O outside the audit directory and never touches the
//! user skeleton (`notes/`/`secrets/`); all tests use temporary directories.
//!
//! ## Wiring (Engine / daemon / secrets reads)
//!
//! ```text
//! // startup, before `ready` (Engine::open_with_settings):
//! let log = AuditLog::open(&data_dir, &settings)?;
//! if let Some(repair) = log.take_repair_report() {
//!     engine.emit_log_line(&repair.log_event().to_string()); // audit.repair
//! }
//! // plaintext read path (p1-secrets-agent): success = durably audited.
//! log.append_read(channel, relative_path, op, result)?;      // Err => E_IO, no plaintext
//! let tail = log.tail(100)?;                                 // audit.tail IPC
//! let summary = log.summary(None)?;                          // audit.summary IPC
//! let report = log.verify()?;                                // doctor --deep
//! let status = log.status();                                 // doctor/status
//! ```

mod chain;
mod format;
mod log;
mod rotator;
mod segments;

#[cfg(test)]
mod tests;

pub use chain::{AuditChainReport, AuditHole, AuditHoleKind};
pub use format::{
    AuditChannel, AuditEvent, AuditOp, AuditRecord, AuditResult, AUDIT_FORMAT_VERSION, ZERO_HASH,
};
pub use log::{
    AuditFailure, AuditLimits, AuditLog, AuditRepairReason, AuditRepairReport, AuditSink,
    AuditStatus, AuditSummary, AuditTail, DEFAULT_AUDIT_KEEP_FILES, DEFAULT_AUDIT_MAX_BYTES,
    MAX_AUDIT_KEEP_FILES, MAX_AUDIT_MAX_BYTES, MAX_TAIL_LIMIT, MIN_AUDIT_KEEP_FILES,
    MIN_AUDIT_MAX_BYTES, TAIL_LIMIT_DEFAULT,
};
pub use rotator::AuditRotationAnomaly;
