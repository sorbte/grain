//! Unit tests for the audit core (`p1-audit-core`, acceptance 22).
//!
//! Every test uses a fresh `tempfile` data directory; no real user data is
//! touched. Fault injection is thread-local and compiled only in test builds.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use tempfile::{tempdir, TempDir};

use crate::config::Settings;
use crate::error::ErrorCode;
use crate::layout::DataDir;

use super::format::{self, AuditEvent, AuditRecord, ZERO_HASH};
use super::log::{fault, AuditLimits, AuditLog, AuditRepairReason};
use super::rotator;
use super::{
    AuditChannel, AuditHoleKind, AuditOp, AuditResult, AuditSink, MAX_TAIL_LIMIT,
    TAIL_LIMIT_DEFAULT,
};

// ---- helpers ---------------------------------------------------------------

struct Fixture {
    _dir: TempDir,
    data: DataDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().expect("tempdir");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        Self { _dir: dir, data }
    }

    fn open(&self) -> AuditLog {
        AuditLog::open(&self.data, &Settings::new()).expect("open audit")
    }

    fn open_with(&self, max_bytes: u64, keep_files: usize) -> AuditLog {
        AuditLog::open_with_limits(&self.data, AuditLimits::new(max_bytes, keep_files))
            .expect("open audit")
    }

    fn current(&self) -> PathBuf {
        self.data.audit_path()
    }

    fn rotated(&self, ordinal: u64) -> PathBuf {
        self.data.grain_dir().join(format!("audit.jsonl.{ordinal}"))
    }

    fn read_current(&self) -> Vec<u8> {
        fs::read(self.current()).unwrap_or_default()
    }

    fn current_records(&self) -> Vec<AuditRecord> {
        read_records(&self.current())
    }
}

fn read_records(path: &Path) -> Vec<AuditRecord> {
    let bytes = fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .filter_map(|line| format::parse_line(line).ok())
        .collect()
}

/// Fixed-width entry names so every appended line has the same length (rotation
/// boundary tests depend on it).
fn entry_name(index: usize) -> String {
    format!("secrets/e-{index:04}.md")
}

fn append_reads(log: &AuditLog, count: usize) {
    for index in 0..count {
        log.append_read(
            AuditChannel::Cli,
            &entry_name(index),
            AuditOp::Read,
            AuditResult::Ok,
        )
        .expect("append audit record");
    }
}

/// Entry names of a tail result, for order assertions.
trait TailEntries {
    fn entries(&self) -> Vec<String>;
}

impl TailEntries for super::AuditTail {
    fn entries(&self) -> Vec<String> {
        self.records
            .iter()
            .map(|record| record.entry.clone())
            .collect()
    }
}

/// Length of one record line (including newline) for default test events.
fn record_line_len() -> u64 {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 1);
    }
    file_len(&fixture.current())
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, bytes).expect("write file");
}

/// Build `count` valid chained wire lines starting after `start_prev`.
fn chained_lines(start_prev: &str, count: usize, salt: &str) -> (Vec<String>, String) {
    let mut prev = start_prev.to_string();
    let mut lines = Vec::new();
    for index in 0..count {
        let event = AuditEvent::new(
            AuditChannel::Cli,
            format!("secrets/synthetic-{salt}-{index}.md"),
            AuditOp::Read,
            AuditResult::Ok,
        );
        let record = AuditRecord::build(
            &prev,
            format!("2026-01-02T03:04:{:02}.000Z", index % 60),
            &event,
        )
        .expect("build record");
        prev = record.hash.clone();
        lines.push(record.wire_line().expect("wire line"));
    }
    (lines, prev)
}

fn write_segment(path: &Path, lines: &[String]) {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    write_bytes(path, text.as_bytes());
}

