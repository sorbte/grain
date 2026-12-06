//! Streaming scan and hash-chain verification over audit segments.
//!
//! The scanner never loads a whole segment into memory (`audit.maxBytes` can be
//! configured up to 1 GiB) and never modifies bytes. It reports every
//! unparseable line, unknown `v` line, broken record hash and `prev_hash`
//! mismatch as a hole with segment/line information and keeps reading past the
//! damage so later records remain observable (`docs/architecture.md` §5.7/§10.3).

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{GrainError, Result};

use super::format::{self, AuditRecord, LineProblemKind, MAX_LINE_BYTES, ZERO_HASH};

/// Kind of anomaly found while scanning the audit trail.
///
/// `is_damage()` distinguishes real corruption (read queries must return
/// `E_IO` instead of presenting a partial trail as complete) from informational
/// rotation history (a numbering hole or an unverifiable chain start left by an
/// evicted/archived segment is normal, `docs/architecture.md` §5.7/§10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditHoleKind {
    /// Line is not a well-formed v1 record.
    UnparseableLine,
    /// `prev_hash` (or the recomputed record hash) does not match the chain.
    PrevHashMismatch,
    /// Line carries a format version other than 1 (damage, not counted).
    UnknownVersion,
    /// Rotated segment ordinal missing after an interrupted rotation (normal).
    MissingOrdinal,
    /// First record of the oldest surviving segment continues an evicted segment
    /// (normal after retention/archival).
    ChainStartUnverified,
    /// Surviving segment set cannot be classified for rotation.
    RotationAnomaly,
}

impl AuditHoleKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnparseableLine => "unparseable_line",
            Self::PrevHashMismatch => "prev_hash_mismatch",
            Self::UnknownVersion => "unknown_version",
            Self::MissingOrdinal => "missing_ordinal",
            Self::ChainStartUnverified => "chain_start_unverified",
            Self::RotationAnomaly => "rotation_anomaly",
        }
    }

    /// Whether this anomaly means the audit trail is damaged.
    pub const fn is_damage(self) -> bool {
        matches!(
            self,
            Self::UnparseableLine | Self::PrevHashMismatch | Self::UnknownVersion
        )
    }
}

/// One anomaly/hole found in the audit trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditHole {
    /// Segment file name (`audit.jsonl` or `audit.jsonl.N`).
    pub segment: String,
    /// 1-based line inside `segment`; `0` for file-set level anomalies.
    pub line: u64,
    pub kind: AuditHoleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AuditHole {
    pub(crate) fn new(
        segment: impl Into<String>,
        line: u64,
        kind: AuditHoleKind,
        reason: Option<String>,
    ) -> Self {
        Self {
            segment: segment.into(),
            line,
            kind,
            reason,
        }
    }
}

/// Full-chain verification report (`doctor check --deep` / tests).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditChainReport {
    /// Number of parseable v1 records (unknown-version/unparseable lines are not
    /// counted as valid audit events).
    pub records: u64,
    /// Every anomaly, including the informational rotation holes.
    pub holes: Vec<AuditHole>,
    /// True when any hole is real damage (`E_IO` for read queries).
    pub damage: bool,
}

impl AuditChainReport {
    pub fn damage_holes(&self) -> impl Iterator<Item = &AuditHole> {
        self.holes.iter().filter(|hole| hole.kind.is_damage())
    }
}

/// Internal scan result for one segment.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScanResult {
    pub records: u64,
    /// Damage holes found inside the segment (never informational kinds).
    pub holes: Vec<AuditHole>,
    /// Line number of the first parseable record when the first physical line
    /// parsed (used to decide whether a chain-start/boundary check is sound).
    pub first_record_line: Option<u64>,
    /// `prev_hash` of the first parseable record.
    pub first_prev_hash: Option<String>,
    /// `hash` of the last parseable record.
    pub last_hash: Option<String>,
}

impl ScanResult {
    pub(crate) fn has_damage(&self) -> bool {
        !self.holes.is_empty()
    }
}

/// Walks segments from oldest to newest, carrying the expected `prev_hash`
/// across segment boundaries and tolerating numbering holes (`§5.7`).
#[derive(Debug, Default)]
pub(crate) struct ChainWalk {
    started: bool,
    previous_key: u64,
    expected: Option<String>,
    expected_known: bool,
}

