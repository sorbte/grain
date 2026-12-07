//! Optional git sync backend (`docs/architecture.md` §6.7/§6.13.1, §7.4/§7.7).
//!
//! Design D1: this module owns the *state and algorithms* — settings accessors,
//! `sync-state.json` persistence, the git subprocess wrapper, the pull window and
//! the operations; the daemon only schedules them (`grain-server::sync_scheduler`)
//! and the CLI/IPC surfaces only translate arguments/results.
//!
//! Invariants:
//! - `sync.backend=none` never starts a git subprocess (§6.7);
//! - every git invocation carries the fixed identity/EOL/non-interactive
//!   environment and is bounded by `sync.opTimeoutSeconds` (§6.7);
//! - the persisted `syncWindow` is the only authority for "a pull is in flight /
//!   has not converged yet" (§6.13.1) and the watcher must not classify those
//!   paths as external drift (§6.3);
//! - pull convergence rewrites authority/index/`notes_scan` from the workspace
//!   bytes (`written_by=sync`) and never restores a pulled deletion (§6.13.1).

pub mod git;
pub mod ops;
pub mod reasons;
pub mod ssh;
pub mod state;
#[cfg(test)]
mod tests;
pub mod types;
pub mod window;

use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use crate::config::Settings;
use crate::engine::Engine;
use crate::error::{GrainError, Result};
use crate::layout::DataDir;

pub use state::{SyncLastRun, SyncState, SyncWindow};
pub use types::{
    SyncConfigParams, SyncGitStatus, SyncInitResult, SyncLastRunStatus, SyncOpOutcome,
    SyncPendingStatus, SyncRepoStatus, SyncSchedulerStatus, SyncSettingsStatus, SyncStatus,
    SyncTrustParams, SyncTrustResult, SyncWindowStatus, WindowConvergence, SYNC_DOCTOR_CODES,
};

/// Fixed commit message for a quiet local commit (§6.7).
pub const QUIET_COMMIT_MESSAGE: &str = "sync: local changes";

/// The only tracked pathspecs; `.grain/` is ignored by `.gitignore` and never
/// added (§5.1/§6.7).
pub const TRACKED_SPECS: [&str; 4] = [".gitignore", ".gitattributes", "notes", "secrets"];

/// Deterministic initial branch for a repository created by `sync init` (§6.7):
/// two machines configured by `sync init` must agree on the branch or `pull`
/// finds no remote branch. Existing repositories keep their branch.
pub const DEFAULT_BRANCH: &str = "main";

/// `sync status` / persisted window sample cap (§7.4: at most 100). The sample is
/// for status/diagnostics only; the convergence set is recomputed from
/// `preHead..HEAD` via the streamed path-list channel (§6.7).
pub const STATUS_PATH_SAMPLE: usize = 100;

/// Persisted window sample bound (same documented limit as `sync status`).
pub const WINDOW_PATH_SAMPLE: usize = STATUS_PATH_SAMPLE;

/// How many issue codes are listed in a `sync doctor` summary.
const DOCTOR_SUMMARY_MAX: usize = 8;

