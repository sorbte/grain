//! Local IPC protocol: JSON-RPC 2.0, one JSON object per line, UTF-8
//! (`docs/architecture.md` §7.4). Also shared result envelopes used by the
//! CLI/IPC/HTTP surfaces so the contract stays single-sourced.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::GrainError;

/// Every IPC method registered by the P0/P1/P2 daemon. Used by the contract
/// tests and by clients to fail fast on typos.
pub const IPC_METHODS: [&str; 44] = [
    "runtime.info",
    "daemon.stop",
    "mcp.info",
    "mcp.rotateToken",
    "notes.list",
    "notes.get",
    "notes.search",
    "index.status",
    "index.rebuild",
    "doctor.check",
    "settings.get",
    "settings.set",
    "drift.list",
    "drift.show",
    "drift.restore",
    "drift.purge",
    "trash.list",
    "trash.restore",
    "trash.purge",
    "disk.usage",
    "vault.status",
    "vault.list",
    "vault.get",
    "vault.set",
    "vault.delete",
    "vault.resolve",
    "vault.create",
    "vault.unlock",
    "vault.lock",
    "vault.passwd",
    "vault.agent.create",
    "vault.agent.list",
    "vault.agent.revoke",
    "sync.status",
    "sync.init",
    "sync.config",
    "sync.pull",
    "sync.push",
    "sync.doctor",
    "sync.trust",
    "backup.export",
    "backup.import",
    "audit.tail",
    "audit.summary",
];

/// Methods with no parameters (send `{}` or omit `params`).
pub const IPC_EMPTY_PARAMS: [&str; 11] = [
    "runtime.info",
    "daemon.stop",
    "mcp.info",
    "mcp.rotateToken",
    "index.status",
    "disk.usage",
    "trash.list",
    "drift.list",
    "vault.status",
    "vault.lock",
    "vault.agent.list",
];

pub const JSONRPC_VERSION: &str = "2.0";
pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;
pub const JSONRPC_SERVER_ERROR: i64 = -32000;

/// One JSON-RPC request line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(id: Option<Value>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            method: method.into(),
            params,
        }
    }

    pub fn empty(id: Option<Value>, method: impl Into<String>) -> Self {
        Self::new(id, method, None)
    }

    pub fn params_as<T: serde::de::DeserializeOwned>(&self) -> crate::error::Result<T> {
        match &self.params {
            Some(value) if !value.is_null() => {
                serde_json::from_value(value.clone()).map_err(|error| {
                    GrainError::invalid_field("params", format!("参数格式非法: {error}"))
                })
            }
            _ => serde_json::from_value(json!({}))
                .map_err(|error| GrainError::invalid_field("params", format!("缺少参数: {error}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// One JSON-RPC response line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn success(id: Value, result: impl Serialize) -> Self {
        let result = serde_json::to_value(result).unwrap_or(Value::Null);
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }

    /// Wrap a domain error preserving the stable `E_*` payload in `error.data`.
    pub fn from_grain_error(id: Value, error: &GrainError, code: i64) -> Self {
        Self::error(
            id,
            code,
            format!("错误 [{}]: {}", error.code.as_str(), error.message),
            Some(error.to_json()),
        )
    }

    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }

    /// Convert a JSON-RPC error back into the stable Grain error.
    pub fn to_grain_error(&self) -> GrainError {
        let Some(error) = &self.error else {
            return GrainError::io_reason("ipc", "IPC 响应缺少 error");
        };
        if let Some(data) = &error.data {
            if let Ok(grain) = serde_json::from_value::<GrainError>(data.clone()) {
                return grain;
            }
        }
        // Fall back to mapping the JSON-RPC code onto a stable Grain code.
        let code = match error.code {
            JSONRPC_PARSE_ERROR | JSONRPC_INVALID_REQUEST | JSONRPC_INVALID_PARAMS => {
                crate::error::ErrorCode::Invalid
            }
            JSONRPC_METHOD_NOT_FOUND => crate::error::ErrorCode::Unsupported,
            _ => crate::error::ErrorCode::Io,
        };
        GrainError::new(code, error.message.clone())
    }
}

/// JSON-RPC code used for an unknown method (`E_UNSUPPORTED` payload).
pub fn method_not_found_response(id: Value, method: &str) -> JsonRpcResponse {
    let error = GrainError::unsupported(format!("未知 IPC 方法：{method}"));
    JsonRpcResponse::from_grain_error(id, &error, JSONRPC_METHOD_NOT_FOUND)
}

/// Params for `notes.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathParams {
    pub path: String,
}

/// Params for `index.rebuild`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebuildParams {
    #[serde(default)]
    pub accept_external: bool,
}

