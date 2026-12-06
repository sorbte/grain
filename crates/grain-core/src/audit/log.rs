//! `AuditLog`: open/repair, fail-closed append, rotation and read-only queries.
//!
//! See the module documentation in [`super`] for the format, hash chain and
//! platform semantics. The append path is the reason this module exists: it
//! returns `Ok` only after the complete line is written and synced, and it
//! never reports a half line or an unsynced line as recorded.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::error::{GrainError, Result};
use crate::layout::{self, DataDir};
use crate::platform;

use super::chain::{self, AuditChainReport, AuditHole, AuditHoleKind, ChainWalk};
use super::format::{self, AuditChannel, AuditEvent, AuditOp, AuditRecord, AuditResult, ZERO_HASH};
use super::rotator::{self, AuditRotationAnomaly, RotationOutcome};
use super::segments::{self, SegmentListing, TrailingState};

/// Default `audit.maxBytes` (appendix A).
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Minimum `audit.maxBytes` (appendix A).
pub const MIN_AUDIT_MAX_BYTES: u64 = 1024 * 1024;
/// Maximum `audit.maxBytes` (appendix A).
pub const MAX_AUDIT_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Default `audit.keepFiles` (appendix A).
pub const DEFAULT_AUDIT_KEEP_FILES: usize = 5;
/// Minimum `audit.keepFiles` (appendix A).
pub const MIN_AUDIT_KEEP_FILES: usize = 1;
/// Maximum `audit.keepFiles` (appendix A).
pub const MAX_AUDIT_KEEP_FILES: usize = 20;
/// `audit tail` default limit (same as list commands, `§7.7`).
pub const TAIL_LIMIT_DEFAULT: usize = crate::constants::LIST_LIMIT_DEFAULT;
/// `audit tail` maximum limit (`§7.7`).
pub const MAX_TAIL_LIMIT: usize = crate::constants::LIST_LIMIT_MAX;

/// Effective rotation limits (`audit.maxBytes` / `audit.keepFiles`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLimits {
    pub max_bytes: u64,
    pub keep_files: usize,
}

impl AuditLimits {
    /// Explicit limits without clamping (tests/tooling).
    pub const fn new(max_bytes: u64, keep_files: usize) -> Self {
        Self {
            max_bytes,
            keep_files,
        }
    }

    /// Effective settings, clamped to the appendix-A ranges.
    ///
    /// `settings.json` already validates known keys; the clamp keeps the audit
    /// module safe when it is constructed from hand-built settings in tests or
    /// from a future caller.
    pub fn from_settings(settings: &Settings) -> Self {
        let max_bytes = settings.get_u64("audit.maxBytes");
        let keep_files = settings.get_usize("audit.keepFiles");
        Self {
            max_bytes: if max_bytes == 0 {
                DEFAULT_AUDIT_MAX_BYTES
            } else {
                max_bytes.clamp(MIN_AUDIT_MAX_BYTES, MAX_AUDIT_MAX_BYTES)
            },
            keep_files: if keep_files == 0 {
                DEFAULT_AUDIT_KEEP_FILES
            } else {
                keep_files.clamp(MIN_AUDIT_KEEP_FILES, MAX_AUDIT_KEEP_FILES)
            },
        }
    }
}

impl Default for AuditLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_AUDIT_MAX_BYTES,
            keep_files: DEFAULT_AUDIT_KEEP_FILES,
        }
    }
}

/// Why the audit trail is fail-closed (nothing may be returned as recorded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditFailure {
    /// Stable reason: `audit_damaged`, `disk_full`, `dir_fsync_failed`, …
    pub reason: String,
    /// Operator-readable message (never plaintext/tokens).
    pub message: String,
}

impl AuditFailure {
    pub(crate) fn new(reason: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            message: message.into(),
        }
    }

    pub(crate) fn from_error(fallback_reason: &str, error: &GrainError) -> Self {
        Self {
            reason: error
                .reason()
                .map_or_else(|| fallback_reason.to_string(), str::to_string),
            message: error.message.clone(),
        }
    }

    pub(crate) fn to_error(&self) -> GrainError {
        GrainError::io_reason(
            self.reason.clone(),
            format!("审计日志不可用（fail-closed）：{}", self.message),
        )
    }
}

/// Reason for a startup repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditRepairReason {
    /// Trailing bytes did not form a complete v1 record and were truncated.
    PartialTail,
}

impl AuditRepairReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PartialTail => "partial_tail",
        }
    }
}