impl ChainWalk {
    /// Expected `prev_hash` for the first record of the segment whose order key
    /// is `segment_key` (rotated ordinal, current = 0).
    pub(crate) fn expected_for(&self, segment_key: u64) -> Option<&str> {
        if !self.started || self.previous_key != segment_key + 1 || !self.expected_known {
            return None;
        }
        self.expected.as_deref()
    }

    pub(crate) fn is_first(&self) -> bool {
        !self.started
    }

    pub(crate) fn advance(&mut self, segment_key: u64, scan: &ScanResult) {
        if scan.records > 0 {
            self.expected = scan.last_hash.clone();
            // The next segment can only be linked when this segment's chain tail
            // is intact.
            self.expected_known = scan.last_hash.is_some() && !scan.has_damage();
        }
        self.previous_key = segment_key;
        self.started = true;
    }
}

/// Scan a whole segment, including a possible trailing partial line (damage).
pub(crate) fn scan_file<F>(
    path: &Path,
    segment: &str,
    expected_prev: Option<&str>,
    sink: F,
) -> Result<ScanResult>
where
    F: FnMut(u64, &AuditRecord),
{
    let file = File::open(path).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("打开审计段失败 {segment}（{}）：{error}", path.display()),
        )
    })?;
    scan_reader(BufReader::new(file), segment, expected_prev, sink)
}

/// Scan only the newline-terminated prefix of the current segment (startup
/// repair handles the trailing fragment separately).
pub(crate) fn scan_prefix<F>(
    path: &Path,
    segment: &str,
    complete_len: u64,
    expected_prev: Option<&str>,
    sink: F,
) -> Result<ScanResult>
where
    F: FnMut(u64, &AuditRecord),
{
    let file = File::open(path).map_err(|error| {
        GrainError::io_reason(
            "audit_read",
            format!("打开审计段失败 {segment}（{}）：{error}", path.display()),
        )
    })?;
    scan_reader(
        BufReader::new(file.take(complete_len)),
        segment,
        expected_prev,
        sink,
    )
}

fn scan_reader<R, F>(
    mut reader: R,
    segment: &str,
    expected_prev: Option<&str>,
    mut sink: F,
) -> Result<ScanResult>
where
    R: BufRead,
    F: FnMut(u64, &AuditRecord),
{
    let mut result = ScanResult::default();
    let mut expected: Option<String> = expected_prev.map(str::to_string);
    let mut line_number: u64 = 0;
    loop {
        let raw = read_capped_line(&mut reader).map_err(|error| {
            GrainError::io_reason("audit_read", format!("读取审计段失败 {segment}：{error}"))
        })?;
        let Some(raw) = raw else {
            break;
        };
        line_number += 1;
        match raw {
            RawLine::Complete(bytes) => {
                let parsed = std::str::from_utf8(&bytes)
                    .map_err(|_| format::LineProblem {
                        kind: LineProblemKind::Unparseable,
                        reason: "invalid_utf8".to_string(),
                    })
                    .and_then(format::parse_line);
                match parsed {
                    Ok(record) => {
                        if result.first_record_line.is_none() {
                            result.first_record_line = Some(line_number);
                            result.first_prev_hash = Some(record.prev_hash.clone());
                        }
                        if !record.verify_hash() {
                            result.holes.push(AuditHole::new(
                                segment,
                                line_number,
                                AuditHoleKind::PrevHashMismatch,
                                Some("hash_mismatch".to_string()),
                            ));
                        }
                        if let Some(expected) = &expected {
                            if record.prev_hash != *expected {
                                result.holes.push(AuditHole::new(
                                    segment,
                                    line_number,
                                    AuditHoleKind::PrevHashMismatch,
                                    Some("prev_hash".to_string()),
                                ));
                            }
                        }
                        result.records += 1;
                        sink(line_number, &record);
                        expected = Some(record.hash.clone());
                        result.last_hash = Some(record.hash);
                    }
                    Err(problem) => {
                        let kind = match problem.kind {
                            LineProblemKind::Unparseable => AuditHoleKind::UnparseableLine,
                            LineProblemKind::UnknownVersion => AuditHoleKind::UnknownVersion,
                        };
                        result.holes.push(AuditHole::new(
                            segment,
                            line_number,
                            kind,
                            Some(problem.reason),
                        ));
                        // The damaged line's hash is unknown: the next parseable
                        // record restarts chain checking instead of producing a
                        // cascade of false mismatches.
                        expected = None;
                    }
                }
            }
            RawLine::Partial => {
                result.holes.push(AuditHole::new(
                    segment,
                    line_number,
                    AuditHoleKind::UnparseableLine,
                    Some("trailing_partial_line".to_string()),
                ));
                break;
            }
            RawLine::TooLong => {
                result.holes.push(AuditHole::new(
                    segment,
                    line_number,
                    AuditHoleKind::UnparseableLine,
                    Some("line_too_long".to_string()),
                ));
                expected = None;
            }
        }
    }
    Ok(result)
}

