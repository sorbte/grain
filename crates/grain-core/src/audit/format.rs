//! Audit line format v1 (`docs/architecture.md` §5.7/§5.12).
//!
//! Serialization is the contract: the line is a compact JSON object whose keys
//! are emitted in alphabetical order, and the hash input excludes the `hash`
//! field only. Both properties are implemented here and covered by a stable
//! test vector so a refactor cannot silently change the on-disk format.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{GrainError, Result};
use crate::layout;

/// The only audit line format version this build writes and reads.
pub const AUDIT_FORMAT_VERSION: u32 = 1;

/// `prev_hash` of the first record of a fresh chain: 64 ASCII `0`.
pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Maximum accepted `entry` length in bytes (`docs/architecture.md` §8.6:
/// a single path is at most 1024 bytes).
pub(crate) const MAX_ENTRY_BYTES: usize = 1024;

/// Upper bound for one serialized audit line (excluding the trailing newline).
///
/// The documented record has bounded fields (`entry` ≤ 1 KiB + five short
/// strings + two 64-hex hashes), so anything larger cannot be a record this
/// build wrote; the scanner treats it as damage instead of allocating without
/// bound.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024;

/// Maximum characters of an `mcp-agent-<label>` label.
const MAX_AGENT_LABEL_CHARS: usize = 64;

/// Length of a lowercase hexadecimal SHA-256 (`prev_hash`/`hash`).
const HASH_HEX_CHARS: usize = 64;

/// `entry` prefixes accepted for plaintext reads: data-directory-relative paths
/// only (never a title or field value).
const ENTRY_PREFIXES: [&str; 3] = ["notes/", "secrets/", "shares/"];

/// Audit channel of a plaintext read (`docs/architecture.md` §5.7).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AuditChannel {
    /// Local CLI command.
    Cli,
    /// MCP client (human session).
    Mcp,
    /// MCP agent credential; the label is a slug and is not secret material.
    Agent(String),
    /// Share merge/snapshot path.
    Share,
}

impl AuditChannel {
    /// MCP agent channel; rejects labels that are not plain slugs.
    pub fn agent(label: impl Into<String>) -> Result<Self> {
        let label = label.into();
        validate_agent_label(&label)?;
        Ok(Self::Agent(label))
    }

    /// Wire value: `cli`, `mcp`, `mcp-agent-<label>` or `share`.
    pub fn to_wire(&self) -> String {
        match self {
            Self::Cli => "cli".to_string(),
            Self::Mcp => "mcp".to_string(),
            Self::Agent(label) => format!("mcp-agent-{label}"),
            Self::Share => "share".to_string(),
        }
    }

    /// Parse a documented wire value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "cli" => Some(Self::Cli),
            "mcp" => Some(Self::Mcp),
            "share" => Some(Self::Share),
            _ => {
                let label = text.strip_prefix("mcp-agent-")?;
                if validate_agent_label(label).is_ok() {
                    Some(Self::Agent(label.to_string()))
                } else {
                    None
                }
            }
        }
    }
}

impl fmt::Display for AuditChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

impl Serialize for AuditChannel {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_wire())
    }
}

impl<'de> Deserialize<'de> for AuditChannel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ChannelVisitor;

        impl Visitor<'_> for ChannelVisitor {
            type Value = AuditChannel;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("审计 channel 字符串（cli|mcp|mcp-agent-<label>|share）")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                AuditChannel::parse(value)
                    .ok_or_else(|| E::custom(format!("未知审计 channel：{value}")))
            }
        }

        deserializer.deserialize_str(ChannelVisitor)
    }
}

/// Operation recorded by an audit event (`docs/architecture.md` §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOp {
    /// Read one entry.
    Read,
    /// Resolve entries in batch.
    Resolve,
    /// Read staged secrets while merging a share.
    MergeRead,
    /// Read secrets while building/comparing a snapshot.
    SnapshotRead,
}