/// Report of the startup repair; the daemon records it as the structured
/// `audit.repair` event in `daemon.log` (this module never writes that file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRepairReport {
    /// Segment that was repaired (`audit.jsonl`).
    pub segment: String,
    /// Number of bytes truncated from the trailing partial line.
    pub truncated_bytes: u64,
    pub reason: AuditRepairReason,
}

impl AuditRepairReport {
    /// Structured `audit.repair` `daemon.log` event (`§5.7`).
    pub fn log_event(&self) -> serde_json::Value {
        serde_json::json!({
            "v": 1,
            "ts": layout::now_rfc3339(),
            "event": "audit.repair",
            "segment": self.segment,
            "truncatedBytes": self.truncated_bytes,
            "reason": self.reason.as_str(),
        })
    }
}

/// Snapshot of the audit subsystem state (doctor/status/tests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditStatus {
    /// False when the trail is fail-closed and appends/read queries return
    /// `E_IO` until the damage is archived and the daemon restarted.
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<AuditFailure>,
    /// Damage holes found while opening/repairing the current segment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub damage: Vec<AuditHole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<AuditRepairReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_anomaly: Option<AuditRotationAnomaly>,
    /// Current segment length in bytes.
    pub current_bytes: u64,
}

/// Result of [`AuditLog::tail`]: the most recent records in chronological
/// (append/chain) order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditTail {
    pub records: Vec<AuditRecord>,
}

impl AuditTail {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// Result of [`AuditLog::summary`] (`{total,byChannel,byOp,lastAt}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSummary {
    pub total: u64,
    pub by_channel: BTreeMap<String, u64>,
    pub by_op: BTreeMap<String, u64>,
    /// Timestamp of the last readable record; `null` for an empty log.
    pub last_at: Option<String>,
}

/// Synchronous audit sink used by callers that must not return plaintext before
/// the audit append succeeded (`docs/architecture.md` §5.7/§6.6/§8.5).
pub trait AuditSink: Send + Sync {
    /// Append one plaintext-read audit event. Success means the record is
    /// durable; failure means the caller MUST NOT return plaintext.
    fn append_read(
        &self,
        channel: AuditChannel,
        entry: &str,
        op: AuditOp,
        result: AuditResult,
    ) -> Result<()>;

    /// Most recent `limit` records in chronological order (1..=1000).
    fn tail(&self, limit: usize) -> Result<AuditTail>;

    /// Aggregate the retained trail (`since` filters by RFC3339 timestamp).
    fn summary(&self, since: Option<&str>) -> Result<AuditSummary>;
}

#[derive(Debug)]
struct AuditInner {
    /// Length of the current segment in bytes, kept in sync with the file.
    current_len: u64,
    /// Hash of the last durable record of the chain (zeros for a fresh chain).
    last_hash: String,
    fail_closed: Option<AuditFailure>,
    damage: Vec<AuditHole>,
    repair: Option<AuditRepairReport>,
    rotation_anomaly: Option<AuditRotationAnomaly>,
    /// A directory entry change still needs its directory fsync (Linux).
    dir_sync_pending: bool,
}

impl Default for AuditInner {
    fn default() -> Self {
        Self {
            current_len: 0,
            last_hash: ZERO_HASH.to_string(),
            fail_closed: None,
            damage: Vec::new(),
            repair: None,
            rotation_anomaly: None,
            dir_sync_pending: false,
        }
    }
}

/// Audit log handle. One instance is owned by the daemon's `Engine` (single
/// writer); read-only queries take the read lock and never mutate files.
pub struct AuditLog {
    grain_dir: PathBuf,
    current_path: PathBuf,
    limits: AuditLimits,
    inner: RwLock<AuditInner>,
}

impl fmt::Debug for AuditLog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuditLog")
            .field("current_path", &self.current_path)
            .field("limits", &self.limits)
            .finish()
    }
}

impl AuditLog {
    /// Open the audit log and repair a trailing partial line (`§5.7`).
    ///
    /// The daemon calls this while initializing the engine (before `recovery`
    /// and before `ready`). Audit-data damage or unreadable audit state does not
    /// fail the open: it is represented as a fail-closed [`AuditStatus`] so the
    /// daemon can still start while plaintext reads stay fail-closed (`§10.3`).
    /// The `Result` covers argument/path errors only.
    pub fn open(data_dir: &DataDir, settings: &Settings) -> Result<Self> {
        Ok(Self::from_limits(
            data_dir.grain_dir(),
            AuditLimits::from_settings(settings),
        ))
    }

