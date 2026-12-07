//! Sync operations: `init`/`config`/`pull`/`push`/`trust-host`/quiet commit and
//! `sync status`/`sync doctor` (`docs/architecture.md` §6.7/§7.4/§7.7).
//!
//! The daemon runs these through its single writer (write lock + maintenance
//! gate); CLI/IPC handlers only translate arguments. All operations are
//! synchronous and never depend on a running scheduler.

use serde_json::json;

use crate::engine::Engine;
use crate::error::{ErrorItem, GrainError, Result};
use crate::layout::now_rfc3339;
use crate::types::DoctorReport;

use super::git::{redact, GitOutput, GitRunner};
use super::ssh::{self, SshTools};
use super::state::{SyncLastRun, SyncState};
use super::types::{
    SyncConfigParams, SyncInitResult, SyncOpOutcome, SyncSettingsStatus, SyncStatus,
    SyncTrustParams, SyncTrustResult,
};
use super::{
    backend, backend_is_git, current_settings, doctor_issue, doctor_summary, known_hosts_host,
    not_configured_error, remote_is_ssh, ssh_remote_host, sync_converge_error, window_stuck_error,
    DEFAULT_BRANCH, QUIET_COMMIT_MESSAGE,
};

impl Engine {
    // -----------------------------------------------------------------------
    // init / config
    // -----------------------------------------------------------------------

    /// `sync init --remote <url>`: idempotently make the data directory the main
    /// repository (§6.7). Without a remote it is only a no-op for an already
    /// configured repository; otherwise it is a usage error and touches nothing.
    pub fn sync_init(&self, remote: Option<&str>) -> Result<SyncInitResult> {
        let settings = current_settings(self);
        let existing_remote = self.existing_remote(&settings)?;
        let remote = match remote.map(str::trim) {
            Some(remote) if !remote.is_empty() => remote.to_string(),
            _ => match existing_remote {
                Some(remote) if backend_is_git(&settings) => remote,
                _ => {
                    return Err(GrainError::invalid_field(
                        "remote",
                        "sync init 需要 --remote <url>（当前后端未配置远端）",
                    ))
                }
            },
        };
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        git.init()?;
        // Deterministic branch name for a brand-new repository (§6.7): two
        // machines created by `sync init` must agree on the branch or the pull
        // path finds no remote branch. Existing repositories keep their branch.
        let unborn = git.rev_parse_head()?.is_none();
        if unborn {
            if let Some(branch) = git.current_branch()? {
                if branch != DEFAULT_BRANCH {
                    git.set_unborn_branch(DEFAULT_BRANCH)?;
                }
            }
        }
        git.set_remote(&remote)?;
        if let Some(branch) = git.current_branch()? {
            git.configure_upstream(&branch)?;
        }
        // §6.7: `.gitattributes` contains exactly `* text eol=lf`; the root
        // `.gitignore` keeps `.grain/` out of history.
        self.data_dir().ensure_gitattributes()?;
        self.data_dir().ensure_gitignore()?;
        // A brand-new repository gets one initial commit with the managed config
        // files. Without it the second machine's `sync init` creates the same
        // untracked files and the first `pull` aborts ("untracked working tree
        // files would be overwritten by merge"); with it both sides share a clean
        // base commit and the rebase is trivially conflict-free.
        if unborn {
            let specs = super::pathspecs(self.data_dir());
            if !specs.is_empty() {
                git.add_scope(&specs)?;
                if git.has_staged_changes()? {
                    git.commit(QUIET_COMMIT_MESSAGE)?;
                }
            }
        }
        // Persist `sync.backend=git` last: a failure above leaves the backend
        // unchanged so the daemon never believes an unconfigured repo is ready.
        let mut settings = settings;
        settings.set("sync.backend", json!("git"))?;
        settings.save(&self.data_dir().settings_path())?;
        self.emit_log_line(
            &json!({
                "v": 1,
                "ts": now_rfc3339(),
                "event": "sync.init",
                "backend": "git",
            })
            .to_string(),
        );
        Ok(SyncInitResult {
            ok: true,
            backend: "git".to_string(),
        })
    }