/// Debug-build-only external-tool override used by tests (`{"program": "...",
/// "args": ["..."]}`). Release builds ignore it so production never runs a
/// script in place of git/ssh-keyscan.
#[cfg(debug_assertions)]
pub(crate) fn test_program_hook(name: &str) -> Option<(PathBuf, Vec<String>)> {
    let raw = std::env::var(name).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    match value {
        serde_json::Value::String(program) => Some((PathBuf::from(program), Vec::new())),
        serde_json::Value::Object(_) => {
            let program = value.get("program")?.as_str()?.to_string();
            let args = value
                .get("args")
                .and_then(|args| args.as_array())
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| arg.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Some((PathBuf::from(program), args))
        }
        _ => None,
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn test_program_hook(_name: &str) -> Option<(PathBuf, Vec<String>)> {
    None
}

/// In-memory sync view exposed by `sync status` (§7.4).
///
/// The persisted mirror lives in `sync-state.json`; the in-memory copy also
/// carries the scheduler view (owned by the daemon scheduler) and the `stuck`
/// marker (§6.13.1: git unavailable keeps the window and freezes writes).
#[derive(Debug, Default)]
pub struct SyncRuntime {
    inner: Mutex<SyncRuntimeInner>,
    /// Serializes `sync-state.json` writes (single writer thread in the daemon,
    /// but recovery/tests may save concurrently with a status read).
    state_lock: Mutex<()>,
}

#[derive(Debug, Default)]
struct SyncRuntimeInner {
    window: Option<SyncWindow>,
    stuck: bool,
    last: Option<SyncLastRun>,
    scheduler: SchedulerView,
}

/// Daemon-owned scheduler observability (`sync status.scheduler`, §7.4).
#[derive(Debug, Clone, Default)]
struct SchedulerView {
    running: bool,
    next_run_at: Option<String>,
    last_run_at: Option<String>,
    last_result: Option<String>,
}

impl SyncRuntime {
    pub(crate) fn new(state: &SyncState) -> Self {
        Self {
            inner: Mutex::new(SyncRuntimeInner {
                // A window surviving on disk means the previous process did not
                // converge it; treat it as stuck until recovery proves otherwise
                // (§6.7: writes are frozen while an unconverged window exists).
                stuck: state.sync_window.is_some(),
                window: state.sync_window.clone(),
                last: state.last_run.clone(),
                scheduler: SchedulerView::default(),
            }),
            state_lock: Mutex::new(()),
        }
    }

    pub(crate) fn window(&self) -> Option<SyncWindow> {
        self.inner.lock().window.clone()
    }

    pub(crate) fn has_window(&self) -> bool {
        self.inner.lock().window.is_some()
    }

    pub(crate) fn stuck(&self) -> bool {
        self.inner.lock().stuck
    }

    pub(crate) fn set_window(&self, window: Option<SyncWindow>) {
        self.inner.lock().window = window;
    }

    pub(crate) fn mark_stuck(&self, stuck: bool) {
        self.inner.lock().stuck = stuck;
    }

    pub(crate) fn last(&self) -> Option<SyncLastRun> {
        self.inner.lock().last.clone()
    }

    pub(crate) fn set_last(&self, last: Option<SyncLastRun>) {
        self.inner.lock().last = last;
    }

    pub(crate) fn scheduler(&self) -> types::SyncSchedulerStatus {
        let inner = self.inner.lock();
        types::SyncSchedulerStatus {
            enabled: inner.scheduler.last_result.is_some() || inner.scheduler.next_run_at.is_some(),
            running: inner.scheduler.running,
            next_run_at: inner.scheduler.next_run_at.clone(),
            last_run_at: inner.scheduler.last_run_at.clone(),
            last_result: inner.scheduler.last_result.clone(),
        }
    }

    /// Daemon-owned scheduler view: set while a sync operation is running.
    pub fn set_scheduler_running(&self, running: bool) {
        self.inner.lock().scheduler.running = running;
    }

    pub fn set_scheduler_next_run(&self, next_run_at: Option<String>) {
        self.inner.lock().scheduler.next_run_at = next_run_at;
    }

    /// Daemon-owned scheduler view: last scheduled run (also exposed as
    /// `sync status.scheduler`, §7.4).
    pub fn set_scheduler_last_run(&self, at: Option<String>, result: Option<String>) {
        let mut inner = self.inner.lock();
        inner.scheduler.last_run_at = at;
        inner.scheduler.last_result = result;
    }

    /// Mirror of the in-memory state merged onto the persisted record and written
    /// atomically (`§5.11`). `lastCommit`/`lastPullAt`/`lastPushAt` are preserved.
    pub(crate) fn save_with(
        &self,
        data_dir: &DataDir,
        backend: &str,
        mutate: impl FnOnce(&mut SyncState),
    ) -> Result<()> {
        let _guard = self.state_lock.lock();
        let (window, last) = {
            let inner = self.inner.lock();
            (inner.window.clone(), inner.last.clone())
        };
        let mut state = state::load(&data_dir.sync_state_path()).state;
        state.v = state::SYNC_STATE_VERSION;
        state.backend = backend.to_string();
        state.updated_at = crate::layout::now_rfc3339();
        state.last_run = last;
        state.sync_window = window;
        mutate(&mut state);
        state.save(&data_dir.sync_state_path())
    }

    /// Persist the current mirror without extra mutations.
    pub(crate) fn save(&self, data_dir: &DataDir, backend: &str) -> Result<()> {
        self.save_with(data_dir, backend, |_| {})
    }
}

// ---------------------------------------------------------------------------
// Settings snapshots
// ---------------------------------------------------------------------------

/// Effective settings, preferring the persisted file (so `sync config` takes
/// effect immediately without a daemon restart, §7.1).
pub(crate) fn current_settings(engine: &Engine) -> Settings {
    let path = engine.data_dir().settings_path();
    if path.is_file() {
        Settings::load(&path).unwrap_or_else(|_| engine.settings().clone())
    } else {
        engine.settings().clone()
    }
}

pub(crate) fn backend(settings: &Settings) -> String {
    settings.sync_backend()
}

pub(crate) fn backend_is_git(settings: &Settings) -> bool {
    settings.sync_backend() == "git"
}

// ---------------------------------------------------------------------------
// Managed paths
// ---------------------------------------------------------------------------

/// True for a path that the authority tracks from the workspace: `notes/**/*.md`
/// and top-level `secrets/*.md` (`§5.4` 收录范围; `secrets/.vault/**` is handled
/// separately).
pub(crate) fn is_managed_path(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    if normalized.is_empty() || normalized.contains('\0') {
        return false;
    }
    if normalized
        .split('/')
        .any(|part| part == ".git" || part == ".grain")
    {
        return false;
    }
    let name = normalized.rsplit('/').next().unwrap_or_default();
    if name.is_empty() || name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".md") {
        return false;
    }
    if normalized.starts_with("notes/") {
        return true;
    }
    if let Some(rest) = normalized.strip_prefix("secrets/") {
        return !rest.is_empty() && !rest.contains('/');
    }
    false
}

/// True for the vault metadata area (`secrets/.vault/**`): not an authority
/// object (§6.7/D4) but a pull change must invalidate the vault session.
pub(crate) fn is_vault_path(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    normalized.starts_with("secrets/.vault/")
}

/// Tracked pathspecs that currently exist on disk (safe for `git add`).
pub(crate) fn pathspecs(data_dir: &DataDir) -> Vec<String> {
    let mut specs = Vec::new();
    for spec in TRACKED_SPECS {
        let path = data_dir.root().join(spec);
        if spec == ".gitignore" || spec == ".gitattributes" {
            if path.is_file() {
                specs.push(spec.to_string());
            }
        } else if path.is_dir() {
            specs.push(spec.to_string());
        }
    }
    specs
}

// ---------------------------------------------------------------------------
// Remote parsing
// ---------------------------------------------------------------------------

/// Remote host of an SSH git URL, or `None` for non-SSH remotes.
///
/// Accepts `ssh://[user@]host[:port]/path` and the scp-like `[user@]host:path`
/// form. Returns `(host, port)` with the port only for an explicit `ssh://`
/// port; the `[host]:port` known_hosts spelling is built by [`known_hosts_host`].
pub(crate) fn ssh_remote_host(url: &str) -> Option<(String, Option<u16>)> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("ssh://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) => match port.parse::<u16>() {
                Ok(port) => (host.to_string(), Some(port)),
                Err(_) => (host_port.to_string(), None),
            },
            None => (host_port.to_string(), None),
        };
        if host.is_empty() {
            return None;
        }
        return Some((host, port));
    }
    // scp-like `user@host:path` — a colon before the first slash and no `://`.
    if url.contains("://") {
        return None;
    }
    let (authority, _) = url.split_once(':')?;
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host.contains('/') {
        return None;
    }
    Some((host.to_string(), None))
}