    /// Open with explicit limits; used by unit tests (production reads the
    /// documented `audit.*` settings through [`AuditLog::open`]).
    #[cfg(test)]
    pub(crate) fn open_with_limits(data_dir: &DataDir, limits: AuditLimits) -> Result<Self> {
        Ok(Self::from_limits(data_dir.grain_dir(), limits))
    }

    fn from_limits(grain_dir: PathBuf, limits: AuditLimits) -> Self {
        let inner = match Self::load(&grain_dir) {
            Ok(inner) => inner,
            Err(error) => AuditInner {
                fail_closed: Some(AuditFailure::from_error("audit_unavailable", &error)),
                ..AuditInner::default()
            },
        };
        Self {
            current_path: segments::current_path(&grain_dir),
            grain_dir,
            limits,
            inner: RwLock::new(inner),
        }
    }

    /// Current audit file path (`.grain/audit.jsonl`).
    pub fn path(&self) -> &Path {
        &self.current_path
    }

    /// `.grain/` directory holding the audit segments.
    pub fn grain_dir(&self) -> &Path {
        &self.grain_dir
    }

    /// Effective rotation limits.
    pub fn limits(&self) -> AuditLimits {
        self.limits
    }

    /// Append one audit event. Fail-closed: `Ok` means the complete line is
    /// durable (`docs/architecture.md` §5.7/§10.1).
    pub fn append(&self, event: AuditEvent) -> Result<()> {
        event.validate()?;
        let mut inner = self.inner.write();
        self.append_locked(&event, &mut inner)
    }

    /// Append one plaintext-read event. The caller MUST return plaintext only
    /// after this returns `Ok`; on failure it MUST return `E_IO` and no
    /// plaintext (`docs/architecture.md` §6.6/§8.5).
    pub fn append_read(
        &self,
        channel: AuditChannel,
        entry: &str,
        op: AuditOp,
        result: AuditResult,
    ) -> Result<()> {
        self.append(AuditEvent::new(channel, entry, op, result))
    }

    /// Most recent `limit` records in chronological order.
    ///
    /// The scanned range is every segment read for the window; if that range
    /// contains damage the query returns `E_IO` instead of presenting the trail
    /// as complete (`§5.7`/§10.3). Numbering holes are not damage.
    pub fn tail(&self, limit: usize) -> Result<AuditTail> {
        if limit == 0 || limit > MAX_TAIL_LIMIT {
            return Err(GrainError::invalid_field(
                "limit",
                format!("limit 必须在 1..={MAX_TAIL_LIMIT} 之间"),
            )
            .with_reason("limit_out_of_range"));
        }
        let inner = self.inner.read();
        if let Some(failure) = &inner.fail_closed {
            return Err(failure.to_error());
        }
        let listing = segments::list(&self.grain_dir)?;
        let segments = segments::ordered_newest_first(&self.grain_dir, &listing);
        // `records` holds the collected suffix in chronological order. Segments
        // are scanned newest first, so each older segment contributes only its
        // last `remaining` records, prepended as a block.
        let mut records: VecDeque<AuditRecord> = VecDeque::with_capacity(limit);
        let mut holes: Vec<AuditHole> = Vec::new();
        let mut newer: Option<NewerBoundary> = None;
        for segment in segments {
            if records.len() >= limit {
                break;
            }
            let remaining = limit - records.len();
            let mut segment_tail: VecDeque<AuditRecord> = VecDeque::with_capacity(remaining);
            let scan = chain::scan_file(&segment.path, &segment.name, None, |_line, record| {
                // Keep the newest `remaining` records of this segment; older
                // records cannot enter the tail window.
                if segment_tail.len() == remaining {
                    segment_tail.pop_front();
                }
                segment_tail.push_back(record.clone());
            })?;
            if let Some(boundary) = newer.take() {
                if boundary.adjacent_to(segment.order_key())
                    && boundary.first_record_line == Some(1)
                    && !scan.has_damage()
                {
                    if let (Some(first_prev), Some(older_last)) =
                        (&boundary.first_prev_hash, &scan.last_hash)
                    {
                        if first_prev != older_last {
                            holes.push(AuditHole::new(
                                boundary.segment_name,
                                1,
                                AuditHoleKind::PrevHashMismatch,
                                Some("segment_boundary".to_string()),
                            ));
                        }
                    }
                }
            }
            holes.extend(scan.holes.iter().cloned());
            // The segment is older than everything already collected: prepend
            // its retained suffix while keeping chronological order.
            while let Some(record) = segment_tail.pop_back() {
                records.push_front(record);
            }
            newer = Some(NewerBoundary {
                segment_key: segment.order_key(),
                segment_name: segment.name,
                first_record_line: scan.first_record_line,
                first_prev_hash: scan.first_prev_hash,
            });
        }
        if !holes.is_empty() {
            return Err(damaged_error(
                holes.len(),
                "审计日志在本次读取范围内包含损坏，拒绝把不完整结果当作完整返回",
            ));
        }
        Ok(AuditTail {
            records: records.into_iter().collect(),
        })
    }

