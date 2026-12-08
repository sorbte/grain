//! Stable JSON shapes shared by CLI `--json`, IPC results and MCP
//! `structuredContent` (`docs/architecture.md` §7.2/§7.7).
//!
//! All structs serialize with `camelCase` field names because that is the
//! documented wire contract. Internal Rust code uses snake_case.

use serde::{Deserialize, Serialize};

use crate::constants::{
    LIST_LIMIT_DEFAULT, LIST_LIMIT_MAX, SEARCH_LIMIT_DEFAULT, SEARCH_LIMIT_MAX,
};

/// Domain of a stored entry. P0 only writes notes; secrets exist in the schema
/// so trash/drift records stay forward-compatible with P1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Domain {
    Notes,
    Secrets,
}

impl Domain {
    pub const fn as_str(self) -> &'static str {
        match self {
            Domain::Notes => "notes",
            Domain::Secrets => "secrets",
        }
    }
}

/// Note metadata as returned by `notes list` / `kb_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteMeta {
    pub path: String,
    pub title: String,
    pub project: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub note_type: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub created: String,
    pub updated: String,
}

/// A whole note: metadata plus body (`kb_get` / `notes get`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub path: String,
    pub title: String,
    pub project: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub note_type: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub created: String,
    pub updated: String,
    pub body: String,
}

impl Note {
    pub fn meta(&self) -> NoteMeta {
        NoteMeta {
            path: self.path.clone(),
            title: self.title.clone(),
            project: self.project.clone(),
            note_type: self.note_type.clone(),
            tags: self.tags.clone(),
            keywords: self.keywords.clone(),
            created: self.created.clone(),
            updated: self.updated.clone(),
        }
    }
}

/// Input for `kb_store`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreInput {
    pub title: String,
    pub project: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub note_type: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
}

/// Input for `kb_update`. Field absent = unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInput {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub note_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

impl UpdateInput {
    pub fn has_changes(&self) -> bool {
        self.title.is_some()
            || self.note_type.is_some()
            || self.tags.is_some()
            || self.keywords.is_some()
            || self.body.is_some()
    }
}

/// Input for `kb_rename`. At least one of `title`/`project` must be present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameInput {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl RenameInput {
    pub fn has_changes(&self) -> bool {
        self.title.is_some() || self.project.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreAction {
    Created,
    Updated,
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreOutcome {
    pub path: String,
    pub action: StoreAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_stale: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteOutcome {
    pub path: String,
    pub action: String,
    pub trash_id: String,
}

/// Query for `notes list` / `kb_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

impl ListQuery {
    /// Normalized `(limit, offset)` within contract bounds.
    pub fn page(&self) -> (usize, usize) {
        (
            self.limit
                .unwrap_or(LIST_LIMIT_DEFAULT)
                .clamp(1, LIST_LIMIT_MAX),
            self.offset.unwrap_or(0),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResult {
    pub notes: Vec<NoteMeta>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub index_stale: bool,
}

/// Query for `notes search` / `kb_search`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl SearchQuery {
    pub fn page_limit(&self) -> usize {
        self.limit
            .unwrap_or(SEARCH_LIMIT_DEFAULT)
            .clamp(1, SEARCH_LIMIT_MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub path: String,
    pub title: String,
    pub project: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub snippet: String,
    pub score: Option<f32>,
}

/// How the literal substring fallback behaved (`§6.4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubstringScan {
    Skipped,
    Scanned,
    Truncated,
}

impl SubstringScan {
    pub const fn as_str(self) -> &'static str {
        match self {
            SubstringScan::Skipped => "skipped",
            SubstringScan::Scanned => "scanned",
            SubstringScan::Truncated => "truncated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub index_stale: bool,
    pub substring_scan: SubstringScan,
    pub total_hits: usize,
}

/// Index health state, matching `health.json.state` (`§5.13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexHealthState {
    Ok,
    Pending,
    Degraded,
    Corrupt,
}

impl IndexHealthState {
    pub const fn as_str(self) -> &'static str {
        match self {
            IndexHealthState::Ok => "ok",
            IndexHealthState::Pending => "pending",
            IndexHealthState::Degraded => "degraded",
            IndexHealthState::Corrupt => "corrupt",
        }
    }

    pub const fn is_ready(self) -> bool {
        matches!(self, IndexHealthState::Ok)
    }
}

/// Repair action surfaced by `index status` / `kb_status` / `doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedAction {
    None,
    IndexRebuild,
    RestoreDrift,
    AcceptExternal,
    Doctor,
}

impl SuggestedAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            SuggestedAction::None => "none",
            SuggestedAction::IndexRebuild => "index_rebuild",
            SuggestedAction::RestoreDrift => "restore_drift",
            SuggestedAction::AcceptExternal => "accept_external",
            SuggestedAction::Doctor => "doctor",
        }
    }
}

/// `index status` / `kb_status` shape (`§7.7`, identical across surfaces).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub initialized: bool,
    pub schema_version: u32,
    pub row_count: usize,
    pub secret_count: usize,
    pub index_ready: bool,
    pub state: IndexHealthState,
    pub pending_count: usize,
    pub unindexed_count: usize,
    pub drift_count: usize,
    pub trash_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rebuild_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rebuild_result: Option<String>,
    pub suggested_action: SuggestedAction,
    pub segments: usize,
}