    /// `sync config`: write any subset of the `sync.*` settings (validated by the
    /// appendix-A ranges, `E_INVALID` names the field) and take effect at once.
    pub fn sync_config(&self, params: &SyncConfigParams) -> Result<serde_json::Value> {
        let entries = params.entries();
        if entries.is_empty() {
            return Err(GrainError::invalid_field(
                "params",
                "至少提供一个 sync 设置项（backend/auto/intervalMinutes/quietSeconds/pullOnStart/opTimeoutSeconds）",
            ));
        }
        let mut settings = current_settings(self);
        for (key, value) in entries {
            settings.set(key, value)?;
        }
        settings.save(&self.data_dir().settings_path())?;
        // §7.4/§7.7: the `sync.config` echo contains the effective `sync.*` values
        // including `backend` (the CLI no longer shows `backend=-`).
        let mut echoed = SyncSettingsStatus::from_settings(&settings).to_json();
        if let Some(object) = echoed.as_object_mut() {
            object.insert("backend".to_string(), json!(backend(&settings)));
        }
        Ok(json!({ "ok": true, "settings": echoed }))
    }

    // -----------------------------------------------------------------------
    // pull / push
    // -----------------------------------------------------------------------

    /// `sync pull`: persist the window, pull with `--rebase --autostash`, then
    /// recompute the authority from the workspace bytes and clear the window.
    pub fn sync_pull(&self) -> Result<SyncOpOutcome> {
        let settings = self.ensure_sync_operable()?;
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        // A leftover window means the previous pull crashed before convergence (or
        // failed to converge): converge it first so this pull starts from a
        // consistent authority; a failure keeps the window stuck.
        if self.sync_has_window() {
            self.sync_converge_window()?;
        }
        let branch = git.current_branch()?.ok_or_else(|| {
            GrainError::invalid("当前仓库处于 detached HEAD，无法同步；请先 checkout 一个分支")
                .with_reason("detached_head")
        })?;
        if git.remote_url()?.is_none() {
            return Err(GrainError::invalid(
                "sync.backend=git 但没有配置远端；请运行 grain sync init --remote <url>",
            )
            .with_reason("remote_missing"));
        }
        let pre_head = git.rev_parse_head()?;
        // Persist the window before any git subprocess may change the work tree
        // (§10.1). The affected set is unknown yet: pathCount=0, empty sample.
        let window = self.sync_begin_window(pre_head.clone())?;

        // Ask the remote whether the branch exists. A brand-new/empty remote is a
        // successful no-op (first push comes later); any other failure leaves the
        // work tree untouched and only needs the window resolved/cleared.
        let remote_has_branch = match git.has_remote_branch(&branch) {
            Ok(value) => value,
            Err(error) => {
                let _ = self.sync_resolve_window_after_failure(&git, &window);
                return Err(self.record_pull_failure(&error));
            }
        };
        if !remote_has_branch {
            self.sync_clear_window()?;
            let mut outcome = SyncOpOutcome::ok("pull");
            outcome.paths_affected = Some(0);
            self.record_last_run("pull", "ok", None)?;
            return Ok(outcome);
        }

        // A spawn/pipe failure is an `Err` from the runner (unlike a non-zero
        // exit): the window is already persisted, so it must be resolved exactly
        // like a failed pull. If the window cannot be resolved (git unavailable),
        // it stays persisted with `stuck=true` so `sync status.pending.stuck` and
        // `sync doctor`/business-write freezing reflect the truth.
        let output = match git.pull(&branch) {
            Ok(output) => output,
            Err(error) => return Err(self.sync_handle_pull_invocation_error(&git, &window, error)),
        };
        if output.timed_out {
            git.rebase_abort();
            let _ = self.sync_resolve_window_after_failure(&git, &window);
            let error = super::git::timeout_error();
            return Err(self.record_pull_failure(&error));
        }
        if !output.success() {
            let conflict_paths = git.unmerged_paths();
            let conflict = !conflict_paths.is_empty() || looks_like_conflict(&output);
            // §6.7: never force/reset/auto-choose; a safe abort restores the
            // pre-operation state.
            git.rebase_abort();
            let _ = self.sync_resolve_window_after_failure(&git, &window);
            let error = if conflict {
                GrainError::conflict(
                    "pull 产生 rebase 冲突，已安全中止（rebase --abort）并保持原状态；\
                     请人工解决冲突后运行 grain sync pull 重试（不支持自动选边/强推）",
                )
                .with_items(
                    conflict_paths
                        .iter()
                        .map(|path| ErrorItem::new("conflict").with_path(path))
                        .collect(),
                )
            } else {
                let mut message = format!("git pull 失败：{}", output.stderr_summary());
                if super::remote_is_ssh(&git.remote_url().ok().flatten().unwrap_or_default())
                    && host_key_verification_failed(&output)
                {
                    message.push_str(
                        "；远端 SSH 主机密钥未信任/已变更：请先运行 grain sync trust-host 查看指纹，\
                         确认无误后加 --yes 写入 .grain/known_hosts",
                    );
                }
                GrainError::io_reason("git_failed", message)
            };
            return Err(self.record_pull_failure(&error));
        }

        // Success: recompute the authority/index from the pulled workspace bytes.
        // Any failure here (bound violation, I/O, integrity, index commit) keeps
        // the window with `stuck=true`: writes stay frozen until recovery
        // converges it, and `sync doctor` reports `sync.window_stuck` (§6.7).
        let affected = match self.sync_affected_paths(&git, pre_head.as_deref()) {
            Ok(affected) => affected,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(self.record_pull_failure(&error));
            }
        };
        if let Err(error) = self.sync_update_window_meta(&affected.all) {
            let _ = self.sync_mark_window_stuck();
            return Err(self.record_pull_failure(&error));
        }
        let report = match self.sync_converge_managed(&affected.managed, &settings) {
            Ok(report) => report,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(self.record_pull_failure(&error));
            }
        };
        if !report.index_ok {
            let _ = self.sync_mark_window_stuck();
            return Err(self.record_pull_failure(&sync_converge_error(
                "索引提交失败（权威行已重算）；窗口保留等待恢复收敛/索引修复",
            )));
        }
        if affected.vault_changed {
            self.sync_harden_secret_permissions();
            self.vault().reload_after_external_change();
        }
        self.sync_clear_window()?;
        self.update_sync_state(|state| {
            state.last_pull_at = Some(now_rfc3339());
        })?;
        let mut outcome = SyncOpOutcome::ok("pull");
        outcome.paths_affected = Some(report.existing + report.removed);
        self.record_last_run("pull", "ok", None)?;
        Ok(outcome)
    }

    /// `sync push`: never force; a rejected non-fast-forward is `E_CONFLICT`.
    pub fn sync_push(&self) -> Result<SyncOpOutcome> {
        let settings = self.ensure_sync_operable()?;
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        // An unresolved window means the previous pull has not been applied to the
        // authority yet; converge it before publishing anything (§6.13.1).
        if self.sync_has_window() {
            self.sync_converge_window()?;
        }
        if git.remote_url()?.is_none() {
            return Err(GrainError::invalid(
                "sync.backend=git 但没有配置远端；请运行 grain sync init --remote <url>",
            )
            .with_reason("remote_missing"));
        }
        let branch = git.current_branch()?.ok_or_else(|| {
            GrainError::invalid("当前仓库处于 detached HEAD，无法同步；请先 checkout 一个分支")
                .with_reason("detached_head")
        })?;
        if git.rev_parse_head()?.is_none() {
            return Err(
                GrainError::invalid("当前仓库还没有任何提交，没有可推送的内容")
                    .with_reason("no_commits"),
            );
        }
        let output = git.push(&branch)?;
        if output.timed_out {
            let error = super::git::timeout_error();
            return Err(self.record_push_failure(&error));
        }
        if !output.success() {
            let stderr = output.stderr_text().to_ascii_lowercase();
            let non_fast_forward = stderr.contains("rejected")
                || stderr.contains("non-fast-forward")
                || stderr.contains("fetch first")
                || stderr.contains("failed to push");
            let error = if non_fast_forward {
                GrainError::conflict(
                    "推送被远端拒绝（非快进）：远端已有新提交，绝不强制推送；\
                     请先运行 grain sync pull 后再推送",
                )
                .with_reason("non_fast_forward")
            } else {
                GrainError::io_reason(
                    "git_failed",
                    format!("git push 失败：{}", output.stderr_summary()),
                )
            };
            return Err(self.record_push_failure(&error));
        }
        self.update_sync_state(|state| {
            state.last_push_at = Some(now_rfc3339());
        })?;
        self.record_last_run("push", "ok", None)?;
        let mut outcome = SyncOpOutcome::ok("push");
        outcome.paths_affected = Some(0);
        Ok(outcome)
    }

    /// `sync fetch`: refresh `origin/<branch>` without touching the work tree
    /// (periodic sequence step 2: `commit → fetch → pull --rebase --autostash → push`, §6.7).
    pub fn sync_fetch(&self) -> Result<SyncOpOutcome> {
        let settings = self.ensure_sync_operable()?;
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        if git.remote_url()?.is_none() {
            return Err(GrainError::invalid(
                "sync.backend=git 但没有配置远端；请运行 grain sync init --remote <url>",
            )
            .with_reason("remote_missing"));
        }
        let branch = git.current_branch()?.ok_or_else(|| {
            GrainError::invalid("当前仓库处于 detached HEAD，无法同步；请先 checkout 一个分支")
                .with_reason("detached_head")
        })?;
        let output = git.fetch(&branch)?;
        if output.timed_out {
            let error = super::git::timeout_error();
            return Err(self.record_failure("fetch", &error));
        }
        if !output.success() {
            let error = GrainError::io_reason(
                "git_failed",
                format!("git fetch 失败：{}", output.stderr_summary()),
            );
            return Err(self.record_failure("fetch", &error));
        }
        self.record_last_run("fetch", "ok", None)?;
        let mut outcome = SyncOpOutcome::ok("fetch");
        outcome.paths_affected = Some(0);
        Ok(outcome)
    }
    /// Quiet local commit (`§6.7`): one `sync: local changes` commit, never push,
    /// nothing when the tree was already clean.
    pub fn sync_commit_quiet(&self) -> Result<Option<SyncOpOutcome>> {
        let settings = current_settings(self);
        if !backend_is_git(&settings) {
            // `none` must not spawn git at all, not even for a quiet commit.
            return Ok(None);
        }
        if self.sync_window_stuck() {
            return Err(window_stuck_error());
        }
        if self.sync_has_window() {
            // A pull is in flight/has not converged; the writer is serialized so
            // this is defensive rather than racy.
            return Ok(None);
        }
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        if git.remote_url()?.is_none() {
            return Ok(None);
        }
        let specs = super::pathspecs(self.data_dir());
        if specs.is_empty() {
            return Ok(None);
        }
        git.add_scope(&specs)?;
        if !git.has_staged_changes()? {
            return Ok(None);
        }
        git.commit(QUIET_COMMIT_MESSAGE)?;
        let head = git.rev_parse_head()?;
        self.update_sync_state(|state| {
            state.last_commit = head.clone();
        })?;
        self.record_last_run("commit", "ok", None)?;
        let mut outcome = SyncOpOutcome::ok("commit");
        outcome.paths_affected = Some(0);
        Ok(Some(outcome))
    }

    // -----------------------------------------------------------------------
    // trust-host
    // -----------------------------------------------------------------------

    /// `sync trust-host` (`§6.7`): display the remote host key fingerprint; write
    /// `.grain/known_hosts` only with `confirm` (CLI `--yes`), and only replace an
    /// existing entry with `force` (CLI `--force`).
    pub fn sync_trust_host(&self, params: &SyncTrustParams) -> Result<SyncTrustResult> {
        let settings = current_settings(self);
        // §6.7/§3.4: `none` must not spawn any git subprocess.
        if !backend_is_git(&settings) {
            return Err(not_configured_error());
        }
        let git = GitRunner::discover(self.data_dir(), &settings)?;
        let remote = match git.remote_url()? {
            Some(remote) => remote,
            None => {
                return Err(GrainError::invalid(
                    "sync.backend=git 但没有配置远端；请先运行 grain sync init --remote <url>",
                )
                .with_reason("remote_missing"))
            }
        };
        let (host, port) = match &params.host {
            Some(host) => {
                // `sync.trust{host}` may carry the documented host spelling.
                let trimmed = host.trim();
                let (bare, port) = match trimmed.strip_prefix('[') {
                    Some(rest) => match rest.split_once("]:") {
                        Some((bare, port)) => (bare.to_string(), port.parse::<u16>().ok()),
                        None => (rest.trim_end_matches(']').to_string(), None),
                    },
                    None => (trimmed.to_string(), None),
                };
                (bare, port)
            }
            None => ssh_remote_host(&remote).ok_or_else(|| {
                GrainError::invalid(
                    "远端不是 SSH 形式（ssh://… 或 user@host:path），不需要 trust-host",
                )
                .with_reason("not_ssh_remote")
            })?,
        };
        if host.is_empty() {
            return Err(GrainError::invalid_field("host", "远端主机名为空"));
        }
        let display_host = known_hosts_host(&host, port);
        let tools = SshTools::discover();
        let host_key = tools.host_key(&host, port)?;
        let fingerprint = host_key.fingerprint_summary();
        if !params.confirm {
            // §7.4: an unconfirmed `sync.trust` is `E_INVALID`; the error carries
            // the fingerprint so the CLI can display it **before** asking for
            // `--yes` (the write only happens on the confirmed second call).
            return Err(GrainError::invalid_field(
                "confirm",
                format!(
                    "主机 {display_host} 的 SSH 主机密钥指纹：{fingerprint}；\
                     确认无误后加 --yes 写入 .grain/known_hosts"
                ),
            )
            .with_reason("confirmation_required"));
        }
        let path = self.data_dir().known_hosts_path();
        if !params.force && ssh::known_hosts_has_host(&path, &host) {
            let existing = std::fs::read_to_string(&path).unwrap_or_default();
            let changed = host_key
                .lines
                .iter()
                .any(|line| !existing.lines().any(|old| old == line));
            if changed {
                return Err(GrainError::conflict(format!(
                    "{display_host} 已存在不同的主机密钥；确认指纹 {fingerprint} 无误后加 --force 覆盖"
                ))
                .with_reason("host_key_changed"));
            }
            // Same key already trusted: idempotent success, no duplicate entry.
            return Ok(SyncTrustResult {
                host: display_host,
                fingerprint,
                written: false,
            });
        }
        ssh::write_known_hosts(&path, &host, &host_key.lines, params.force)?;
        Ok(SyncTrustResult {
            host: display_host,
            fingerprint,
            written: true,
        })
    }

    // -----------------------------------------------------------------------
    // status / doctor
    // -----------------------------------------------------------------------

    /// `sync doctor` (`§7.7`): read-only, stable issue codes, exit 3 on findings.
    pub fn sync_doctor(&self) -> Result<DoctorReport> {
        let started = std::time::Instant::now();
        let issues = sync_doctor_findings(self);
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        Ok(DoctorReport {
            ok: issues.is_empty(),
            summary: doctor_summary(&issues),
            issues,
            checked_at: now_rfc3339(),
            duration_ms,
            fixed: None,
        })
    }

    // -----------------------------------------------------------------------
    // helpers
    // -----------------------------------------------------------------------

    /// Resolve `sync status` without touching the network (§7.4). Kept in
    /// `window.rs` next to the state it reads; this wrapper only exists so the
    /// public surface is discoverable from one place.
    pub fn sync_status_readonly(&self) -> Result<SyncStatus> {
        self.sync_status()
    }

    fn existing_remote(&self, settings: &crate::config::Settings) -> Result<Option<String>> {
        if !backend_is_git(settings) && !self.repo_initialized() {
            return Ok(None);
        }
        let git = GitRunner::discover(self.data_dir(), settings)?;
        git.remote_url()
    }

    /// Common gate for state-changing sync operations.
    fn ensure_sync_operable(&self) -> Result<crate::config::Settings> {
        let settings = current_settings(self);
        if !backend_is_git(&settings) {
            return Err(not_configured_error());
        }
        if self.sync_window_stuck() {
            return Err(window_stuck_error());
        }
        Ok(settings)
    }

    /// After a failed pull: resolve the window by HEAD (`§6.13.1`) so a partial
    /// commit never keeps it open; if git is unavailable or the affected set /
    /// convergence cannot be computed, keep the window with `stuck=true`.
    ///
    /// `preHead == HEAD` after a safe `rebase --abort` means the pull did not
    /// commit: clear without touching any row. If `HEAD` moved, converge the full
    /// `preHead..HEAD` set (streamed channel; never the persisted sample).
    fn sync_resolve_window_after_failure(
        &self,
        git: &GitRunner,
        window: &super::state::SyncWindow,
    ) -> Result<()> {
        let head = match git.rev_parse_head() {
            Ok(head) => head,
            Err(_) => {
                let _ = self.sync_mark_window_stuck();
                return Err(window_stuck_error());
            }
        };
        if window.pre_head == head {
            self.sync_clear_window()?;
            return Ok(());
        }
        let settings = current_settings(self);
        let affected = match self.sync_affected_paths(git, window.pre_head.as_deref()) {
            Ok(affected) => affected,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        if let Err(error) = self.sync_update_window_meta(&affected.all) {
            let _ = self.sync_mark_window_stuck();
            return Err(error);
        }
        let report = match self.sync_converge_managed(&affected.managed, &settings) {
            Ok(report) => report,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        if !report.index_ok {
            let _ = self.sync_mark_window_stuck();
            return Err(sync_converge_error("索引提交失败"));
        }
        if affected.vault_changed {
            self.sync_harden_secret_permissions();
            self.vault().reload_after_external_change();
        }
        self.sync_clear_window()
    }

    /// Handle an `Err` from the `git pull` invocation itself (spawn or pipe
    /// failure; a non-zero exit is a successful `GitOutput` instead).
    ///
    /// The window was persisted before the subprocess started, so it must be
    /// resolved exactly like a failed pull: `preHead == HEAD` clears it without
    /// touching rows; otherwise the full `preHead..HEAD` set is converged. If the
    /// window cannot be resolved (e.g. git cannot be spawned at all), it is kept
    /// with `stuck=true` so `sync status.pending.stuck` is true, `sync doctor`
    /// reports `sync.window_stuck`, and business writes return `E_BUSY` until
    /// recovery converges it (`§6.7`/§6.13.1, W8).
    pub(crate) fn sync_handle_pull_invocation_error(
        &self,
        git: &GitRunner,
        window: &super::state::SyncWindow,
        error: GrainError,
    ) -> GrainError {
        if self.sync_resolve_window_after_failure(git, window).is_err() && self.sync_has_window() {
            // Defensive: every failure branch already marked stuck, but the
            // persisted marker must exist before the error is returned.
            let _ = self.sync_mark_window_stuck();
        }
        self.record_pull_failure(&error)
    }

    fn record_pull_failure(&self, error: &GrainError) -> GrainError {
        let result = if error.code == crate::error::ErrorCode::Conflict {
            "conflict"
        } else {
            "error"
        };
        let _ = self.record_last_run("pull", result, error.reason());
        error.clone()
    }

    fn record_failure(&self, op: &str, error: &GrainError) -> GrainError {
        let result = if error.code == crate::error::ErrorCode::Conflict {
            "conflict"
        } else {
            "error"
        };
        let _ = self.record_last_run(op, result, error.reason());
        error.clone()
    }

    fn record_push_failure(&self, error: &GrainError) -> GrainError {
        let result = if error.code == crate::error::ErrorCode::Conflict {
            "conflict"
        } else {
            "error"
        };
        let _ = self.record_last_run("push", result, error.reason());
        error.clone()
    }

    /// Persist `lastRun` (+ scheduler view) after an operation.
    fn record_last_run(&self, op: &str, result: &str, reason: Option<&str>) -> Result<()> {
        let last = SyncLastRun {
            at: now_rfc3339(),
            op: op.to_string(),
            result: result.to_string(),
            reason: reason.map(str::to_string),
        };
        self.sync_runtime()
            .set_scheduler_last_run(Some(last.at.clone()), Some(result.to_string()));
        self.sync_set_last_run(last)
    }

    /// Mutate and atomically persist `sync-state.json` (merging the in-memory
    /// window/last-run mirror).
    fn update_sync_state(&self, mutate: impl FnOnce(&mut SyncState)) -> Result<()> {
        let settings = current_settings(self);
        self.sync_runtime()
            .save_with(self.data_dir(), &backend(&settings), mutate)
    }
}

/// Heuristic: the pull failed because the SSH host key is not trusted/changed.
///
/// Strict host checking is never disabled; the operator action is
/// `grain sync trust-host`.
fn host_key_verification_failed(output: &GitOutput) -> bool {
    let stderr = redact(&output.stderr_text()).to_ascii_lowercase();
    stderr.contains("host key verification failed")
        || stderr.contains("no matching host key")
        || stderr.contains("host key for")
        || stderr.contains("known_hosts")
}
/// Heuristic: rebase conflict output (`LC_ALL=C` keeps it stable).
fn looks_like_conflict(output: &GitOutput) -> bool {
    let stderr = redact(&output.stderr_text()).to_ascii_lowercase();
    stderr.contains("conflict")
        || stderr.contains("could not apply")
        || stderr.contains("needs merge")
        || stderr.contains("unmerged")
}

/// `sync doctor` findings with the fixed code set (`§7.7`).
pub(crate) fn sync_doctor_findings(engine: &Engine) -> Vec<crate::types::DoctorIssue> {
    let settings = current_settings(engine);
    let data_dir = engine.data_dir();
    let mut issues = Vec::new();
    if !backend_is_git(&settings) {
        issues.push(doctor_issue(
            "sync.not_configured",
            "同步未启用（sync.backend=none）；需要双机同步时运行 grain sync init --remote <url>",
            json!({ "backend": backend(&settings) }),
        ));
        if engine.sync_window_stuck() {
            issues.push(window_stuck_issue(engine, "后端为 none"));
        }
        return issues;
    }
    // Read-only probes never take the git index lock (`GIT_OPTIONAL_LOCKS=0`,
    // §6.7) so `sync doctor` cannot race a quiet commit's `git add`.
    let git = match GitRunner::discover(data_dir, &settings) {
        Ok(git) => Some(git.readonly()),
        Err(error) => {
            issues.push(doctor_issue(
                "sync.git_unavailable",
                format!(
                    "找不到可用的 git 可执行文件：{}；请安装 git 并确保它在 PATH 中",
                    error.message
                ),
                json!({}),
            ));
            None
        }
    };
    if let Some(git) = &git {
        match git.remote_url() {
            Ok(Some(remote)) => {
                if remote_is_ssh(&remote) {
                    if let Some((host, _port)) = ssh_remote_host(&remote) {
                        if !ssh::known_hosts_has_host(&data_dir.known_hosts_path(), &host) {
                            issues.push(doctor_issue(
                                "sync.known_hosts_missing",
                                format!(
                                    "SSH 远端主机 {host} 未信任；请运行 grain sync trust-host 查看指纹后加 --yes 写入"
                                ),
                                json!({ "host": host }),
                            ));
                        }
                    }
                }
            }
            Ok(None) => issues.push(doctor_issue(
                "sync.remote_missing",
                "sync.backend=git 但没有配置远端；请运行 grain sync init --remote <url>",
                json!({}),
            )),
            Err(error) => issues.push(doctor_issue(
                "sync.remote_missing",
                format!("无法读取 git 远端配置：{}", error.message),
                json!({}),
            )),
        }
        // §6.7: with commits on disk a missing `* text eol=lf` risks CRLF bytes.
        let has_eol_line = std::fs::read_to_string(data_dir.root().join(".gitattributes"))
            .map(|content| content.lines().any(|line| line.trim() == "* text eol=lf"))
            .unwrap_or(false);
        if !has_eol_line {
            if let Ok(Some(_)) = git.rev_parse_head() {
                issues.push(doctor_issue(
                    "sync.eol_risk",
                    "仓库已有提交但 .gitattributes 缺少 `* text eol=lf`；Windows 下可能出现 CRLF 化字节差异，请运行 grain sync init --remote <url> 补齐或手工添加",
                    json!({}),
                ));
            }
        }
    }
    // §6.7/§7.7: **any** unconverged window (git unavailable, `paths_overflow`,
    // I/O/integrity, index commit failure) is `sync.window_stuck`; it does not
    // depend on the repository being readable. One issue only.
    if engine.sync_window_stuck() {
        issues.push(window_stuck_issue(
            engine,
            if git.is_some() {
                "git 可读但收敛未完成"
            } else {
                "git 不可用"
            },
        ));
    }
    issues
}

/// The `sync.window_stuck` finding: actionable repair plus the bounded window
/// metadata (never the remote URL).
fn window_stuck_issue(engine: &Engine, cause: &str) -> crate::types::DoctorIssue {
    let window = engine.sync_runtime().window();
    let path_count = window.as_ref().map(|window| window.path_count).unwrap_or(0);
    let sample_len = window
        .as_ref()
        .map(|window| window.paths.len())
        .unwrap_or(0);
    let repair_hint = if cause.contains("none") {
        "请恢复 sync.backend=git 并重启 daemon（grain daemon restart）"
    } else {
        "业务写已冻结；请修复 git 仓库/缩小仓库规模后重启 daemon（grain daemon restart），恢复流程会重新计算 preHead..HEAD 全量收敛"
    };
    doctor_issue(
        "sync.window_stuck",
        format!(
            "持久化的同步窗口存在但未收敛（原因：{cause}；pathCount={path_count}，sample={sample_len}）：{repair_hint}"
        ),
        json!({ "pathCount": path_count, "sample": sample_len, "cause": cause }),
    )
}

/// Findings for `doctor check`: only real defects of an *enabled* sync backend;
/// `sync.backend=none` is the default and must never make a healthy install
/// report a finding (that is `sync doctor`'s job, §7.7).
pub(crate) fn doctor_check_findings(engine: &Engine) -> Vec<crate::types::DoctorIssue> {
    let settings = current_settings(engine);
    if !backend_is_git(&settings) {
        let mut issues = Vec::new();
        if engine.sync_window_stuck() {
            issues.push(window_stuck_issue(engine, "后端为 none"));
        }
        return issues;
    }
    sync_doctor_findings(engine)
}