    /// Most recent records with the documented default limit
    /// ([`TAIL_LIMIT_DEFAULT`], 100; `§7.7`).
    pub fn tail_default(&self) -> Result<AuditTail> {
        self.tail(TAIL_LIMIT_DEFAULT)
    }

    /// Aggregate the retained trail (`since` is an optional RFC3339 lower
    /// bound). The whole trail is scanned, so any damage makes the query
    /// `E_IO`; an empty log returns zero totals and `lastAt=null`.
    pub fn summary(&self, since: Option<&str>) -> Result<AuditSummary> {
        let since_millis = match since {
            Some(text) => Some(
                chrono::DateTime::parse_from_rfc3339(text)
                    .map_err(|_| {
                        GrainError::invalid_field("since", "since 必须是 RFC3339 时间戳")
                            .with_reason("invalid_rfc3339")
                    })?
                    .timestamp_millis(),
            ),
            None => None,
        };
        let inner = self.inner.read();
        if let Some(failure) = &inner.fail_closed {
            return Err(failure.to_error());
        }
        let listing = segments::list(&self.grain_dir)?;
        let segments = segments::ordered_oldest_first(&self.grain_dir, &listing);
        let mut summary = AuditSummary::default();
        let mut damaged = false;
        let mut walk = ChainWalk::default();
        for segment in segments {
            let expected = walk.expected_for(segment.order_key()).map(str::to_string);
            let scan = chain::scan_file(
                &segment.path,
                &segment.name,
                expected.as_deref(),
                |_line, record| {
                    // `lastAt` is the last readable record regardless of the
                    // `since` window (the log's most recent activity).
                    summary.last_at = Some(record.ts.clone());
                    if let Some(since_millis) = since_millis {
                        let record_millis = chrono::DateTime::parse_from_rfc3339(&record.ts)
                            .map(|ts| ts.timestamp_millis())
                            .unwrap_or(i64::MIN);
                        if record_millis < since_millis {
                            return;
                        }
                    }
                    summary.total += 1;
                    *summary
                        .by_channel
                        .entry(record.channel.to_wire())
                        .or_insert(0) += 1;
                    *summary
                        .by_op
                        .entry(record.op.as_str().to_string())
                        .or_insert(0) += 1;
                },
            )?;
            damaged |= scan.has_damage();
            walk.advance(segment.order_key(), &scan);
        }
        if damaged {
            return Err(damaged_error(
                1,
                "审计日志包含损坏，拒绝返回看起来完整的汇总",
            ));
        }
        Ok(summary)
    }

    /// Full scan of every segment for `doctor check --deep`/tests. Never
    /// modifies data and continues past damage to report later places.
    pub fn verify(&self) -> Result<AuditChainReport> {
        let inner = self.inner.read();
        let listing = segments::list(&self.grain_dir)?;
        let mut report = chain::verify_chain(&self.grain_dir, &listing, self.limits.keep_files)?;
        if let Some(anomaly) = &inner.rotation_anomaly {
            if !report
                .holes
                .iter()
                .any(|hole| hole.kind == AuditHoleKind::RotationAnomaly)
            {
                report.holes.push(AuditHole::new(
                    "audit.jsonl*",
                    0,
                    AuditHoleKind::RotationAnomaly,
                    Some(anomaly.message.clone()),
                ));
            }
        }
        report.damage = report.holes.iter().any(|hole| hole.kind.is_damage());
        Ok(report)
    }

    /// Snapshot of the audit state (repair report, fail-closed reason, anomaly).
    pub fn status(&self) -> AuditStatus {
        let inner = self.inner.read();
        AuditStatus {
            healthy: inner.fail_closed.is_none(),
            failure: inner.fail_closed.clone(),
            damage: inner.damage.clone(),
            repair: inner.repair.clone(),
            rotation_anomaly: inner.rotation_anomaly.clone(),
            current_bytes: inner.current_len,
        }
    }