fn line_bytes(path: &Path) -> Vec<Vec<u8>> {
    fs::read(path)
        .unwrap_or_default()
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// Test-only "return plaintext" probe: the plaintext is observable only when the
/// fail-closed append succeeded first (`docs/architecture.md` §6.6/§8.5).
fn probe_plaintext_read(sink: &dyn AuditSink, entry: &str) -> crate::Result<String> {
    sink.append_read(AuditChannel::Mcp, entry, AuditOp::Read, AuditResult::Ok)?;
    Ok("PLAINTEXT-ONLY-AFTER-AUDIT".to_string())
}

// ---- append / durability / fail-closed -------------------------------------

#[test]
fn append_writes_newline_terminated_chained_records() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 3);

    let bytes = fixture.read_current();
    assert!(bytes.ends_with(b"\n"), "records must be newline terminated");
    let records = fixture.current_records();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].prev_hash, ZERO_HASH);
    for pair in records.windows(2) {
        assert_eq!(pair[1].prev_hash, pair[0].hash);
    }
    for record in &records {
        assert!(record.verify_hash(), "hash must recompute");
    }
    assert!(log.is_healthy());
}

#[test]
fn audit_file_is_private_on_both_platforms() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 1);
    crate::platform::verify_private(&fixture.current(), false).expect("audit file is private");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(fixture.current())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn injected_write_failure_reports_io_without_partial_line() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 2);
    let before = fixture.read_current();

    fault::fail_next_write_raw(fault::generic_write_raw_error());
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/failing.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(
        fixture.read_current(),
        before,
        "half line must be rolled back"
    );
    assert!(log.is_healthy());

    fault::reset();
    append_reads(&log, 1);
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 3);
}

#[test]
fn injected_file_sync_failure_rolls_back_to_last_complete_line() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 2);
    let before = fixture.read_current();

    fault::fail_next_file_sync();
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/sync-fail.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(fixture.read_current(), before);
    assert!(log.is_healthy());

    fault::reset();
    append_reads(&log, 1);
    assert_eq!(log.verify().expect("verify").records, 3);
}

#[test]
fn rollback_failure_sets_fail_closed_until_restart_repairs() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 1);

    fault::fail_next_write_raw(fault::generic_write_raw_error());
    fault::fail_next_rollback();
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/broken.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(!log.is_healthy());
    let status = log.status();
    assert_eq!(
        status
            .failure
            .as_ref()
            .map(|failure| failure.reason.as_str()),
        Some("audit_unavailable")
    );

    // Fail-closed: appends and queries refuse instead of reporting success.
    fault::reset();
    let append_error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/blocked.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(append_error.code, ErrorCode::Io);
    assert!(log.tail(10).is_err());
    assert!(log.summary(None).is_err());

    // Restart repairs the unclosed half line and the chain continues.
    drop(log);
    let reopened = fixture.open();
    assert!(reopened.is_healthy());
    let repair = reopened.take_repair_report().expect("repair report");
    assert_eq!(repair.reason, AuditRepairReason::PartialTail);
    assert!(reopened.read_current_ends_with_newline());
    append_reads(&reopened, 1);
    let report = reopened.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 2);
}

impl AuditLog {
    fn read_current_ends_with_newline(&self) -> bool {
        let bytes = fs::read(self.path()).unwrap_or_default();
        bytes.is_empty() || bytes.ends_with(b"\n")
    }
}

#[test]
fn disk_full_write_failure_maps_to_disk_full_reason() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 1);
    fault::fail_next_write_raw(fault::disk_full_raw_error());
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/disk-full.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("disk_full"));
}

#[test]
fn plaintext_is_not_returned_when_append_fails() {
    // Healthy: plaintext is returned only after the append succeeded.
    let fixture = Fixture::new();
    let log = fixture.open();
    let plaintext = probe_plaintext_read(&log, "secrets/probe.md").expect("audited read");
    assert_eq!(plaintext, "PLAINTEXT-ONLY-AFTER-AUDIT");
    assert_eq!(fixture.current_records().len(), 1);

    // Fail-closed: the probe returns E_IO and produces no plaintext.
    let damaged = Fixture::new();
    {
        let log = damaged.open();
        append_reads(&log, 2);
    }
    let text = String::from_utf8(damaged.read_current()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    lines[1] = "not-a-record".to_string();
    write_bytes(
        &damaged.current(),
        format!("{}\n", lines.join("\n")).as_bytes(),
    );
    let log = damaged.open();
    let error = probe_plaintext_read(&log, "secrets/probe.md").unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);

    // Injected write failure: same fail-closed result.
    let failing = Fixture::new();
    let log = failing.open();
    fault::fail_next_write_raw(fault::generic_write_raw_error());
    let error = probe_plaintext_read(&log, "secrets/probe.md").unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
}