impl AuditOp {
    pub const ALL: [Self; 4] = [
        Self::Read,
        Self::Resolve,
        Self::MergeRead,
        Self::SnapshotRead,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Resolve => "resolve",
            Self::MergeRead => "merge_read",
            Self::SnapshotRead => "snapshot_read",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.as_str() == text)
    }
}

/// Outcome recorded by an audit event (`docs/architecture.md` §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditResult {
    Ok,
    Denied,
    Error,
}

impl AuditResult {
    pub const ALL: [Self; 3] = [Self::Ok, Self::Denied, Self::Error];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Denied => "denied",
            Self::Error => "error",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|result| result.as_str() == text)
    }
}

/// One append request. The writer owns `ts`, `prev_hash` and `hash`; callers
/// only provide the documented event fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    /// Format version; the writer only accepts v1.
    pub version: u32,
    pub channel: AuditChannel,
    /// Data-directory-relative path (never a title, field value or plaintext).
    pub entry: String,
    pub op: AuditOp,
    pub result: AuditResult,
}

impl AuditEvent {
    /// Event for the current format version.
    pub fn new(
        channel: AuditChannel,
        entry: impl Into<String>,
        op: AuditOp,
        result: AuditResult,
    ) -> Self {
        Self {
            version: AUDIT_FORMAT_VERSION,
            channel,
            entry: entry.into(),
            op,
            result,
        }
    }

    /// Event with an explicit format version. The writer rejects anything but
    /// v1 with `E_UNSUPPORTED` and writes nothing (`§5.12`).
    pub fn with_version(
        version: u32,
        channel: AuditChannel,
        entry: impl Into<String>,
        op: AuditOp,
        result: AuditResult,
    ) -> Self {
        Self {
            version,
            channel,
            entry: entry.into(),
            op,
            result,
        }
    }

    /// Validate the event before any file is touched.
    pub fn validate(&self) -> Result<()> {
        if self.version != AUDIT_FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "审计行格式版本 {} 不受支持（仅支持 v{AUDIT_FORMAT_VERSION}）",
                self.version
            ))
            .with_reason("audit_format_version"));
        }
        validate_entry(&self.entry)?;
        if let AuditChannel::Agent(label) = &self.channel {
            validate_agent_label(label)?;
        }
        Ok(())
    }
}

/// A persisted audit record: one line of the hash chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub v: u32,
    pub ts: String,
    pub channel: AuditChannel,
    pub entry: String,
    pub op: AuditOp,
    pub result: AuditResult,
    pub prev_hash: String,
    pub hash: String,
}

impl AuditRecord {
    /// Build a record that extends the chain whose last hash is `prev_hash`.
    pub(crate) fn build(prev_hash: &str, ts: String, event: &AuditEvent) -> Result<Self> {
        event.validate()?;
        let canonical = canonical_json(
            event.version,
            &ts,
            &event.channel,
            &event.entry,
            event.op,
            event.result,
            prev_hash,
        )?;
        let hash = hash_canonical(prev_hash, &canonical);
        Ok(Self {
            v: event.version,
            ts,
            channel: event.channel.clone(),
            entry: event.entry.clone(),
            op: event.op,
            result: event.result,
            prev_hash: prev_hash.to_string(),
            hash,
        })
    }

    /// Canonical JSON of every field except `hash` (keys alphabetical), used as
    /// the hash input.
    pub(crate) fn canonical_json(&self) -> Result<String> {
        canonical_json(
            self.v,
            &self.ts,
            &self.channel,
            &self.entry,
            self.op,
            self.result,
            &self.prev_hash,
        )
    }

    /// The complete wire line without the trailing newline.
    pub(crate) fn wire_line(&self) -> Result<String> {
        let mut object = Map::new();
        object.insert("channel".to_string(), Value::String(self.channel.to_wire()));
        object.insert("entry".to_string(), Value::String(self.entry.clone()));
        object.insert("hash".to_string(), Value::String(self.hash.clone()));
        object.insert(
            "op".to_string(),
            Value::String(self.op.as_str().to_string()),
        );
        object.insert(
            "prev_hash".to_string(),
            Value::String(self.prev_hash.clone()),
        );
        object.insert(
            "result".to_string(),
            Value::String(self.result.as_str().to_string()),
        );
        object.insert("ts".to_string(), Value::String(self.ts.clone()));
        object.insert(
            "v".to_string(),
            Value::Number(serde_json::Number::from(self.v)),
        );
        serde_json::to_string(&Value::Object(object))
            .map_err(|error| GrainError::io_reason("audit_serialize", error.to_string()))
    }