enum RawLine {
    /// Newline-terminated line (newline removed).
    Complete(Vec<u8>),
    /// Final bytes without a newline (end of input); the bytes are not needed.
    Partial,
    /// Line exceeds [`MAX_LINE_BYTES`]; the rest of the line was drained.
    TooLong,
}

fn read_capped_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<RawLine>> {
    let mut buffer = Vec::new();
    let read = {
        let mut limited = reader.by_ref().take(MAX_LINE_BYTES as u64 + 1);
        limited.read_until(b'\n', &mut buffer)?
    };
    if read == 0 {
        return Ok(None);
    }
    if buffer.last() == Some(&b'\n') {
        buffer.pop();
        if buffer.len() > MAX_LINE_BYTES {
            return Ok(Some(RawLine::TooLong));
        }
        return Ok(Some(RawLine::Complete(buffer)));
    }
    if read > MAX_LINE_BYTES {
        drain_to_newline(reader)?;
        return Ok(Some(RawLine::TooLong));
    }
    Ok(Some(RawLine::Partial))
}

fn drain_to_newline<R: BufRead>(reader: &mut R) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = {
            let mut limited = reader.by_ref().take(MAX_LINE_BYTES as u64);
            limited.read_until(b'\n', &mut buffer)?
        };
        if read == 0 || buffer.last() == Some(&b'\n') {
            return Ok(());
        }
        if (read as u64) < MAX_LINE_BYTES as u64 {
            // End of input without a newline.
            return Ok(());
        }
    }
}

/// Verify the complete chain across all segments, continuing past damage
/// (`docs/architecture.md` §5.7 D6).
pub(crate) fn verify_chain(
    grain_dir: &Path,
    listing: &super::segments::SegmentListing,
    keep_files: usize,
) -> Result<AuditChainReport> {
    let mut report = AuditChainReport::default();
    let ordinals: Vec<u64> = listing.ordinals();
    if let Some(max_ordinal) = ordinals.last().copied() {
        let present: std::collections::BTreeSet<u64> = ordinals.iter().copied().collect();
        for ordinal in 1..=max_ordinal {
            if !present.contains(&ordinal) {
                report.holes.push(AuditHole::new(
                    super::segments::segment_name(Some(ordinal)),
                    0,
                    AuditHoleKind::MissingOrdinal,
                    Some("interrupted_rotation".to_string()),
                ));
            }
        }
        if let super::rotator::RotationPlan::Anomaly(message) =
            super::rotator::classify(&present, keep_files)
        {
            report.holes.push(AuditHole::new(
                "audit.jsonl*",
                0,
                AuditHoleKind::RotationAnomaly,
                Some(message),
            ));
        }
    }

    let segments = super::segments::ordered_oldest_first(grain_dir, listing);
    let mut walk = ChainWalk::default();
    for segment in &segments {
        let expected = walk.expected_for(segment.order_key()).map(str::to_string);
        let scan = scan_file(
            &segment.path,
            &segment.name,
            expected.as_deref(),
            |_line, _record| {},
        )?;
        let first_segment = walk.is_first();
        if first_segment
            && scan.first_record_line == Some(1)
            && scan.first_prev_hash.as_deref() != Some(ZERO_HASH)
            && scan.first_prev_hash.is_some()
        {
            report.holes.push(AuditHole::new(
                &segment.name,
                1,
                AuditHoleKind::ChainStartUnverified,
                Some("continues_evicted_or_archived_segment".to_string()),
            ));
        }
        report.records += scan.records;
        report.holes.extend(scan.holes.iter().cloned());
        walk.advance(segment.order_key(), &scan);
    }
    report.damage = report.holes.iter().any(|hole| hole.kind.is_damage());
    Ok(report)
}