#[test]
fn invalid_entries_are_rejected_before_any_write() {
    let fixture = Fixture::new();
    let log = fixture.open();
    for entry in [
        "/abs/secrets/a.md",
        "secrets/../escape.md",
        "secrets/a\nb.md",
        "private/a.md",
        "",
    ] {
        let error = log
            .append_read(AuditChannel::Cli, entry, AuditOp::Read, AuditResult::Ok)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "entry {entry:?}");
    }
    assert_eq!(file_len(&fixture.current()), 0, "nothing may be written");
}

#[test]
fn unsupported_format_version_is_rejected_without_writing() {
    let fixture = Fixture::new();
    let log = fixture.open();
    let event = AuditEvent::with_version(
        2,
        AuditChannel::Cli,
        entry_name(0),
        AuditOp::Read,
        AuditResult::Ok,
    );
    let error = log.append(event).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(file_len(&fixture.current()), 0);
}

#[test]
fn concurrent_appends_form_a_single_chain() {
    let fixture = Fixture::new();
    let log = Arc::new(fixture.open());
    let mut handles = Vec::new();
    for worker in 0..4 {
        let log = Arc::clone(&log);
        handles.push(thread::spawn(move || {
            for index in 0..5 {
                log.append_read(
                    AuditChannel::Mcp,
                    &format!("secrets/w{worker}-{index}.md"),
                    AuditOp::Read,
                    AuditResult::Ok,
                )
                .expect("concurrent append");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker joins");
    }
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 20);
    let records = fixture.current_records();
    assert_eq!(records.len(), 20);
    for pair in records.windows(2) {
        assert_eq!(pair[1].prev_hash, pair[0].hash);
    }
}

// ---- startup repair ---------------------------------------------------------

#[test]
fn partial_tail_is_truncated_and_reported() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 2);
    }
    let full = fixture.read_current();
    let first_line_end = full.iter().position(|byte| *byte == b'\n').unwrap() as u64 + 1;
    let cut = 10u64;
    write_bytes(&fixture.current(), &full[..full.len() - cut as usize]);
    let expected_truncated = (full.len() - cut as usize) as u64 - first_line_end;

    let log = fixture.open();
    assert!(log.is_healthy());
    let repair = log.take_repair_report().expect("repair report");
    assert_eq!(repair.segment, "audit.jsonl");
    assert_eq!(repair.truncated_bytes, expected_truncated);
    assert_eq!(repair.reason, AuditRepairReason::PartialTail);
    let event = repair.log_event();
    assert_eq!(event["event"], "audit.repair");
    assert_eq!(event["segment"], "audit.jsonl");
    assert_eq!(event["truncatedBytes"].as_u64(), Some(expected_truncated));
    assert_eq!(event["reason"], "partial_tail");
    assert_eq!(event["v"].as_u64(), Some(1));

    assert!(fixture.read_current().ends_with(b"\n"));
    let survivors = fixture.current_records();
    assert_eq!(survivors.len(), 1, "complete lines are never dropped");

    append_reads(&log, 1);
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 2);
}

#[test]
fn file_without_any_newline_is_truncated_to_zero() {
    let fixture = Fixture::new();
    let garbage = b"garbage-without-newline";
    write_bytes(&fixture.current(), garbage);

    let log = fixture.open();
    assert!(log.is_healthy());
    let repair = log.take_repair_report().expect("repair report");
    assert_eq!(repair.truncated_bytes, garbage.len() as u64);
    assert_eq!(fixture.read_current(), Vec::<u8>::new());
}

#[test]
fn complete_record_without_newline_is_preserved() {
    let fixture = Fixture::new();
    let complete = {
        let log = fixture.open();
        append_reads(&log, 1);
        fixture.read_current()
    };
    let without_newline = &complete[..complete.len() - 1];
    write_bytes(&fixture.current(), without_newline);

    let log = fixture.open();
    assert!(
        log.take_repair_report().is_none(),
        "a complete record is not a truncation repair"
    );
    assert_eq!(fixture.read_current(), complete, "newline was added");
    assert!(!log.verify().expect("verify").damage);

    append_reads(&log, 1);
    assert_eq!(log.verify().expect("verify").records, 2);
}