    /// Recompute the hash from the documented fields and compare it with the
    /// stored `hash` (a mismatch means the line was modified).
    pub(crate) fn verify_hash(&self) -> bool {
        match self.canonical_json() {
            Ok(canonical) => hash_canonical(&self.prev_hash, &canonical) == self.hash,
            Err(_) => false,
        }
    }
}

/// Why a line could not be parsed as a valid v1 record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineProblemKind {
    /// Not a JSON object / missing or malformed documented field.
    Unparseable,
    /// `v` is present but not 1; the line is damage and not counted.
    UnknownVersion,
}

/// Parse failure with an operator-readable reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineProblem {
    pub kind: LineProblemKind,
    pub reason: String,
}

impl LineProblem {
    fn unparseable(reason: impl Into<String>) -> Self {
        Self {
            kind: LineProblemKind::Unparseable,
            reason: reason.into(),
        }
    }

    fn unknown_version(version: u64) -> Self {
        Self {
            kind: LineProblemKind::UnknownVersion,
            reason: format!("v={version}"),
        }
    }
}

/// Parse one line (no trailing newline) into a v1 record.
///
/// Unknown object fields are ignored (`§5.13`: readers ignore unknown fields);
/// only the documented fields participate in the hash input. The stored `hash`
/// is *not* verified here — the chain scanner verifies it.
pub(crate) fn parse_line(line: &str) -> std::result::Result<AuditRecord, LineProblem> {
    let value: Value =
        serde_json::from_str(line).map_err(|_| LineProblem::unparseable("invalid_json"))?;
    let object = value
        .as_object()
        .ok_or_else(|| LineProblem::unparseable("not_json_object"))?;
    match object.get("v").and_then(Value::as_u64) {
        Some(version) if version == u64::from(AUDIT_FORMAT_VERSION) => {}
        Some(version) => return Err(LineProblem::unknown_version(version)),
        None => return Err(LineProblem::unparseable("invalid_v_field")),
    }

    let ts = string_field(object, "ts")?;
    if chrono::DateTime::parse_from_rfc3339(ts).is_err() {
        return Err(LineProblem::unparseable("invalid_ts"));
    }
    let channel = string_field(object, "channel")?;
    let channel =
        AuditChannel::parse(channel).ok_or_else(|| LineProblem::unparseable("invalid_channel"))?;
    let entry = string_field(object, "entry")?;
    if validate_entry(entry).is_err() {
        return Err(LineProblem::unparseable("invalid_entry"));
    }
    let op = string_field(object, "op")?;
    let op = AuditOp::parse(op).ok_or_else(|| LineProblem::unparseable("invalid_op"))?;
    let result = string_field(object, "result")?;
    let result =
        AuditResult::parse(result).ok_or_else(|| LineProblem::unparseable("invalid_result"))?;
    let prev_hash = string_field(object, "prev_hash")?;
    if !is_hash_hex(prev_hash) {
        return Err(LineProblem::unparseable("invalid_prev_hash"));
    }
    let hash = string_field(object, "hash")?;
    if !is_hash_hex(hash) {
        return Err(LineProblem::unparseable("invalid_hash"));
    }

    Ok(AuditRecord {
        v: AUDIT_FORMAT_VERSION,
        ts: ts.to_string(),
        channel,
        entry: entry.to_string(),
        op,
        result,
        prev_hash: prev_hash.to_string(),
        hash: hash.to_string(),
    })
}

fn string_field<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> std::result::Result<&'a str, LineProblem> {
    object
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| LineProblem::unparseable(format!("missing_field:{field}")))
}

