//! Shared error model for every Grain surface (CLI, IPC, MCP).
//!
//! The stable contract is defined in `docs/architecture.md` §7.5/§7.6:
//! eight `E_*` codes, four CLI exit codes, and an error object shaped as
//! `{code, message, data?}` where `data.context` only carries
//! `path|field|pid|reason` and `data.items` carries optional details.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable Grain error codes (`docs/architecture.md` §7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    #[serde(rename = "E_INVALID")]
    Invalid,
    #[serde(rename = "E_NOT_FOUND")]
    NotFound,
    #[serde(rename = "E_CONFLICT")]
    Conflict,
    #[serde(rename = "E_AUTH")]
    Auth,
    #[serde(rename = "E_BUSY")]
    Busy,
    #[serde(rename = "E_IO")]
    Io,
    #[serde(rename = "E_UNSUPPORTED")]
    Unsupported,
    #[serde(rename = "E_LOCKED")]
    Locked,
}

impl ErrorCode {
    /// Every code, in table order. Used by contract tests and help text.
    pub const ALL: [ErrorCode; 8] = [
        ErrorCode::Invalid,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::Auth,
        ErrorCode::Busy,
        ErrorCode::Io,
        ErrorCode::Unsupported,
        ErrorCode::Locked,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Invalid => "E_INVALID",
            ErrorCode::NotFound => "E_NOT_FOUND",
            ErrorCode::Conflict => "E_CONFLICT",
            ErrorCode::Auth => "E_AUTH",
            ErrorCode::Busy => "E_BUSY",
            ErrorCode::Io => "E_IO",
            ErrorCode::Unsupported => "E_UNSUPPORTED",
            ErrorCode::Locked => "E_LOCKED",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.as_str() == value)
    }

    /// Default CLI exit code, ignoring the `notes search` zero-hit special case.
    pub const fn exit_code(self) -> i32 {
        match self {
            ErrorCode::Invalid => 2,
            _ => 3,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `data.context` is restricted to these keys by the contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ErrorContext {
    pub fn is_empty(&self) -> bool {
        self.path.is_none() && self.field.is_none() && self.pid.is_none() && self.reason.is_none()
    }
}

/// One element of `data.items` (rebuild conflicts, batch failures, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

impl ErrorItem {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            path: None,
            field: None,
            reason: reason.into(),
            count: None,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ErrorContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<ErrorItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// The serialized error object: `{code, message, data?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrainError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<ErrorData>,
}

impl GrainError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, message)
    }

    pub fn invalid_field(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::invalid(message).with_context(ErrorContext {
            field: Some(field.into()),
            ..Default::default()
        })
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Auth, message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Busy, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Io, message)
    }

    pub fn io_reason(reason: impl Into<String>, message: impl Into<String>) -> Self {
        Self::io(message).with_context(ErrorContext {
            reason: Some(reason.into()),
            ..Default::default()
        })
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unsupported, message)
    }

    pub fn locked(pid: Option<u32>, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Locked, message).with_context(ErrorContext {
            pid,
            ..Default::default()
        })
    }

    pub fn with_context(mut self, context: ErrorContext) -> Self {
        let data = self.data.get_or_insert_with(ErrorData::default);
        data.context = Some(context);
        self
    }

    pub fn with_reason(self, reason: impl Into<String>) -> Self {
        self.with_context(ErrorContext {
            reason: Some(reason.into()),
            ..Default::default()
        })
    }

    pub fn with_items(mut self, items: Vec<ErrorItem>) -> Self {
        let data = self.data.get_or_insert_with(ErrorData::default);
        data.count = Some(items.len() as u64);
        data.items = Some(items);
        self
    }

    pub fn context(&self) -> Option<&ErrorContext> {
        self.data.as_ref().and_then(|data| data.context.as_ref())
    }

    pub fn reason(&self) -> Option<&str> {
        self.context().and_then(|context| context.reason.as_deref())
    }

    /// CLI exit code, including the `notes search` zero-hit special case
    /// (`E_NOT_FOUND` on the search path exits 1, elsewhere 3).
    pub fn exit_code_for(&self, search_zero_hit: bool) -> i32 {
        if self.code == ErrorCode::NotFound && search_zero_hit {
            1
        } else {
            self.code.exit_code()
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code_for(false)
    }

    /// Serialize to the stable `{code, message, data?}` JSON shape.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            serde_json::json!({
                "code": self.code.as_str(),
                "message": self.message,
            })
        })
    }
}