#[test]
fn repair_is_idempotent() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 2);
    }
    let full = fixture.read_current();
    write_bytes(&fixture.current(), &full[..full.len() - 5]);
    let first = fixture.open();
    assert!(first.take_repair_report().is_some());
    let repaired = fixture.read_current();
    drop(first);

    let second = fixture.open();
    assert!(second.take_repair_report().is_none());
    assert_eq!(fixture.read_current(), repaired);
}

#[test]
fn mid_file_damage_is_not_truncated_and_fails_closed() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 3);
    }
    let text = String::from_utf8(fixture.read_current()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    lines[1] = "GARBAGE-LINE".to_string();
    let damaged: Vec<u8> = format!("{}\n", lines.join("\n")).into_bytes();
    write_bytes(&fixture.current(), &damaged);

    let log = fixture.open();
    assert!(!log.is_healthy());
    let status = log.status();
    assert_eq!(
        status
            .failure
            .as_ref()
            .map(|failure| failure.reason.as_str()),
        Some("audit_damaged")
    );
    assert!(!status.damage.is_empty());
    assert_eq!(
        fixture.read_current(),
        damaged,
        "damage must not be rewritten"
    );

    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/x.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(log.tail(10).is_err(), "queries refuse a damaged trail");
    assert!(log.summary(None).is_err());
    let report = log.verify().expect("verify");
    assert!(report.damage);
    assert_eq!(
        report.records, 2,
        "readable records after damage are counted"
    );
}

#[test]
fn repair_sync_failure_keeps_audit_fail_closed() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 2);
    }
    let full = fixture.read_current();
    // Cut into the second line only; the first complete line must survive.
    write_bytes(&fixture.current(), &full[..full.len() - 4]);

    fault::fail_next_repair_sync();
    let log = fixture.open();
    assert!(!log.is_healthy());
    assert_eq!(
        log.status()
            .failure
            .as_ref()
            .map(|failure| failure.reason.as_str()),
        Some("repair_failed")
    );
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/x.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    drop(log);

    fault::reset();
    let reopened = fixture.open();
    assert!(reopened.is_healthy());
    let report = reopened.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 1);
}

#[test]
fn open_and_append_create_only_runtime_files() {
    let dir = tempdir().expect("tempdir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
    // No `ensure_runtime`: opening must be read-only.
    let log = AuditLog::open(&data, &Settings::new()).expect("open audit");
    assert!(
        !data.grain_dir().exists(),
        "open must not create directories"
    );
    assert!(log.tail(10).expect("empty tail").is_empty());
    assert_eq!(log.summary(None).expect("empty summary").total, 0);

    append_reads(&log, 1);
    assert!(data.audit_path().is_file());
    assert!(!data.notes_dir().exists());
    assert!(!data.secrets_dir().exists());
}

// ---- rotation ---------------------------------------------------------------

#[test]
fn rotation_moves_current_to_one_and_keeps_the_chain() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 5);
    append_reads(&log, 3);

    assert!(fixture.rotated(1).is_file(), "rotation must have happened");
    assert!(!fixture.rotated(2).exists());
    let older = read_records(&fixture.rotated(1));
    assert_eq!(older.len(), 2);
    let current = fixture.current_records();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].prev_hash, older.last().unwrap().hash);

    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 3);
}

#[test]
fn rotation_exactly_at_the_threshold_does_not_rotate() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    // Exactly two lines fit: the second append must not rotate.
    let log = fixture.open_with(line_len * 2, 5);
    append_reads(&log, 2);
    assert!(!fixture.rotated(1).exists());
    assert_eq!(fixture.current_records().len(), 2);
}

#[test]
fn retention_evicts_oldest_first_and_never_overwrites() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 2);
    append_reads(&log, 5);
    // .2 = records 1,2; .1 = records 3,4; current = record 5.
    let older = line_bytes(&fixture.rotated(2));
    let newer = line_bytes(&fixture.rotated(1));
    assert_eq!(older.len(), 2);
    assert_eq!(newer.len(), 2);
    assert_eq!(fixture.current_records().len(), 1);

    append_reads(&log, 1); // current = records 5,6
    append_reads(&log, 1); // record 7 triggers rotation
    assert!(
        !fixture.rotated(3).exists(),
        "retention keeps at most 2 segments"
    );
    // Transparent oldest-first shift: the previous .1 is now .2 byte-for-byte.
    assert_eq!(line_bytes(&fixture.rotated(2)), newer);
    assert_eq!(line_bytes(&fixture.rotated(1)).len(), 2);
    assert_eq!(fixture.current_records().len(), 1);

    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 5, "only retained records remain readable");
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::ChainStartUnverified));
}