/// Params for `doctor.check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorParams {
    #[serde(default)]
    pub deep: bool,
    #[serde(default)]
    pub perf: bool,
    #[serde(default)]
    pub fix_acl: bool,
}

/// Params for `settings.get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Params for `settings.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSetParams {
    pub key: String,
    pub value: Value,
}

/// Pagination params for drift/trash lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

/// Params for `drift.show` / `drift.restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsParams {
    pub ts: String,
}

/// Params for `vault.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultCreateParams {
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyfile: Option<String>,
}

/// Params for `vault.unlock`: exactly one credential.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultUnlockParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyfile: Option<String>,
}

/// Params for `vault.passwd` / `vault.agent.*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultPasswdParams {
    pub new_password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultAgentCreateParams {
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultAgentRevokeParams {
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftRestoreParams {
    pub ts: String,
    pub path: String,
}

/// Params for `drift.purge` / `trash.purge`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurgeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_than_days: Option<u64>,
}

/// Params for `trash.restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashRestoreParams {
    pub id: String,
}

/// Params for `audit.tail` (`§7.4`): optional limit, default 100, max 1000,
/// results in chronological order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditTailParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Params for `audit.summary` (`§7.4`).
///
/// The CLI deliberately does not expose `--since` (`§7.1`); the IPC parameter
/// stays as a pure additive field for future use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSummaryParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// Params for `sync.init` (`§7.4`: `{remote}`).
///
/// The CLI makes `--remote` optional so an already-configured repository can be
/// re-initialized without repeating the URL; the handler decides whether the
/// missing remote is a usage error (`E_INVALID`, nothing created/modified).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncInitParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

/// Params for `backup.export` (`§7.4`): `{out,partMaxBytes?,confirm?}`.
///
/// `out` is a `.zip` path for a single package or a directory for a split
/// package. `confirm` is the IPC/CLI `--yes` flag; an existing target without it
/// is `E_CONFLICT` (`data.context.reason: target_exists`) and stays unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupExportParams {
    pub out: String,
    /// `--part-max-bytes` override (appendix A range 1 MiB–64 GiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_max_bytes: Option<u64>,
    #[serde(default)]
    pub confirm: bool,
}

/// Params for `backup.import` (`§7.4`):
/// `{from?,resume?,mode?,onConflict?,curate?,offline?,confirm?}`.
///
/// `from` (`<zip|dir>`) is resolved by the CLI against the operator's current
/// directory (the daemon's working directory is unrelated), so the daemon side
/// requires an absolute path. `offline` only exists in the CLI: a daemon request
/// with `offline:true` is `E_INVALID` (`offline_required`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupImportParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// `merge` (default) or `replace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// `ours` / `theirs` / `keep-both` (merge only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_conflict: Option<String>,
    /// Validation + pending curation scene only (phase 1).
    #[serde(default)]
    pub curate: bool,
    /// CLI-only (`--offline`); never accepted over IPC.
    #[serde(default)]
    pub offline: bool,
    /// `--yes` / replace confirmation (`§6.8` task 5.5).
    #[serde(default)]
    pub confirm: bool,
}

/// One line of the `audit.tail` result (`§7.4`/§7.7).
///
/// The public shape intentionally omits `hash`/`prev_hash`/`v`: the chain is an
/// internal integrity aid, not a tamper-proof proof (`§5.7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLine {
    pub ts: String,
    pub channel: String,
    pub entry: String,
    pub op: String,
    pub result: String,
}