/// `entry` must be a normalized data-directory-relative path restricted to the
/// documented domains (never a title/field value; no control characters).
pub(crate) fn validate_entry(entry: &str) -> Result<()> {
    if entry.len() > MAX_ENTRY_BYTES {
        return Err(invalid_entry("entry 超过 1024 字节"));
    }
    if entry.chars().any(char::is_control) {
        return Err(invalid_entry("entry 不能包含控制字符或换行"));
    }
    let normalized = layout::normalize_relative(entry)
        .map_err(|_| invalid_entry("entry 必须是数据目录内的相对路径"))?;
    if normalized != entry {
        return Err(invalid_entry("entry 必须是规范化后的相对路径"));
    }
    if !ENTRY_PREFIXES
        .iter()
        .any(|prefix| entry.starts_with(prefix))
    {
        return Err(invalid_entry(
            "entry 必须以 notes/、secrets/ 或 shares/ 开头（只允许相对路径）",
        ));
    }
    Ok(())
}

fn invalid_entry(message: &str) -> GrainError {
    GrainError::invalid_field("entry", message)
}

fn validate_agent_label(label: &str) -> Result<()> {
    let ok = !label.is_empty()
        && label.chars().count() <= MAX_AGENT_LABEL_CHARS
        && label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(GrainError::invalid_field(
            "channel",
            format!("mcp-agent label 必须是 ≤{MAX_AGENT_LABEL_CHARS} 位的 slug（字母/数字/-/_/.）"),
        )
        .with_reason("invalid_agent_label"))
    }
}