/// `known_hosts` host key: `host` for the default port, `[host]:port` otherwise
/// (`ssh_config(5)`).
pub(crate) fn known_hosts_host(host: &str, port: Option<u16>) -> String {
    match port {
        Some(port) if port != 22 => format!("[{host}]:{port}"),
        _ => host.to_string(),
    }
}

/// True when `remote` is an SSH remote (needs a `known_hosts` entry).
pub(crate) fn remote_is_ssh(remote: &str) -> bool {
    ssh_remote_host(remote).is_some()
}

/// True when the backend is `git` (used by the daemon to decide whether to start
/// the scheduler at all).
pub fn backend_enabled(settings: &Settings) -> bool {
    backend_is_git(settings)
}

// ---------------------------------------------------------------------------
// Errors and doctor helpers
// ---------------------------------------------------------------------------

/// Build one `sync doctor` issue with a stable code (`§7.7`).
pub(crate) fn doctor_issue(
    code: &str,
    message: impl Into<String>,
    details: serde_json::Value,
) -> crate::types::DoctorIssue {
    crate::types::DoctorIssue {
        code: code.to_string(),
        message: message.into(),
        details: Some(details),
    }
}

pub(crate) fn doctor_summary(issues: &[crate::types::DoctorIssue]) -> String {
    if issues.is_empty() {
        return "同步配置健康：后端、远端、git、known_hosts 与行尾设置均正常".to_string();
    }
    let codes: Vec<&str> = issues
        .iter()
        .take(DOCTOR_SUMMARY_MAX)
        .map(|issue| issue.code.as_str())
        .collect();
    format!("发现 {} 个同步问题：{}", issues.len(), codes.join(", "))
}