impl AuditLine {
    /// Project a persisted record onto the documented public shape.
    pub fn from_record(record: &crate::audit::AuditRecord) -> Self {
        Self {
            ts: record.ts.clone(),
            channel: record.channel.to_wire(),
            entry: record.entry.clone(),
            op: record.op.as_str().to_string(),
            result: record.result.as_str().to_string(),
        }
    }
}

/// Result of `audit.tail` (`§7.4`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditTailResult {
    pub lines: Vec<AuditLine>,
}

/// Result of `audit.summary` (`§7.4`/§7.7): `{total,byChannel,byOp,lastAt}`,
/// `lastAt` is null for an empty log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSummaryResult {
    pub total: u64,
    pub by_channel: std::collections::BTreeMap<String, u64>,
    pub by_op: std::collections::BTreeMap<String, u64>,
    pub last_at: Option<String>,
}

impl From<&crate::audit::AuditSummary> for AuditSummaryResult {
    fn from(summary: &crate::audit::AuditSummary) -> Self {
        Self {
            total: summary.total,
            by_channel: summary.by_channel.clone(),
            by_op: summary.by_op.clone(),
            last_at: summary.last_at.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkResult {
    pub ok: bool,
}

impl OkResult {
    pub fn yes() -> Self {
        Self { ok: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateTokenResult {
    pub ok: bool,
    pub rotated_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ErrorCode, GrainError};

    #[test]
    fn request_round_trips_without_params() {
        let request = JsonRpcRequest::empty(Some(json!(1)), "index.status");
        let line = serde_json::to_string(&request).unwrap();
        let back: JsonRpcRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(back.method, "index.status");
        assert!(back.params.is_none());
    }

    #[test]
    fn error_payload_preserves_stable_code() {
        let error = GrainError::invalid_field("title", "title 不能为空");
        let response = JsonRpcResponse::from_grain_error(json!(7), &error, JSONRPC_INVALID_PARAMS);
        let back = response.to_grain_error();
        assert_eq!(back.code, ErrorCode::Invalid);
        assert_eq!(
            back.context().and_then(|context| context.field.as_deref()),
            Some("title")
        );
    }

    #[test]
    fn unknown_method_maps_to_unsupported() {
        let response = method_not_found_response(json!(1), "nope");
        assert_eq!(
            response.error.as_ref().unwrap().code,
            JSONRPC_METHOD_NOT_FOUND
        );
        assert_eq!(response.to_grain_error().code, ErrorCode::Unsupported);
    }

    #[test]
    fn param_deserialization_reports_invalid_field() {
        let request = JsonRpcRequest::new(Some(json!(1)), "notes.get", Some(json!({})));
        let error = request.params_as::<PathParams>().unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
    }

    #[test]
    fn backup_export_method_and_params_follow_the_contract() {
        // `§7.4`: `backup.export` is registered exactly once (`p2-backup-export`,
        // task 7.1) and is not part of the empty-params set.
        assert!(IPC_METHODS.contains(&"backup.export"));
        assert_eq!(
            IPC_METHODS
                .iter()
                .filter(|method| **method == "backup.export")
                .count(),
            1
        );
        assert!(!IPC_EMPTY_PARAMS.contains(&"backup.export"));

        // `{out}` is the only required field; `partMaxBytes`/`confirm` default.
        let params: BackupExportParams = serde_json::from_value(json!({"out": "b.zip"})).unwrap();
        assert_eq!(params.out, "b.zip");
        assert_eq!(params.part_max_bytes, None);
        assert!(!params.confirm);

        let params: BackupExportParams = serde_json::from_value(json!({
            "out": "parts",
            "partMaxBytes": 1048576,
            "confirm": true
        }))
        .unwrap();
        assert_eq!(params.out, "parts");
        assert_eq!(params.part_max_bytes, Some(1_048_576));
        assert!(params.confirm);

        // Missing `out` is `E_INVALID` at the params layer (`field=params`).
        let error = serde_json::from_value::<BackupExportParams>(json!({})).unwrap_err();
        assert!(error.to_string().contains("out"));

        // Serialization keeps the documented camelCase keys.
        let value = serde_json::to_value(BackupExportParams {
            out: "backup.zip".to_string(),
            part_max_bytes: Some(2 * 1024 * 1024),
            confirm: false,
        })
        .unwrap();
        assert_eq!(
            value,
            json!({"out": "backup.zip", "partMaxBytes": 2097152, "confirm": false})
        );
    }

    /// `§7.4`/`§6.8` (`p2-backup-restore`, task 9.1): `backup.import` is
    /// registered exactly once, its params follow `{from?,resume?,mode?,
    /// onConflict?,curate?,offline?,confirm?}`, and the result serialises to the
    /// documented `{restoreId,mode,counts,skipped?,curationPath?,awaiting,
    /// recoveredAuthority?}` shape.
    #[test]
    fn backup_import_method_params_and_result_follow_the_contract() {
        assert!(IPC_METHODS.contains(&"backup.import"));
        assert_eq!(
            IPC_METHODS
                .iter()
                .filter(|method| **method == "backup.import")
                .count(),
            1,
            "backup.import 只能登记一次"
        );
        assert!(!IPC_EMPTY_PARAMS.contains(&"backup.import"));

        // Params: optional fields default, `resume` alone is valid.
        let params = BackupImportParams::default();
        assert!(params.from.is_none() && params.resume.is_none());
        assert!(params.mode.is_none() && params.on_conflict.is_none());
        assert!(!params.curate && !params.offline && !params.confirm);
        let params: BackupImportParams = serde_json::from_value(json!({
            "from": "C:/tmp/backup.zip",
            "resume": null,
            "mode": "replace",
            "onConflict": "theirs",
            "curate": false,
            "offline": false,
            "confirm": true
        }))
        .unwrap();
        assert_eq!(params.from.as_deref(), Some("C:/tmp/backup.zip"));
        assert_eq!(params.mode.as_deref(), Some("replace"));
        assert_eq!(params.on_conflict.as_deref(), Some("theirs"));
        assert!(params.confirm);
        let resume: BackupImportParams =
            serde_json::from_value(json!({"resume": "a".repeat(32), "curate": true})).unwrap();
        assert_eq!(resume.resume.as_deref(), Some("a".repeat(32).as_str()));
        assert!(resume.curate);

        // Serialization keeps the documented camelCase keys.
        let value = serde_json::to_value(&params).unwrap();
        for key in ["from", "mode", "onConflict", "curate", "offline", "confirm"] {
            assert!(
                value.get(key).is_some(),
                "backup.import 参数序列化缺少 {key}: {value}"
            );
        }

        // Result: `{restoreId,mode,counts,skipped?,curationPath?,awaiting,recoveredAuthority?}`.
        let result = crate::backup::ImportResult {
            restore_id: "a".repeat(32),
            mode: crate::backup::ImportMode::Merge,
            counts: crate::backup::BackupCounts {
                notes: 2,
                secrets: 1,
                files: 3,
            },
            skipped: None,
            curation_path: None,
            awaiting: None,
            recovered_authority: false,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["restoreId"], json!("a".repeat(32)));
        assert_eq!(value["mode"], json!("merge"));
        assert_eq!(
            value["counts"],
            json!({"notes": 2, "secrets": 1, "files": 3})
        );
        assert_eq!(value["awaiting"], Value::Null);
        assert!(value.get("skipped").is_none(), "无跳过时省略 skipped");
        assert!(value.get("curationPath").is_none());
        assert!(
            value.get("recoveredAuthority").is_none(),
            "非离线恢复时省略 recoveredAuthority"
        );

        let curated = crate::backup::ImportResult {
            skipped: Some(1),
            curation_path: Some(".grain/backup-restore/site/curation.json".to_string()),
            awaiting: Some("curation".to_string()),
            recovered_authority: true,
            ..result
        };
        let value = serde_json::to_value(&curated).unwrap();
        assert_eq!(value["skipped"], json!(1));
        assert_eq!(value["awaiting"], json!("curation"));
        assert_eq!(
            value["curationPath"],
            json!(".grain/backup-restore/site/curation.json")
        );
        assert_eq!(value["recoveredAuthority"], json!(true));
    }

    #[test]
    fn audit_methods_and_shapes_follow_the_contract() {
        assert!(IPC_METHODS.contains(&"audit.tail"));
        assert!(IPC_METHODS.contains(&"audit.summary"));
        // Optional params: `{}`/absent parses to defaults (§7.4).
        let tail: AuditTailParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(tail.limit, None);
        let summary: AuditSummaryParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(summary.since, None);
        let summary: AuditSummaryParams =
            serde_json::from_value(json!({"since": "2026-01-01T00:00:00Z"})).unwrap();
        assert_eq!(summary.since.as_deref(), Some("2026-01-01T00:00:00Z"));

        let line = AuditLine {
            ts: "2026-01-02T03:04:05.678Z".to_string(),
            channel: "mcp-agent-codex".to_string(),
            entry: "secrets/a.md".to_string(),
            op: "read".to_string(),
            result: "ok".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&line).unwrap(),
            json!({
                "ts": "2026-01-02T03:04:05.678Z",
                "channel": "mcp-agent-codex",
                "entry": "secrets/a.md",
                "op": "read",
                "result": "ok"
            })
        );
        let summary = AuditSummaryResult {
            total: 2,
            by_channel: [("cli".to_string(), 2)].into_iter().collect(),
            by_op: [("read".to_string(), 2)].into_iter().collect(),
            last_at: None,
        };
        assert_eq!(
            serde_json::to_value(&summary).unwrap(),
            json!({"total":2,"byChannel":{"cli":2},"byOp":{"read":2},"lastAt":null})
        );
    }

    /// S-3: the registered method set must equal the `§7.4` table minus the
    /// methods explicitly documented as belonging to a later change. Catches both
    /// "implemented but undocumented" and "documented but not registered" drift.
    #[test]
    fn ipc_methods_match_architecture_table() {
        const ARCHITECTURE: &str = include_str!("../../../docs/architecture.md");
        let from = ARCHITECTURE
            .find("### 7.4 本机 IPC 协议")
            .expect("architecture.md §7.4");
        let rest = &ARCHITECTURE[from..];
        let section = match rest.find("### 7.5 错误码") {
            Some(to) => &rest[..to],
            None => rest,
        };
        let mut documented: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for line in section.lines() {
            let Some(row) = line.strip_prefix("| ") else {
                continue;
            };
            let Some((first_cell, _)) = row.split_once(" |") else {
                continue;
            };
            // First cells may list several methods (`sync.pull` / `sync.push`).
            for span in first_cell.split('`').skip(1).step_by(2) {
                let name = span.trim();
                let looks_like_method = name.contains('.')
                    && name.starts_with(|ch: char| ch.is_ascii_lowercase())
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_');
                if looks_like_method {
                    documented.insert(name.to_string());
                }
            }
        }
        assert!(
            documented.len() >= IPC_METHODS.len(),
            "§7.4 方法表解析异常（只解析到 {} 个方法）",
            documented.len()
        );
        // Documented but intentionally registered by a later change: none left
        // after `p2-backup-restore` registered `backup.import` (task 9.1).
        const DOCUMENTED_PENDING: &[&str] = &[];
        for pending in DOCUMENTED_PENDING {
            assert!(
                documented.remove(*pending),
                "§7.4 方法表缺少后续 change 的方法 {pending}（契约不应被删除）"
            );
        }
        let registered: std::collections::BTreeSet<String> = IPC_METHODS
            .iter()
            .map(|method| method.to_string())
            .collect();
        assert_eq!(
            documented, registered,
            "§7.4 方法表与 protocol.rs::IPC_METHODS 必须一致（新增/删除方法需同时改文档与登记）"
        );
    }
}