#[test]
fn rotation_keep_one_evicts_the_previous_segment() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 1);
    append_reads(&log, 5);
    assert!(fixture.rotated(1).is_file());
    assert!(!fixture.rotated(2).exists());
    assert_eq!(read_records(&fixture.rotated(1)).len(), 2);
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 3);
}

#[test]
fn rename_no_overwrite_refuses_an_existing_destination() {
    let fixture = Fixture::new();
    let source = fixture.data.grain_dir().join("source");
    let target = fixture.data.grain_dir().join("target");
    write_bytes(&source, b"source");
    write_bytes(&target, b"target");
    let error = rotator::rename_no_overwrite(&source, &target).unwrap_err();
    assert_eq!(error.reason(), Some("audit_rotation_conflict"));
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(fs::read(&target).unwrap(), b"target");
}

// ---- rotation crash recovery -------------------------------------------------

#[test]
fn missing_current_is_recreated_from_the_last_segment_hash() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    {
        let log = fixture.open_with(line_len * 2, 5);
        append_reads(&log, 3); // .1 = records 1,2; current = record 3
    }
    // Crash after `current → .1`, before the new current is created.
    fs::rename(fixture.rotated(1), fixture.rotated(2)).unwrap();
    fs::rename(fixture.current(), fixture.rotated(1)).unwrap();
    let tail = read_records(&fixture.rotated(1));
    let expected_prev = tail.last().unwrap().hash.clone();

    let log = fixture.open();
    assert!(log.is_healthy());
    append_reads(&log, 1);
    let current = fixture.current_records();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].prev_hash, expected_prev);
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 4);
}

#[test]
fn interrupted_rotation_resumes_without_losing_fsynced_rows() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    {
        let log = fixture.open_with(line_len * 2, 5);
        // 9 appends produce .4=[1,2] .3=[3,4] .2=[5,6] .1=[7,8] current=[9].
        append_reads(&log, 9);
    }
    let before: Vec<Vec<Vec<u8>>> = (1..=4).map(|n| line_bytes(&fixture.rotated(n))).collect();
    // Crash after `.4 → .5` while shifting oldest first (hole at `.4`).
    fs::rename(fixture.rotated(4), fixture.rotated(5)).unwrap();

    let log = fixture.open_with(line_len * 2, 5);
    assert!(log.is_healthy());
    append_reads(&log, 2); // current = [9,10]
    append_reads(&log, 1); // triggers rotation: resume from the hole

    assert_eq!(
        line_bytes(&fixture.rotated(5)),
        before[3],
        ".5 must keep old .4"
    );
    assert_eq!(line_bytes(&fixture.rotated(4)), before[2]);
    assert_eq!(line_bytes(&fixture.rotated(3)), before[1]);
    assert_eq!(line_bytes(&fixture.rotated(2)), before[0]);
    assert_eq!(fixture.current_records().len(), 2);
    let report = log.verify().expect("verify");
    assert!(
        !report.damage,
        "a resumed rotation is not corruption: {report:?}"
    );
    assert_eq!(report.records, 12, "every fsynced row survives");
}