/// Rebuild outcome (`§7.4` `index.rebuild`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebuildResult {
    pub rows: usize,
    pub secrets: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub accepted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashItem {
    pub id: String,
    pub path: String,
    pub domain: Domain,
    pub size: u64,
    pub deleted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashList {
    pub items: Vec<TrashItem>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriftEvidence {
    pub ts: String,
    pub count: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriftPath {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriftList {
    pub items: Vec<DriftEvidence>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriftShow {
    pub ts: String,
    pub items: Vec<DriftPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurgeResult {
    pub removed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorIssue {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    pub issues: Vec<DoctorIssue>,
    pub checked_at: String,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskUsage {
    pub data_dir: String,
    pub notes: u64,
    pub secrets: u64,
    pub authority: u64,
    pub objects: u64,
    pub index: u64,
    pub audit: u64,
    pub drift: u64,
    pub trash: u64,
    pub shares: u64,
    pub backup: u64,
    pub free_bytes: u64,
    /// Additive `p2-disk-quota` object (`docs/architecture.md` §7.7); the
    /// existing 12 fields above keep their names/types/values unchanged.
    /// `#[serde(default)]` keeps a new CLI able to read an older daemon
    /// response that predates the field.
    #[serde(default)]
    pub quota: crate::storage::quota::QuotaReport,
}

/// Daemon lifecycle state exposed by `/health.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    Starting,
    Ready,
    Degraded,
    Stopping,
}

impl HealthState {
    pub const fn as_str(self) -> &'static str {
        match self {
            HealthState::Starting => "starting",
            HealthState::Ready => "ready",
            HealthState::Degraded => "degraded",
            HealthState::Stopping => "stopping",
        }
    }
}

/// Unauthenticated `GET /health` body (`§7.3`). Never carries paths/tokens/pid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub version: String,
    pub protocol_version: String,
    pub ready: bool,
    pub index_ready: bool,
    pub state: HealthState,
    pub host: String,
}

/// `daemon.json` runtime record (`§5.11`/§7.4). Best-effort cache, not a lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub host: String,
    pub port: u16,
    pub protocol_version: String,
    pub state: HealthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

/// `mcp info` / `mcp.info` result. Never contains the token value (§7.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInfo {
    pub url: String,
    pub token_path: String,
    pub pid: u32,
    pub host: String,
    pub protocol_version: String,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    pub version: String,
    pub protocol_version: String,
}

/// Startup / recovery convergence report (internal; surfaced via doctor/health).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryReport {
    pub intents_seen: usize,
    pub intents_converged: usize,
    pub intents_failed: usize,
    pub index_repaired: usize,
    pub objects_checked: usize,
    /// Authority/index rows reconciled by the step-3 sync window convergence
    /// (`§6.13.1`); `0` when no window was pending or it had not taken effect.
    #[serde(default)]
    pub sync_window_converged: usize,
    /// Backup restore sites seen by step 4 (`§6.13`, `p2-backup-restore`).
    #[serde(default)]
    pub backup_sites_seen: usize,
    /// Restore sites cleaned up, rolled back or rolled forward.
    #[serde(default)]
    pub backup_sites_converged: usize,
    /// Restore sites kept for manual action (unknown phase, ambiguous rollback).
    #[serde(default)]
    pub backup_sites_kept: usize,
    pub degraded: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// `settings.json` document (`§5.13`): only explicitly set keys are stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDocument {
    pub v: u32,
    #[serde(default)]
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_json_uses_camel_case_contract_fields() {
        let note = Note {
            path: "notes/grain/demo.md".into(),
            title: "Demo".into(),
            project: "grain".into(),
            note_type: Some("experience".into()),
            tags: vec!["rust".into()],
            keywords: vec!["demo".into()],
            created: "2026-12-05".into(),
            updated: "2026-12-05".into(),
            body: "正文".into(),
        };
        let json = serde_json::to_value(&note).unwrap();
        assert_eq!(json["path"], "notes/grain/demo.md");
        assert_eq!(json["type"], "experience");
        assert_eq!(json["body"], "正文");
        assert!(json.get("noteType").is_none());
    }

    #[test]
    fn list_and_search_limits_are_clamped() {
        let list = ListQuery {
            limit: Some(5000),
            offset: Some(3),
            ..Default::default()
        };
        assert_eq!(list.page(), (1000, 3));
        let search = SearchQuery {
            limit: Some(500),
            ..Default::default()
        };
        assert_eq!(search.page_limit(), 100);
    }

    #[test]
    fn status_json_is_camel_case() {
        let status = IndexStatus {
            initialized: true,
            schema_version: 1,
            row_count: 2,
            secret_count: 0,
            index_ready: true,
            state: IndexHealthState::Ok,
            pending_count: 0,
            unindexed_count: 0,
            drift_count: 0,
            trash_count: 0,
            last_rebuild_at: None,
            last_rebuild_result: Some("ok".into()),
            suggested_action: SuggestedAction::None,
            segments: 1,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["indexReady"], true);
        assert_eq!(json["rowCount"], 2);
        assert_eq!(json["suggestedAction"], "none");
        assert_eq!(json["state"], "ok");
    }

    #[test]
    fn store_outcome_omits_absent_index_stale() {
        let outcome = StoreOutcome {
            path: "notes/grain/a.md".into(),
            action: StoreAction::Created,
            index_stale: None,
        };
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["action"], "created");
        assert!(json.get("indexStale").is_none());
    }

    /// Old daemon responses predate the additive `quota` object: a newer CLI
    /// must still deserialize them (`#[serde(default)]` on `DiskUsage.quota`).
    #[test]
    fn disk_usage_old_json_without_quota_deserializes_to_default() {
        let old = serde_json::json!({
            "dataDir": "<path>",
            "notes": 1,
            "secrets": 2,
            "authority": 3,
            "objects": 4,
            "index": 5,
            "audit": 6,
            "drift": 7,
            "trash": 8,
            "shares": 9,
            "backup": 10,
            "freeBytes": 11
        });
        let usage: DiskUsage =
            serde_json::from_value(old).expect("旧 daemon 响应缺少 quota 时仍须可反序列化");
        assert_eq!(usage.notes, 1);
        assert_eq!(usage.free_bytes, 11);
        assert_eq!(usage.quota, crate::storage::quota::QuotaReport::default());
        assert!(!usage.quota.is_over());
    }
}