    /// True unless the audit trail is fail-closed.
    pub fn is_healthy(&self) -> bool {
        self.inner.read().fail_closed.is_none()
    }

    /// Take the startup repair report (at most once; the daemon announces it in
    /// `daemon.log` before publishing `ready`).
    pub fn take_repair_report(&self) -> Option<AuditRepairReport> {
        self.inner.write().repair.take()
    }

    /// Rotation anomaly observed by an append attempt, if any.
    pub fn rotation_anomaly(&self) -> Option<AuditRotationAnomaly> {
        self.inner.read().rotation_anomaly.clone()
    }

    // ---- internals -----------------------------------------------------

    fn load(grain_dir: &Path) -> Result<AuditInner> {
        let listing = segments::list(grain_dir)?;
        let current = segments::current_path(grain_dir);
        if !listing.has_current {
            let last_hash = Self::fallback_last_hash(&listing)?;
            return Ok(AuditInner {
                last_hash,
                ..AuditInner::default()
            });
        }
        let file_len = fs::metadata(&current)
            .map_err(|error| {
                GrainError::io_reason(
                    "audit_read",
                    format!("读取审计文件元数据失败 {}：{error}", current.display()),
                )
            })?
            .len();
        // Chain start is verifiable only against `.1`; a missing/evicted `.1`
        // means the oldest surviving record's `prev_hash` cannot be checked
        // (`chain_start_unverified`, informational).
        let chain_start = Self::previous_segment_tail_hash(&listing);
        let trailing = segments::inspect_trailing(&current)?;
        let complete_len = trailing.complete_len(file_len);
        let scan = chain::scan_prefix(
            &current,
            segments::CURRENT_NAME,
            complete_len,
            chain_start.as_deref(),
            |_line, _record| {},
        )?;
        if scan.has_damage() {
            return Ok(Self::fail_closed_inner(
                AuditFailure::new(
                    "audit_damaged",
                    format!(
                        "当前审计段存在无法安全修复的损坏（{} 处）；未修改数据，请归档损坏段后重启 daemon",
                        scan.holes.len()
                    ),
                ),
                scan.holes,
                complete_len,
            ));
        }
        let fallback_tail = if scan.records == 0 {
            Some(Self::fallback_last_hash(&listing)?)
        } else {
            None
        };
        let mut last_hash = scan
            .last_hash
            .clone()
            .or(chain_start)
            .or(fallback_tail)
            .unwrap_or_else(|| ZERO_HASH.to_string());
        let mut inner = AuditInner {
            last_hash: last_hash.clone(),
            ..AuditInner::default()
        };
        match trailing {
            TrailingState::Empty | TrailingState::EndsWithNewline => {
                inner.current_len = complete_len;
            }
            TrailingState::Fragment {
                complete_len: fragment_start,
                bytes,
                too_long,
            } => {
                let fragment_record = if too_long {
                    None
                } else {
                    std::str::from_utf8(&bytes)
                        .ok()
                        .and_then(|text| format::parse_line(text).ok())
                };
                let preserved = fragment_record
                    .as_ref()
                    .is_some_and(|record| record.prev_hash == last_hash && record.verify_hash());
                if let Some(record) = fragment_record {
                    if preserved {
                        // Complete record missing only its newline: keep it
                        // (`§5.7`: complete lines MUST NOT be dropped).
                        if let Err(error) = append_terminator(&current) {
                            return Ok(Self::fail_closed_inner(
                                AuditFailure::from_error("repair_failed", &error),
                                Vec::new(),
                                fragment_start,
                            ));
                        }
                        inner.current_len = file_len + 1;
                        last_hash = record.hash.clone();
                        inner.last_hash = last_hash;
                        return Ok(inner);
                    }
                }
                // Unclosed/again-invalid tail: truncate to the last newline.
                if let Err(error) = truncate_to(&current, fragment_start) {
                    return Ok(Self::fail_closed_inner(
                        AuditFailure::from_error("repair_failed", &error),
                        Vec::new(),
                        fragment_start,
                    ));
                }
                inner.current_len = fragment_start;
                inner.repair = Some(AuditRepairReport {
                    segment: segments::CURRENT_NAME.to_string(),
                    truncated_bytes: file_len - fragment_start,
                    reason: AuditRepairReason::PartialTail,
                });
            }
        }
        inner.last_hash = last_hash;
        Ok(inner)
    }

