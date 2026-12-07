//! Wire types for the sync surface (`docs/architecture.md` §7.4/§7.7).
//!
//! These shapes are the machine contract: the field-level definition lives in
//! `docs/architecture.md` §7.4 and the JSON keys here are asserted against it by
//! the contract tests (`sync::tests::status_shape_matches_architecture` and the
//! grain-server IPC tests).

use serde::{Deserialize, Serialize};

/// Fixed `sync doctor` issue codes (`docs/architecture.md` §7.7).
pub const SYNC_DOCTOR_CODES: [&str; 6] = [
    "sync.not_configured",
    "sync.remote_missing",
    "sync.git_unavailable",
    "sync.window_stuck",
    "sync.known_hosts_missing",
    "sync.eol_risk",
];

/// Window fields shown by `sync status` (never the remote URL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncWindowStatus {
    pub started_at: String,
    /// `null` when the repository has no commit yet (empty repository).
    pub pre_head: Option<String>,
    /// Total number of paths in the persisted window (the list is sampled).
    pub path_count: usize,
    /// At most 100 sampled paths (`§7.4`).
    pub paths: Vec<String>,
}

/// Repository state (`sync status.repo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncRepoStatus {
    pub configured: bool,
    pub remote: bool,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty: bool,
    pub pending_commits: u64,
}

/// Effective `sync.*` settings (`sync status.settings`, appendix A).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSettingsStatus {
    pub auto: bool,
    pub interval_minutes: u64,
    pub quiet_seconds: u64,
    pub pull_on_start: bool,
    pub op_timeout_seconds: u64,
}

impl SyncSettingsStatus {
    pub fn from_settings(settings: &crate::config::Settings) -> Self {
        Self {
            auto: settings.sync_auto(),
            interval_minutes: settings.sync_interval_minutes(),
            quiet_seconds: settings.sync_quiet_seconds(),
            pull_on_start: settings.sync_pull_on_start(),
            op_timeout_seconds: settings.sync_op_timeout_seconds(),
        }
    }

    /// The `sync.config` result shape: only the `sync.*` effective values.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// Scheduler state (`sync status.scheduler`), owned by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncSchedulerStatus {
    pub enabled: bool,
    pub running: bool,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    /// `ok|conflict|error|skipped|null` (mirrors `last.result`).
    pub last_result: Option<String>,
}

/// Pending window (`sync status.pending`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncPendingStatus {
    pub stuck: bool,
    pub window: Option<SyncWindowStatus>,
}

/// Last run result (`sync status.last`/`sync-state.json.lastRun`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLastRunStatus {
    pub at: String,
    /// `pull|push|commit|fetch` (`§7.4`); `fetch` is the periodic scheduler step.
    pub op: String,
    /// `ok|conflict|error|skipped`.
    pub result: String,
    /// `null` when there is no reason: the key is always present on the wire
    /// (`§7.4` documents `reason:null|string`, so it must not be omitted).
    #[serde(default)]
    pub reason: Option<String>,
}

/// Git availability (`sync status.git`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncGitStatus {
    pub available: bool,
    pub version: Option<String>,
}

/// `sync status` result (`docs/architecture.md` §7.4, field-level shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub backend: String,
    pub repo: SyncRepoStatus,
    pub settings: SyncSettingsStatus,
    pub scheduler: SyncSchedulerStatus,
    pub pending: SyncPendingStatus,
    pub last: Option<SyncLastRunStatus>,
    pub git: SyncGitStatus,
}

impl SyncStatus {
    pub fn disabled(settings: &crate::config::Settings) -> Self {
        Self {
            backend: "none".to_string(),
            repo: SyncRepoStatus::default(),
            settings: SyncSettingsStatus::from_settings(settings),
            scheduler: SyncSchedulerStatus::default(),
            pending: SyncPendingStatus::default(),
            last: None,
            // §6.7: `none` must not spawn git, not even to probe its version.
            git: SyncGitStatus::default(),
        }
    }
}

/// `sync.pull`/`sync.push` result payload (`{ok:true,result}` at the IPC layer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOpOutcome {
    /// `pull|push|commit|fetch` (`§7.4`; `fetch` is the periodic scheduler step).
    pub op: String,
    /// `ok|conflict|error|skipped`.
    pub result: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Conflicting paths for `E_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Number of paths whose authority/index rows this operation reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths_affected: Option<usize>,
}

impl SyncOpOutcome {
    pub fn ok(op: &str) -> Self {
        Self {
            op: op.to_string(),
            result: "ok".to_string(),
            at: crate::layout::now_rfc3339(),
            reason: None,
            paths: None,
            paths_affected: None,
        }
    }
}

/// `sync.init` result (`{ok:true,backend:"git"}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncInitResult {
    pub ok: bool,
    pub backend: String,
}

/// `sync.config` params: any subset of the `sync.*` settings (camelCase keys).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConfigParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_on_start: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_timeout_seconds: Option<i64>,
}

impl SyncConfigParams {
    pub fn is_empty(&self) -> bool {
        self.backend.is_none()
            && self.auto.is_none()
            && self.interval_minutes.is_none()
            && self.quiet_seconds.is_none()
            && self.pull_on_start.is_none()
            && self.op_timeout_seconds.is_none()
    }

    /// Settings keys + JSON values of the provided subset, in appendix-A order.
    pub fn entries(&self) -> Vec<(&'static str, serde_json::Value)> {
        let mut entries = Vec::new();
        if let Some(value) = &self.backend {
            entries.push(("sync.backend", serde_json::json!(value)));
        }
        if let Some(value) = self.auto {
            entries.push(("sync.auto", serde_json::json!(value)));
        }
        if let Some(value) = self.interval_minutes {
            entries.push(("sync.intervalMinutes", serde_json::json!(value)));
        }
        if let Some(value) = self.quiet_seconds {
            entries.push(("sync.quietSeconds", serde_json::json!(value)));
        }
        if let Some(value) = self.pull_on_start {
            entries.push(("sync.pullOnStart", serde_json::json!(value)));
        }
        if let Some(value) = self.op_timeout_seconds {
            entries.push(("sync.opTimeoutSeconds", serde_json::json!(value)));
        }
        entries
    }
}

/// `sync.trust` params (`§7.4`: `{host,force?,confirm?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTrustParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default)]
    pub force: bool,
    /// `--yes`: required to write `.grain/known_hosts` (`§6.7`).
    #[serde(default)]
    pub confirm: bool,
}

/// `sync.trust` result (`{host,fingerprint,written}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTrustResult {
    pub host: String,
    pub fingerprint: String,
    pub written: bool,
}

/// One `sync doctor` finding; the wire code is one of [`SYNC_DOCTOR_CODES`].
pub type SyncDoctorReportIssue = crate::types::DoctorIssue;

/// Summary of a window convergence pass (internal, not a wire type).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowConvergence {
    pub existing: usize,
    pub removed: usize,
    pub index_ok: bool,
    pub vault_reloaded: bool,
}