pub(crate) fn is_hash_hex(text: &str) -> bool {
    text.len() == HASH_HEX_CHARS
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Canonical JSON: compact object with keys in alphabetical order.
///
/// Keys are inserted in alphabetical order explicitly so the output does not
/// depend on whether another crate in the dependency graph enabled
/// `serde_json/preserve_order`.
fn canonical_json(
    version: u32,
    ts: &str,
    channel: &AuditChannel,
    entry: &str,
    op: AuditOp,
    result: AuditResult,
    prev_hash: &str,
) -> Result<String> {
    let mut object = Map::new();
    object.insert("channel".to_string(), Value::String(channel.to_wire()));
    object.insert("entry".to_string(), Value::String(entry.to_string()));
    object.insert("op".to_string(), Value::String(op.as_str().to_string()));
    object.insert(
        "prev_hash".to_string(),
        Value::String(prev_hash.to_string()),
    );
    object.insert(
        "result".to_string(),
        Value::String(result.as_str().to_string()),
    );
    object.insert("ts".to_string(), Value::String(ts.to_string()));
    object.insert(
        "v".to_string(),
        Value::Number(serde_json::Number::from(version)),
    );
    serde_json::to_string(&Value::Object(object))
        .map_err(|error| GrainError::io_reason("audit_serialize", error.to_string()))
}

/// `hex(sha256(prev_hash + "\n" + canonical_json))` with lowercase hex.
fn hash_canonical(prev_hash: &str, canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(entry: &str) -> AuditEvent {
        AuditEvent::new(AuditChannel::Cli, entry, AuditOp::Read, AuditResult::Ok)
    }

    /// Stable v1 vector: changing the canonicalization or hash input breaks the
    /// on-disk contract and must be a format-version change.
    #[test]
    fn stable_format_vector() {
        let record = AuditRecord::build(
            ZERO_HASH,
            "2026-01-02T03:04:05.678Z".to_string(),
            &event("secrets/demo.md"),
        )
        .unwrap();
        assert_eq!(
            record.canonical_json().unwrap(),
            "{\"channel\":\"cli\",\"entry\":\"secrets/demo.md\",\"op\":\"read\",\"prev_hash\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"result\":\"ok\",\"ts\":\"2026-01-02T03:04:05.678Z\",\"v\":1}"
        );
        assert_eq!(
            record.hash,
            "71f4b9bc2a2dfba80cad46d37fe08ac6e0c026fcb127899663b7d42e91505d54"
        );
        assert!(record.verify_hash());
        assert_eq!(
            record.wire_line().unwrap(),
            format!(
                "{{\"channel\":\"cli\",\"entry\":\"secrets/demo.md\",\"hash\":\"{}\",\"op\":\"read\",\"prev_hash\":\"{}\",\"result\":\"ok\",\"ts\":\"2026-01-02T03:04:05.678Z\",\"v\":1}}",
                record.hash, ZERO_HASH
            )
        );
    }

    #[test]
    fn wire_line_has_exactly_the_documented_fields() {
        let record = AuditRecord::build(
            ZERO_HASH,
            "2026-01-02T03:04:05.678Z".to_string(),
            &event("notes/a.md"),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&record.wire_line().unwrap()).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "channel",
                "entry",
                "hash",
                "op",
                "prev_hash",
                "result",
                "ts",
                "v"
            ]
        );
        for forbidden in ["title", "body", "field", "token", "key", "plaintext"] {
            assert!(
                !object.contains_key(forbidden),
                "audit record must not contain {forbidden}"
            );
        }
    }

    #[test]
    fn parse_round_trips_wire_line() {
        let record = AuditRecord::build(
            ZERO_HASH,
            "2026-01-02T03:04:05.678Z".to_string(),
            &event("notes/a.md"),
        )
        .unwrap();
        let parsed = parse_line(&record.wire_line().unwrap()).unwrap();
        assert_eq!(parsed, record);
        assert!(parsed.verify_hash());
    }

    #[test]
    fn unknown_version_is_a_parse_problem() {
        let line = "{\"channel\":\"cli\",\"entry\":\"secrets/a.md\",\"hash\":\"00\",\"op\":\"read\",\"prev_hash\":\"00\",\"result\":\"ok\",\"ts\":\"2026-01-02T03:04:05.678Z\",\"v\":2}";
        let problem = parse_line(line).unwrap_err();
        assert_eq!(problem.kind, LineProblemKind::UnknownVersion);
    }

    #[test]
    fn missing_fields_are_unparseable() {
        let line = "{\"v\":1,\"channel\":\"cli\"}";
        assert_eq!(
            parse_line(line).unwrap_err().kind,
            LineProblemKind::Unparseable
        );
        assert_eq!(
            parse_line("not json").unwrap_err().kind,
            LineProblemKind::Unparseable
        );
    }

    #[test]
    fn entry_validation_rejects_unsafe_paths() {
        for entry in [
            "/abs/secrets/a.md",
            "secrets/../../etc/passwd",
            "secrets/a\nb.md",
            "secrets\\a.md",
            "notes/",
            "",
            "private/a.md",
        ] {
            assert!(
                validate_entry(entry).is_err(),
                "entry must be rejected: {entry:?}"
            );
        }
        for entry in [
            "secrets/a.md",
            "notes/grain/a.md",
            "shares/staging/abc/1/secrets/a.md",
        ] {
            validate_entry(entry).unwrap_or_else(|error| panic!("{entry}: {error}"));
        }
    }

    #[test]
    fn channel_agent_label_is_a_slug() {
        assert_eq!(
            AuditChannel::agent("codex-1").unwrap().to_wire(),
            "mcp-agent-codex-1"
        );
        assert!(AuditChannel::agent("").is_err());
        assert!(AuditChannel::agent("with space").is_err());
        assert!(AuditChannel::agent("x".repeat(65)).is_err());
        for channel in [
            AuditChannel::Cli,
            AuditChannel::Mcp,
            AuditChannel::Share,
            AuditChannel::Agent("agent_1".into()),
        ] {
            assert_eq!(AuditChannel::parse(&channel.to_wire()), Some(channel));
        }
    }

    #[test]
    fn unsupported_event_version_is_rejected() {
        let bad = AuditEvent::with_version(
            2,
            AuditChannel::Cli,
            "secrets/a.md",
            AuditOp::Read,
            AuditResult::Ok,
        );
        let error = bad.validate().unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Unsupported);
    }
}