    fn fail_closed_inner(
        failure: AuditFailure,
        damage: Vec<AuditHole>,
        current_len: u64,
    ) -> AuditInner {
        AuditInner {
            current_len,
            fail_closed: Some(failure),
            damage,
            ..AuditInner::default()
        }
    }

    /// Last hash of `.1` when present and its last line parses; `None` means the
    /// chain start cannot be verified (rotation crash with a missing `.1`,
    /// retention eviction or an unreadable `.1` tail).
    fn previous_segment_tail_hash(listing: &SegmentListing) -> Option<String> {
        let path = listing.rotated.get(&1)?;
        let line = segments::last_complete_line(path).ok()??;
        std::str::from_utf8(&line)
            .ok()
            .and_then(|text| format::parse_line(text).ok())
            .map(|record| record.hash)
    }

    /// Last hash of the newest non-empty surviving rotated segment (`.1`, `.2`,
    /// …; `§10.1`: a missing current continues from the last known hash, or
    /// zeros when no segment survives).
    fn fallback_last_hash(listing: &SegmentListing) -> Result<String> {
        for path in listing.rotated.values() {
            match segments::last_complete_line(path) {
                Ok(Some(line)) => {
                    let parsed = std::str::from_utf8(&line)
                        .ok()
                        .and_then(|text| format::parse_line(text).ok());
                    return match parsed {
                        Some(record) => Ok(record.hash),
                        None => Err(GrainError::io_reason(
                            "audit_damaged",
                            format!(
                                "无法从审计段建立链尾哈希：末行损坏 {}；未修改数据，请人工归档后重启",
                                path.display()
                            ),
                        )),
                    };
                }
                // Empty segment: the chain continues in the next older segment.
                Ok(None) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(ZERO_HASH.to_string())
    }

    fn append_locked(&self, event: &AuditEvent, inner: &mut AuditInner) -> Result<()> {
        if let Some(failure) = &inner.fail_closed {
            return Err(failure.to_error());
        }
        self.ensure_current(inner)?;
        self.flush_pending_dir_sync(inner)?;

        let record = AuditRecord::build(&inner.last_hash, layout::now_rfc3339(), event)?;
        let mut line = record.wire_line()?;
        line.push('\n');
        let line_len = line.len() as u64;

        if inner.rotation_anomaly.is_none()
            && inner.current_len > 0
            && inner.current_len.saturating_add(line_len) > self.limits.max_bytes
        {
            match rotator::rotate(&self.grain_dir, &self.current_path, self.limits.keep_files) {
                RotationOutcome::Rotated { dir_sync_error } => {
                    inner.current_len = 0;
                    if let Some(error) = dir_sync_error {
                        inner.dir_sync_pending = true;
                        return Err(error);
                    }
                }
                RotationOutcome::Anomaly(anomaly) => {
                    // Ambiguous state: keep every file and keep appending to the
                    // current segment (`§5.7`); `doctor` reports the anomaly.
                    inner.rotation_anomaly = Some(anomaly);
                }
                RotationOutcome::Failed(error) => {
                    inner.current_len = file_len_or_zero(&self.current_path);
                    return Err(error);
                }
            }
        }

        let previous_len = inner.current_len;
        match append_line(&self.current_path, &line) {
            Ok(()) => {
                inner.current_len = previous_len + line_len;
                inner.last_hash = record.hash;
                Ok(())
            }
            Err(write_error) => {
                let error = write_failure(&write_error);
                match rollback_partial(&self.current_path, previous_len) {
                    // The file is back at its last complete line: report `E_IO`
                    // and stay healthy so the caller may retry.
                    Ok(()) => Err(error),
                    Err(rollback_error) => {
                        let failure = AuditFailure::new(
                            "audit_unavailable",
                            format!(
                                "审计追加失败且回滚半行失败，审计进入 fail-closed：{error}；回滚：{rollback_error}"
                            ),
                        );
                        inner.fail_closed = Some(failure.clone());
                        Err(failure.to_error())
                    }
                }
            }
        }
    }

    fn ensure_current(&self, inner: &mut AuditInner) -> Result<()> {
        match fs::metadata(&self.current_path) {
            Ok(metadata) if metadata.is_file() => Ok(()),
            Ok(_) => Err(GrainError::io_reason(
                "audit_unavailable",
                format!(
                    "审计路径已存在但不是普通文件：{}",
                    self.current_path.display()
                ),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = self.current_path.parent() {
                    if !parent.is_dir() {
                        fs::create_dir_all(parent).map_err(|error| {
                            GrainError::io_reason(
                                "audit_create",
                                format!("创建审计目录失败 {}：{error}", parent.display()),
                            )
                        })?;
                        platform::set_private_perms(parent, true)?;
                    }
                }
                rotator::create_current_file(&self.current_path)?;
                inner.current_len = 0;
                inner.dir_sync_pending = true;
                Ok(())
            }
            Err(error) => Err(GrainError::io_reason(
                "audit_read",
                format!(
                    "读取审计文件元数据失败 {}：{error}",
                    self.current_path.display()
                ),
            )),
        }
    }

    fn flush_pending_dir_sync(&self, inner: &mut AuditInner) -> Result<()> {
        if !inner.dir_sync_pending {
            return Ok(());
        }
        match segments::sync_dir(&self.grain_dir) {
            Ok(()) => {
                inner.dir_sync_pending = false;
                Ok(())
            }
            Err(error) => {
                inner.dir_sync_pending = true;
                Err(error)
            }
        }
    }
}

impl AuditSink for AuditLog {
    fn append_read(
        &self,
        channel: AuditChannel,
        entry: &str,
        op: AuditOp,
        result: AuditResult,
    ) -> Result<()> {
        AuditLog::append_read(self, channel, entry, op, result)
    }

    fn tail(&self, limit: usize) -> Result<AuditTail> {
        AuditLog::tail(self, limit)
    }

    fn summary(&self, since: Option<&str>) -> Result<AuditSummary> {
        AuditLog::summary(self, since)
    }
}

/// `apply_terminator`-style helper: the current segment keeps its chain start.
fn append_terminator(path: &Path) -> Result<()> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|error| {
            GrainError::io_reason(
                "repair_failed",
                format!("打开审计文件失败（修复补换行）{}：{error}", path.display()),
            )
        })?;
    file.write_all(b"\n").map_err(|error| {
        GrainError::io_reason(
            "repair_failed",
            format!("补写换行失败 {}：{error}", path.display()),
        )
    })?;
    repair_sync(&file, path)
}

fn truncate_to(path: &Path, len: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(path).map_err(|error| {
        GrainError::io_reason(
            "repair_failed",
            format!("打开审计文件失败（修复截断）{}：{error}", path.display()),
        )
    })?;
    file.set_len(len).map_err(|error| {
        GrainError::io_reason(
            "repair_failed",
            format!("截断审计文件失败 {}：{error}", path.display()),
        )
    })?;
    repair_sync(&file, path)
}

fn repair_sync(file: &File, path: &Path) -> Result<()> {
    #[cfg(test)]
    if fault::take_repair_sync() {
        return Err(GrainError::io_reason(
            "repair_failed",
            format!("审计修复 fsync 失败（测试注入）：{}", path.display()),
        ));
    }
    file.sync_all().map_err(|error| {
        GrainError::io_reason(
            "repair_failed",
            format!(
                "审计修复 fsync 失败，修复未持久化：{}：{error}",
                path.display()
            ),
        )
    })
}

/// Append one complete line and sync the file before returning.
fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().append(true).open(path)?;
    #[cfg(test)]
    if let Some(raw_error) = fault::take_write_raw() {
        // Simulate a write that failed after a partial line reached the file.
        let split = line.len() / 2;
        if split > 0 {
            file.write_all(&line.as_bytes()[..split])?;
        }
        return Err(io::Error::from_raw_os_error(raw_error));
    }
    file.write_all(line.as_bytes())?;
    #[cfg(test)]
    if fault::take_file_sync() {
        return Err(io::Error::other("injected file sync failure"));
    }
    file.sync_all()?;
    Ok(())
}