/// Window cannot be converged; business writes are frozen (`§10.3`).
///
/// The message distinguishes this from the single-flight `sync_busy` `E_BUSY`: a
/// stuck window is a data-safety condition (authority may be behind the pulled
/// work tree) and needs repair/restart, not a retry.
pub(crate) fn window_stuck_error() -> GrainError {
    GrainError::busy(
        "同步窗口未能收敛，业务写入暂时冻结（窗口存在即权威可能落后于拉取的工区；\
         常见原因：git 仓库/HEAD 不可读、路径清单超限、I/O 或索引提交失败；\
         与“已有同步操作在进行”的忙状态不同，重试不会恢复）；\
         请运行 grain sync doctor 查看具体原因，修复仓库/缩小规模后重启 daemon（grain daemon restart）",
    )
    .with_reason("window_stuck")
}

/// Convergence itself failed after the work tree changed (authority/index or
/// recovery convergence); the window stays stuck (`§6.7`).
pub(crate) fn sync_converge_error(detail: impl std::fmt::Display) -> GrainError {
    GrainError::io_reason(
        "sync_converge",
        format!("同步窗口收敛失败：{detail}；窗口已保留（stuck），业务写入冻结，请运行 grain sync doctor 查看指引"),
    )
}

pub(crate) fn not_configured_error() -> GrainError {
    GrainError::invalid("同步未启用（sync.backend=none）；请先运行 grain sync init --remote <url>")
        .with_reason("sync_not_configured")
}

pub(crate) fn git_unavailable_error(detail: impl std::fmt::Display) -> GrainError {
    GrainError::io_reason(
        "git_unavailable",
        format!("找不到可用的 git 可执行文件或无法启动它：{detail}；请安装 git 并确保它在 PATH 中"),
    )
}

/// Path display for external tools: forward slashes, no verbatim prefix (§8.3).
pub(crate) fn external_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SyncRuntime>();
}