#[test]
fn ambiguous_rotation_state_preserves_files_and_reports_anomaly() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    // Synthetic surviving set with two numbering holes: .4 and .2 exist, .3 and
    // .1 do not (an unclassifiable rotation state).
    let (lines4, _hash4) = chained_lines(ZERO_HASH, 2, "four");
    let (lines2, _hash2) = chained_lines(ZERO_HASH, 2, "two");
    let (lines_current, _) = chained_lines(ZERO_HASH, 2, "current");
    write_segment(&fixture.rotated(4), &lines4);
    write_segment(&fixture.rotated(2), &lines2);
    write_segment(&fixture.current(), &lines_current);
    let four_before = fs::read(fixture.rotated(4)).unwrap();
    let two_before = fs::read(fixture.rotated(2)).unwrap();

    let log = fixture.open_with(line_len * 2, 5);
    assert!(log.is_healthy());
    append_reads(&log, 1); // would rotate, but the state is unclassifiable

    let anomaly = log.rotation_anomaly().expect("rotation anomaly");
    assert_eq!(anomaly.reason, "unclassifiable_rotation_state");
    assert!(
        log.is_healthy(),
        "an anomaly does not block plaintext reads"
    );
    assert_eq!(fs::read(fixture.rotated(4)).unwrap(), four_before);
    assert_eq!(fs::read(fixture.rotated(2)).unwrap(), two_before);
    assert!(!fixture.rotated(1).exists());
    assert!(!fixture.rotated(3).exists());
    assert_eq!(
        fixture.current_records().len(),
        3,
        "append continues in current"
    );

    let report = log.verify().expect("verify");
    assert!(!report.damage, "numbering holes alone are not corruption");
    assert!(report.holes.iter().any(|hole| {
        hole.kind == AuditHoleKind::MissingOrdinal && hole.segment == "audit.jsonl.1"
    }));
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::RotationAnomaly));

    // The anomaly is re-detected from the file set after a restart.
    drop(log);
    let reopened = fixture.open_with(line_len * 2, 5);
    let report = reopened.verify().expect("verify");
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::RotationAnomaly));
}

// ---- read-only queries -------------------------------------------------------

#[test]
fn tail_returns_the_most_recent_records_in_order() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 5);
    let all = fixture.current_records();

    let tail = log.tail(2).expect("tail");
    assert_eq!(tail.len(), 2);
    assert_eq!(tail.records[0].hash, all[3].hash);
    assert_eq!(tail.records[1].hash, all[4].hash);

    assert_eq!(log.tail(TAIL_LIMIT_DEFAULT).expect("tail default").len(), 5);
    assert_eq!(log.tail_default().expect("tail default helper").len(), 5);
    assert_eq!(TAIL_LIMIT_DEFAULT, 100);
    assert_eq!(MAX_TAIL_LIMIT, 1000);
    for invalid in [0, MAX_TAIL_LIMIT + 1] {
        let error = log.tail(invalid).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(error.reason(), Some("limit_out_of_range"));
    }
}

#[test]
fn tail_spans_segments_in_chronological_order() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 2);
    append_reads(&log, 5);
    // State: .2 = records 1,2; .1 = records 3,4; current = record 5.
    let expected: Vec<String> = (0..5).map(entry_name).collect();

    let all = log.tail(10).expect("tail all").entries();
    assert_eq!(all, expected, "multi-segment tail must be chronological");

    let window = log.tail(3).expect("tail window").entries();
    assert_eq!(window, expected[2..].to_vec());
    let window = log.tail(4).expect("tail window").entries();
    assert_eq!(window, expected[1..].to_vec());
    let newest = log.tail(1).expect("tail newest").entries();
    assert_eq!(newest, vec![entry_name(4)]);
}

#[test]
fn empty_log_tail_and_summary() {
    let fixture = Fixture::new();
    let log = fixture.open();
    assert!(log.tail(10).expect("tail").is_empty());
    let summary = log.summary(None).expect("summary");
    assert_eq!(summary.total, 0);
    assert!(summary.by_channel.is_empty());
    assert!(summary.by_op.is_empty());
    assert_eq!(summary.last_at, None);
    let json = serde_json::to_value(&summary).expect("json");
    assert_eq!(
        json,
        serde_json::json!({"total":0,"byChannel":{},"byOp":{},"lastAt":null})
    );
}