/// Roll a failed append back to the last complete line boundary.
fn rollback_partial(path: &Path, len: u64) -> io::Result<()> {
    #[cfg(test)]
    if fault::take_rollback() {
        return Err(io::Error::other("injected rollback failure"));
    }
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_all()?;
    Ok(())
}

fn file_len_or_zero(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| {
            if metadata.is_file() {
                metadata.len()
            } else {
                0
            }
        })
        .unwrap_or(0)
}

fn write_failure(error: &io::Error) -> GrainError {
    if is_disk_full(error) {
        GrainError::io_reason(
            "disk_full",
            format!("审计追加失败：磁盘空间不足，事件未记录（{error}）"),
        )
    } else {
        GrainError::io_reason(
            "audit_write",
            format!("审计追加失败，事件未记录（{error}）"),
        )
    }
}

fn is_disk_full(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    match error.raw_os_error() {
        // ENOSPC on Unix.
        #[cfg(unix)]
        Some(28) => true,
        // ERROR_HANDLE_DISK_FULL / ERROR_DISK_FULL on Windows.
        #[cfg(windows)]
        Some(39) | Some(112) => true,
        _ => false,
    }
}

fn damaged_error(count: usize, context: &str) -> GrainError {
    GrainError::io_reason(
        "audit_damaged",
        format!("{context}（{count} 处）；请归档 .grain/audit.jsonl* 中损坏段后重启 daemon"),
    )
}

