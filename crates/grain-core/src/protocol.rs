//! Local IPC protocol: JSON-RPC 2.0, one JSON object per line, UTF-8
//! (`docs/architecture.md` §7.4). Also shared result envelopes used by the
//! CLI/IPC/HTTP surfaces so the contract stays single-sourced.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::GrainError;

/// Every IPC method registered by the P0 daemon. Used by the contract tests
/// and by clients to fail fast on typos.
pub const IPC_METHODS: [&str; 38] = [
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
    "audit.tail",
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
}