#[test]
fn summary_aggregates_by_channel_and_op() {
    let fixture = Fixture::new();
    let log = fixture.open();
    log.append_read(
        AuditChannel::Cli,
        "secrets/a.md",
        AuditOp::Read,
        AuditResult::Ok,
    )
    .unwrap();
    log.append_read(
        AuditChannel::Mcp,
        "secrets/b.md",
        AuditOp::Resolve,
        AuditResult::Denied,
    )
    .unwrap();
    log.append_read(
        AuditChannel::Agent("agent-1".to_string()),
        "secrets/c.md",
        AuditOp::SnapshotRead,
        AuditResult::Error,
    )
    .unwrap();
    log.append_read(
        AuditChannel::Share,
        "shares/staging/abc/1/secrets/d.md",
        AuditOp::MergeRead,
        AuditResult::Ok,
    )
    .unwrap();

    let summary = log.summary(None).expect("summary");
    assert_eq!(summary.total, 4);
    assert_eq!(summary.by_channel.get("cli"), Some(&1));
    assert_eq!(summary.by_channel.get("mcp"), Some(&1));
    assert_eq!(summary.by_channel.get("mcp-agent-agent-1"), Some(&1));
    assert_eq!(summary.by_channel.get("share"), Some(&1));
    assert_eq!(summary.by_op.get("read"), Some(&1));
    assert_eq!(summary.by_op.get("resolve"), Some(&1));
    assert_eq!(summary.by_op.get("snapshot_read"), Some(&1));
    assert_eq!(summary.by_op.get("merge_read"), Some(&1));
    assert!(summary.last_at.is_some());
    let json = serde_json::to_value(&summary).expect("json");
    assert!(json.get("byChannel").is_some());
    assert!(json.get("byOp").is_some());
    assert!(json.get("lastAt").is_some());
}

#[test]
fn summary_since_filters_and_rejects_invalid_timestamps() {
    let fixture = Fixture::new();
    let log = fixture.open();
    append_reads(&log, 2);

    let all = log.summary(Some("2000-01-01T00:00:00Z")).expect("summary");
    assert_eq!(all.total, 2);
    let none = log.summary(Some("2999-01-01T00:00:00Z")).expect("summary");
    assert_eq!(none.total, 0);
    // `lastAt` describes the last readable record, independent of the window.
    assert!(none.last_at.is_some());

    let error = log.summary(Some("not-a-timestamp")).unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);
    assert_eq!(error.reason(), Some("invalid_rfc3339"));
}

#[test]
fn tampered_record_is_detected_and_later_records_stay_readable() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 3);
    }
    let text = String::from_utf8(fixture.read_current()).unwrap();
    let tampered = text.replacen(&entry_name(0), "secrets/e-9999.md", 1);
    write_bytes(&fixture.current(), tampered.as_bytes());

    let log = fixture.open();
    assert!(!log.is_healthy(), "tampering must set fail-closed");
    let report = log.verify().expect("verify");
    assert!(report.damage);
    assert_eq!(report.records, 3, "later records remain observable");
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::PrevHashMismatch && hole.line == 1));
}

#[test]
fn unknown_version_line_is_damage_and_not_counted() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 3);
    }
    let text = String::from_utf8(fixture.read_current()).unwrap();
    // Rewrite only the first record's version (same byte length).
    let tampered = text.replacen("\"v\":1", "\"v\":2", 1);
    write_bytes(&fixture.current(), tampered.as_bytes());

    let log = fixture.open();
    assert!(!log.is_healthy());
    let report = log.verify().expect("verify");
    assert!(report.damage);
    assert_eq!(
        report.records, 2,
        "unknown version lines are not valid audit events"
    );
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::UnknownVersion && hole.line == 1));
}

#[test]
fn deleted_line_is_reported_as_a_chain_gap() {
    let fixture = Fixture::new();
    {
        let log = fixture.open();
        append_reads(&log, 3);
    }
    let text = String::from_utf8(fixture.read_current()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    write_bytes(
        &fixture.current(),
        format!("{}\n{}\n", lines[0], lines[2]).as_bytes(),
    );

    let log = fixture.open();
    assert!(!log.is_healthy());
    let report = log.verify().expect("verify");
    assert!(report.damage);
    assert_eq!(report.records, 2);
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.kind == AuditHoleKind::PrevHashMismatch));
}