impl fmt::Display for GrainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "错误 [{}]: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for GrainError {}

impl From<std::io::Error> for GrainError {
    fn from(value: std::io::Error) -> Self {
        GrainError::io_reason("io", value.to_string())
    }
}

impl From<serde_json::Error> for GrainError {
    fn from(value: serde_json::Error) -> Self {
        GrainError::invalid(format!("JSON 解析失败: {value}"))
    }
}

impl From<rusqlite::Error> for GrainError {
    fn from(value: rusqlite::Error) -> Self {
        GrainError::io_reason("sqlite", value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, GrainError>;

/// Zero-hit reasons for `E_NOT_FOUND` on search (`docs/architecture.md` §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchReason {
    NoResults,
    IndexStale,
    FallbackSkipped,
    FallbackTruncated,
}

impl SearchReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            SearchReason::NoResults => "no_results",
            SearchReason::IndexStale => "index_stale",
            SearchReason::FallbackSkipped => "fallback_skipped",
            SearchReason::FallbackTruncated => "fallback_truncated",
        }
    }

    /// Fixed wording contract (§6.4): only `no_results` may claim absence.
    pub const fn message(self) -> &'static str {
        match self {
            SearchReason::NoResults => "知识库没有相关内容",
            SearchReason::IndexStale => "索引可能不完整，暂时无法确认是否没有相关内容",
            SearchReason::FallbackSkipped => "主索引无匹配；字面兜底未执行，可能漏检",
            SearchReason::FallbackTruncated => "主索引无匹配；字面兜底被截断，可能漏检",
        }
    }

    pub fn all() -> [SearchReason; 4] {
        [
            SearchReason::NoResults,
            SearchReason::IndexStale,
            SearchReason::FallbackSkipped,
            SearchReason::FallbackTruncated,
        ]
    }
}

/// Build the honest zero-hit error for search.
pub fn search_zero_hit(reason: SearchReason) -> GrainError {
    GrainError::not_found(reason.message()).with_reason(reason.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable_and_round_trip() {
        for code in ErrorCode::ALL {
            let text = code.as_str();
            assert!(text.starts_with("E_"));
            assert_eq!(ErrorCode::parse(text), Some(code));
            let json = serde_json::to_value(code).unwrap();
            assert_eq!(json, serde_json::json!(text));
            let back: ErrorCode = serde_json::from_value(json).unwrap();
            assert_eq!(back, code);
        }
    }

    #[test]
    fn error_code_exit_codes_match_contract() {
        assert_eq!(ErrorCode::Invalid.exit_code(), 2);
        for code in [
            ErrorCode::NotFound,
            ErrorCode::Conflict,
            ErrorCode::Auth,
            ErrorCode::Busy,
            ErrorCode::Io,
            ErrorCode::Unsupported,
            ErrorCode::Locked,
        ] {
            assert_eq!(code.exit_code(), 3, "{code}");
        }
        let zero_hit = search_zero_hit(SearchReason::NoResults);
        assert_eq!(zero_hit.code, ErrorCode::NotFound);
        assert_eq!(zero_hit.exit_code_for(true), 1);
        assert_eq!(zero_hit.exit_code_for(false), 3);
    }

    #[test]
    fn error_json_shape_is_stable() {
        let err = GrainError::invalid_field("title", "title 不能为空");
        let json = err.to_json();
        assert_eq!(json["code"], "E_INVALID");
        assert_eq!(json["message"], "title 不能为空");
        assert_eq!(json["data"]["context"]["field"], "title");
        assert!(json["data"]["context"].get("reason").is_none());
    }

    #[test]
    fn search_reason_messages_are_honest() {
        assert!(SearchReason::NoResults.message().contains("知识库没有"));
        for reason in [
            SearchReason::IndexStale,
            SearchReason::FallbackSkipped,
            SearchReason::FallbackTruncated,
        ] {
            assert!(!reason.message().contains("知识库没有"), "{reason:?}");
            assert!(reason.message().contains("不完整") || reason.message().contains("漏检"));
        }
        let err = search_zero_hit(SearchReason::IndexStale);
        assert_eq!(err.reason(), Some("index_stale"));
    }

    #[test]
    fn locked_error_carries_pid_context() {
        let err = GrainError::locked(Some(4242), "该数据目录已有 Grain 在运行");
        assert_eq!(err.context().and_then(|context| context.pid), Some(4242));
        assert_eq!(err.exit_code(), 3);
    }
}