/// Boundary information for cross-segment chain checks in [`AuditLog::tail`].
struct NewerBoundary {
    segment_key: u64,
    segment_name: String,
    first_record_line: Option<u64>,
    first_prev_hash: Option<String>,
}

impl NewerBoundary {
    fn adjacent_to(&self, older_key: u64) -> bool {
        self.segment_key + 1 == older_key
    }
}

#[cfg(test)]
pub(crate) mod fault {
    //! Thread-local fault injection for the fail-closed append/repair tests.
    //!
    //! This is compiled only in test builds: production code has no way to make
    //! an append fail on demand.

    use std::cell::Cell;

    #[derive(Debug, Clone, Copy, Default)]
    struct Injected {
        write_raw: Option<i32>,
        file_sync: bool,
        rollback: bool,
        repair_sync: bool,
    }

    thread_local! {
        static STATE: Cell<Injected> = const { Cell::new(Injected {
            write_raw: None,
            file_sync: false,
            rollback: false,
            repair_sync: false,
        }) };
    }

    fn update(change: impl FnOnce(&mut Injected)) {
        STATE.with(|cell| {
            let mut state = cell.get();
            change(&mut state);
            cell.set(state);
        });
    }

    /// Clear all pending injections (thread-local).
    pub(crate) fn reset() {
        STATE.with(|cell| cell.set(Injected::default()));
    }

    /// Next append write fails with `raw` after writing half of the line.
    pub(crate) fn fail_next_write_raw(raw: i32) {
        update(|state| state.write_raw = Some(raw));
    }

    /// Next append file sync fails after the complete line was written.
    pub(crate) fn fail_next_file_sync() {
        update(|state| state.file_sync = true);
    }

    /// Next rollback (truncate + sync) fails, forcing fail-closed.
    pub(crate) fn fail_next_rollback() {
        update(|state| state.rollback = true);
    }

    /// Next startup-repair sync fails, forcing fail-closed.
    pub(crate) fn fail_next_repair_sync() {
        update(|state| state.repair_sync = true);
    }

    /// Raw OS error code for a disk-full write failure on this platform.
    pub(crate) fn disk_full_raw_error() -> i32 {
        #[cfg(unix)]
        {
            28 // ENOSPC
        }
        #[cfg(windows)]
        {
            112 // ERROR_DISK_FULL
        }
        #[cfg(not(any(unix, windows)))]
        {
            28
        }
    }

    /// Raw OS error code for a generic I/O write failure on this platform.
    pub(crate) fn generic_write_raw_error() -> i32 {
        #[cfg(unix)]
        {
            5 // EIO
        }
        #[cfg(windows)]
        {
            32 // ERROR_SHARING_VIOLATION
        }
        #[cfg(not(any(unix, windows)))]
        {
            5
        }
    }

    pub(crate) fn take_write_raw() -> Option<i32> {
        STATE.with(|cell| {
            let mut state = cell.get();
            let value = state.write_raw.take();
            cell.set(state);
            value
        })
    }

    pub(crate) fn take_file_sync() -> bool {
        STATE.with(|cell| {
            let mut state = cell.get();
            let value = std::mem::take(&mut state.file_sync);
            cell.set(state);
            value
        })
    }

    pub(crate) fn take_rollback() -> bool {
        STATE.with(|cell| {
            let mut state = cell.get();
            let value = std::mem::take(&mut state.rollback);
            cell.set(state);
            value
        })
    }

    pub(crate) fn take_repair_sync() -> bool {
        STATE.with(|cell| {
            let mut state = cell.get();
            let value = std::mem::take(&mut state.repair_sync);
            cell.set(state);
            value
        })
    }
}