#[test]
fn old_damage_outside_the_tail_window_does_not_break_tail() {
    let fixture = Fixture::new();
    let (lines2, hash2) = chained_lines(ZERO_HASH, 1, "old");
    let (lines1, hash1) = chained_lines(&hash2, 2, "newer");
    let (lines_current, _) = chained_lines(&hash1, 2, "current");
    // `.2` contains damage, `.1` and current are clean.
    write_bytes(&fixture.rotated(2), b"garbage-line\n");
    write_segment(&fixture.rotated(1), &lines1);
    write_segment(&fixture.current(), &lines_current);
    let _ = lines2;

    let log = fixture.open();
    assert!(
        log.is_healthy(),
        "damage outside the current segment does not block startup"
    );
    assert_eq!(log.tail(1).expect("tail window").len(), 1);
    assert!(
        log.tail(MAX_TAIL_LIMIT).is_err(),
        "a query that scans the damaged segment must fail"
    );
    assert!(log.summary(None).is_err());
    let report = log.verify().expect("verify");
    assert!(report.damage);
    assert!(report
        .holes
        .iter()
        .any(|hole| hole.segment == "audit.jsonl.2"));
}

#[test]
fn numbering_hole_alone_is_not_corruption() {
    let fixture = Fixture::new();
    // Surviving set {.4, .2, current}: `.3` and `.1` are numbering holes left by
    // interrupted rotations, not damaged data.
    let (lines4, hash4) = chained_lines(ZERO_HASH, 2, "four");
    let (lines2, hash2) = chained_lines(&hash4, 2, "two");
    let (lines_current, _) = chained_lines(&hash2, 2, "current");
    write_segment(&fixture.rotated(4), &lines4);
    write_segment(&fixture.rotated(2), &lines2);
    write_segment(&fixture.current(), &lines_current);

    let log = fixture.open();
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 6);
    assert!(
        report
            .holes
            .iter()
            .filter(|hole| hole.kind == AuditHoleKind::MissingOrdinal)
            .count()
            >= 2
    );
    assert!(log.tail(MAX_TAIL_LIMIT).is_ok());
    assert_eq!(log.summary(None).expect("summary").total, 6);
}

#[test]
fn read_only_queries_do_not_mutate_audit_files() {
    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 5);
    append_reads(&log, 5); // produces .1 and .2

    let mut before: Vec<(PathBuf, Vec<u8>, Option<std::time::SystemTime>)> = Vec::new();
    for entry in fs::read_dir(fixture.data.grain_dir()).expect("read dir") {
        let path = entry.expect("entry").path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("audit.jsonl"))
        {
            let modified = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
            before.push((path.clone(), fs::read(&path).expect("read"), modified));
        }
    }
    assert!(!before.is_empty());

    log.tail(10).expect("tail");
    log.summary(None).expect("summary");
    log.verify().expect("verify");

    for (path, bytes, modified) in before {
        assert_eq!(
            fs::read(&path).expect("re-read"),
            bytes,
            "{}",
            path.display()
        );
        let after = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        assert_eq!(after, modified, "{} mtime changed", path.display());
    }
}

// ---- Linux-only directory fsync fault injection ------------------------------

#[cfg(target_os = "linux")]
#[test]
fn linux_dir_fsync_failure_on_first_append_fails_closed_append() {
    use super::segments;

    let fixture = Fixture::new();
    let log = fixture.open();
    segments::fail_next_dir_fsync();
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/dir-sync.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("dir_fsync_failed"));
    assert_eq!(
        fixture.read_current(),
        Vec::<u8>::new(),
        "line was not written"
    );

    // The next append retries the directory fsync and succeeds.
    append_reads(&log, 1);
    assert!(log.is_healthy());
    assert_eq!(log.verify().expect("verify").records, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_rotation_dir_fsync_failure_is_e_io_and_recovers() {
    use super::segments;

    let line_len = record_line_len();
    let fixture = Fixture::new();
    let log = fixture.open_with(line_len * 2, 5);
    append_reads(&log, 2);

    segments::fail_next_dir_fsync();
    let error = log
        .append_read(
            AuditChannel::Cli,
            "secrets/rotated.md",
            AuditOp::Read,
            AuditResult::Ok,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("dir_fsync_failed"));
    assert!(fixture.rotated(1).is_file(), "rotation itself happened");
    assert_eq!(
        file_len(&fixture.current()),
        0,
        "the new line was not written"
    );

    append_reads(&log, 1);
    assert!(log.is_healthy());
    let report = log.verify().expect("verify");
    assert!(!report.damage);
    assert_eq!(report.records, 3);
}
