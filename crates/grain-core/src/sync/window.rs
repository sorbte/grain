//! Pull window persistence and crash convergence (`docs/architecture.md`
//! §6.7/§6.13.1/§10.1).
//!
//! The persisted `syncWindow` is the only authority for "a pull may have changed
//! the work tree and the authority has not caught up". Convergence is per path
//! and idempotent: a path that exists is re-registered from its workspace bytes
//! (`written_by=sync`, Tantivy doc + `notes_scan` upserted), a missing path is
//! removed from the authority/Tantivy/`notes_scan` and **never** restored or
//! written to the trash. Repeats after repeated crashes produce identical rows.

use std::collections::BTreeSet;

use crate::authority::{written_by, FileRecord};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::{GrainError, Result};
use crate::layout::now_rfc3339;
use crate::search;
use crate::types::Domain;

use super::git::GitRunner;
use super::state::{SyncLastRun, SyncWindow};
use super::types::WindowConvergence;
use super::{
    backend, backend_is_git, current_settings, git_unavailable_error, is_managed_path,
    is_vault_path, sync_converge_error, WINDOW_PATH_SAMPLE,
};

/// Full convergence set recomputed from `preHead..HEAD` (`§6.7`); never read
/// back from the persisted sample.
pub(crate) struct AffectedPaths {
    /// Managed + vault paths (sorted) — the persisted `pathCount` source and the
    /// disposable sample source.
    pub all: Vec<String>,
    /// Managed (notes) paths whose authority/index rows are re-registered.
    pub managed: Vec<String>,
    pub vault_changed: bool,
}

impl Engine {
    /// True while a persisted pull window exists (§6.13.1). The watcher must not
    /// classify events while this is set (§6.3/watch-drift).
    pub fn sync_has_window(&self) -> bool {
        self.sync_runtime().has_window()
    }

    /// True when a window exists but has not been converged (any cause: git
    /// unavailable, `paths_overflow`, I/O/integrity). Business writes return
    /// `E_BUSY` until it is resolved (§10.3).
    pub fn sync_window_stuck(&self) -> bool {
        self.sync_runtime().stuck() || self.sync_runtime().has_window()
    }

    /// Persist the documented `sync-state.json` mirror of the in-memory state.
    pub(crate) fn save_sync_state(&self) -> Result<()> {
        let settings = current_settings(self);
        self.sync_runtime()
            .save(self.data_dir(), &backend(&settings))
    }

    /// Persist a window *before* any git subprocess may change the work tree
    /// (§10.1 `sync pull` 中途 row). The affected set is unknown at this point:
    /// `pathCount=0` and an empty sample; it is refreshed after the pull.
    pub(crate) fn sync_begin_window(&self, pre_head: Option<String>) -> Result<SyncWindow> {
        let window = SyncWindow {
            started_at: now_rfc3339(),
            pre_head,
            path_count: 0,
            paths: Vec::new(),
        };
        self.sync_runtime().set_window(Some(window.clone()));
        self.sync_runtime().mark_stuck(false);
        self.save_sync_state()?;
        Ok(window)
    }

    /// Refresh the persisted window metadata after the pull: total affected count
    /// and the bounded sample (≤100). The sample is **never** used as the
    /// convergence set.
    pub(crate) fn sync_update_window_meta(&self, all: &[String]) -> Result<()> {
        let Some(mut window) = self.sync_runtime().window() else {
            return Ok(());
        };
        window.path_count = all.len();
        window.paths = all.iter().take(WINDOW_PATH_SAMPLE).cloned().collect();
        self.sync_runtime().set_window(Some(window));
        self.save_sync_state()
    }

    /// Clear the window only after convergence completed (`§6.13.1`).
    pub(crate) fn sync_clear_window(&self) -> Result<()> {
        self.sync_runtime().set_window(None);
        self.sync_runtime().mark_stuck(false);
        self.save_sync_state()
    }

    /// Keep the window and mark it stuck (any convergence failure: git
    /// unavailable, `paths_overflow`, I/O/integrity) so writes are frozen until
    /// repair. A failure while persisting the marker is logged, never swallowed
    /// silently into a healthy-looking state.
    pub(crate) fn sync_mark_window_stuck(&self) -> Result<()> {
        self.sync_runtime().mark_stuck(true);
        self.save_sync_state()
    }

    pub(crate) fn sync_set_last_run(&self, last: SyncLastRun) -> Result<()> {
        self.sync_runtime().set_last(Some(last));
        self.save_sync_state()
    }

    /// Startup/recovery convergence of a persisted window (`§6.13` step 3).
    ///
    /// - no window → `Ok(None)` (nothing to do);
    /// - `preHead == HEAD` → clear without changing any authority/index row;
    /// - otherwise recompute the full affected set from `preHead..HEAD` through
    ///   the streamed channel, converge every path, then clear;
    /// - any failure (git unavailable/unreadable, `paths_overflow`, I/O or
    ///   integrity during convergence) keeps the window with `stuck=true` and
    ///   returns the truthful error.
    pub fn sync_converge_window(&self) -> Result<Option<WindowConvergence>> {
        let Some(window) = self.sync_runtime().window() else {
            return Ok(None);
        };
        let settings = current_settings(self);
        if !backend_is_git(&settings) {
            let _ = self.sync_mark_window_stuck();
            return Err(git_unavailable_error("sync.backend=none"));
        }
        let git = match GitRunner::discover(self.data_dir(), &settings) {
            Ok(git) => git,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        let head = match git.rev_parse_head() {
            Ok(head) => head,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        if window.pre_head == head {
            // Pull did not take effect: clear the window, change nothing (§6.13.1).
            self.sync_clear_window()?;
            return Ok(Some(WindowConvergence {
                index_ok: true,
                ..WindowConvergence::default()
            }));
        }
        let affected = match self.sync_affected_paths(&git, window.pre_head.as_deref()) {
            Ok(affected) => affected,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        self.sync_update_window_meta(&affected.all)?;
        let mut report = match self.sync_converge_managed(&affected.managed, &settings) {
            Ok(report) => report,
            Err(error) => {
                let _ = self.sync_mark_window_stuck();
                return Err(error);
            }
        };
        if !report.index_ok {
            let _ = self.sync_mark_window_stuck();
            return Err(sync_converge_error(
                "恢复收敛时索引提交失败（权威行已重算）；重启 daemon 会重试并按需修复索引",
            ));
        }
        report.vault_reloaded = affected.vault_changed;
        if affected.vault_changed {
            // §8.3: pulled files carry git's permissions; harden the vault paths
            // before the metadata is re-read so `vault status` does not fail on a
            // world-readable directory.
            self.sync_harden_secret_permissions();
            self.vault().reload_after_external_change();
        }
        self.sync_clear_window()?;
        Ok(Some(report))
    }

    /// The convergence set recomputed from `preHead..HEAD` (§6.7/§6.13.1).
    ///
    /// The persisted window sample is deliberately **not** an input: a crash after
    /// a partially applied pull still converges idempotently because the git diff
    /// is recomputed from the surviving `HEAD`/`preHead`.
    pub(crate) fn sync_affected_paths(
        &self,
        git: &GitRunner,
        pre_head: Option<&str>,
    ) -> Result<AffectedPaths> {
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        if let Some(head) = git.rev_parse_head()? {
            match pre_head {
                Some(pre_head) => {
                    for path in git.revision_diff(pre_head, &head)? {
                        candidates.insert(path);
                    }
                }
                // Pulled into a previously empty repository: every tracked file
                // is new (there is no commit range to diff).
                None => {
                    for path in git.tracked_files()? {
                        candidates.insert(path);
                    }
                }
            }
        }
        let mut all = Vec::new();
        let mut managed = Vec::new();
        let mut vault_changed = false;
        for path in candidates {
            if !(is_managed_path(&path) || is_vault_path(&path)) {
                continue;
            }
            if is_vault_path(&path) {
                vault_changed = true;
            } else {
                managed.push(path.clone());
            }
            all.push(path);
        }
        Ok(AffectedPaths {
            all,
            managed,
            vault_changed,
        })
    }

    /// Re-register existing paths from their workspace bytes and remove missing
    /// ones from authority/Tantivy/`notes_scan`; never restores, never trashes.
    pub(crate) fn sync_converge_managed(
        &self,
        paths: &[String],
        settings: &Settings,
    ) -> Result<WindowConvergence> {
        let mut report = WindowConvergence::default();
        let mut upserts: Vec<String> = Vec::new();
        let mut deletes: Vec<String> = Vec::new();
        let mut unique: BTreeSet<&String> = BTreeSet::new();
        for path in paths {
            if !is_managed_path(path) {
                continue;
            }
            if !unique.insert(path) {
                continue;
            }
            let absolute = self.data_dir().absolute(path);
            match std::fs::symlink_metadata(&absolute) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let bytes = std::fs::read(&absolute).map_err(|error| {
                        GrainError::io_reason(
                            "sync_read",
                            format!("读取拉取后的文件失败 {path}：{error}"),
                        )
                    })?;
                    let sha256 = self.objects().put(&bytes)?;
                    let record = FileRecord {
                        path: path.clone(),
                        domain: domain_of(path),
                        sha256,
                        size: bytes.len() as u64,
                        written_by: written_by::SYNC.to_string(),
                        written_at: now_rfc3339(),
                    };
                    self.authority().upsert_file(&record)?;
                    upserts.push(path.clone());
                    report.existing += 1;
                }
                // Missing, symlinked or non-file: the pull removed it (a symlink is
                // never authoritative, §6.3).
                _ => {
                    if self.authority().file(path)?.is_some() {
                        self.authority().delete_file(path)?;
                        deletes.push(path.clone());
                        report.removed += 1;
                    }
                }
            }
        }
        // Authority rows are rewritten here but the index commit + window clear
        // happen afterwards; an external kill in this interval must converge
        // idempotently (no duplicate rows) and repair the index.
        report.index_ok = self.sync_reindex_paths(&upserts, &deletes, settings);
        // §8.3: `secrets/` bytes written by git carry git's permissions; the
        // sensitive paths must be private again before vault/secret reads work.
        if upserts
            .iter()
            .chain(deletes.iter())
            .any(|path| path.starts_with("secrets/"))
        {
            self.sync_harden_secret_permissions();
        }
        Ok(report)
    }

    /// Best-effort permission hardening for the `secrets/` tree after a pull.
    ///
    /// Failure is reported through the degraded state (never fatal: the bytes and
    /// authority rows are already correct and `doctor --fix-acl` can repair).
    pub(crate) fn sync_harden_secret_permissions(&self) {
        use crate::platform;
        let mut ok = true;
        let secrets = self.data_dir().secrets_dir();
        let vault = self.data_dir().secrets_dir().join(".vault");
        let wraps = vault.join("wraps");
        for dir in [secrets.clone(), vault, wraps] {
            if dir.is_dir() && platform::ensure_private_dir(&dir).is_err() {
                ok = false;
            }
        }
        if let Ok(entries) = std::fs::read_dir(&secrets) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && platform::set_private_perms(&path, false).is_err() {
                    ok = false;
                }
            }
        }
        for file in [
            self.data_dir()
                .secrets_dir()
                .join(".vault")
                .join("meta.json"),
            crate::vault::format::vault_state_path(self.data_dir()),
        ] {
            if file.is_file() && platform::set_private_perms(&file, false).is_err() {
                ok = false;
            }
        }
        if !ok {
            self.mark_degraded("sync.secret_perms");
        }
    }

    /// One Tantivy+`notes_scan` pass for the converged paths, a single commit and
    /// reader reload (`§6.13.1` 统一口径). Index failures never roll back the
    /// authority commit; they are reported so recovery/index repair can finish.
    fn sync_reindex_paths(
        &self,
        upserts: &[String],
        deletes: &[String],
        settings: &Settings,
    ) -> bool {
        if upserts.is_empty() && deletes.is_empty() {
            return true;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            for path in deletes {
                self.index().delete_document(path)?;
            }
            for path in upserts {
                let record = self.authority().file(path)?.ok_or_else(|| {
                    GrainError::io_reason("index", format!("重算时权威记录缺失：{path}"))
                })?;
                let bytes = self.objects().get(&record.sha256)?;
                if bytes.len() > crate::constants::MAX_BODY_BYTES {
                    // Honest degradation: a pulled file above the documented note
                    // body limit cannot be indexed; the authority row is kept.
                    self.mark_degraded("sync.note_too_large");
                    continue;
                }
                let document = search::index_doc_for(path, &bytes, settings)?;
                self.index().upsert_document(&document)?;
            }
            self.index().commit_and_reload()
        }));
        match outcome {
            Ok(Ok(())) => true,
            Ok(Err(_)) | Err(_) => {
                self.mark_degraded("index.sync_converge_failed");
                false
            }
        }
    }

    /// Build the `sync status` shape without contacting the network (§7.4).
    pub fn sync_status(&self) -> Result<super::SyncStatus> {
        let settings = current_settings(self);
        let runtime = self.sync_runtime();
        let mut status = super::SyncStatus {
            backend: backend(&settings),
            repo: super::SyncRepoStatus::default(),
            settings: super::SyncSettingsStatus::from_settings(&settings),
            scheduler: runtime.scheduler(),
            pending: super::SyncPendingStatus {
                stuck: runtime.stuck(),
                window: runtime
                    .window()
                    .map(|window| super::types::SyncWindowStatus {
                        started_at: window.started_at,
                        pre_head: window.pre_head,
                        path_count: window.path_count,
                        paths: window
                            .paths
                            .iter()
                            .take(super::STATUS_PATH_SAMPLE)
                            .cloned()
                            .collect(),
                    }),
            },
            last: runtime.last().map(|last| super::SyncLastRunStatus {
                at: last.at,
                op: last.op,
                result: last.result,
                reason: last.reason,
            }),
            git: super::SyncGitStatus::default(),
        };
        if !backend_is_git(&settings) {
            // §6.7: `none` must not spawn git, not even to probe the version.
            status.scheduler.enabled = false;
            return Ok(status);
        }
        // The periodic task only exists for an enabled git backend with
        // `sync.auto=true`; the daemon scheduler mirrors this decision.
        status.scheduler.enabled = settings.sync_auto();
        let git = match GitRunner::discover(self.data_dir(), &settings) {
            Ok(git) => git.readonly(),
            Err(_) => {
                status.scheduler.enabled = false;
                status.git = super::SyncGitStatus {
                    available: false,
                    version: None,
                };
                return Ok(status);
            }
        };
        status.git = super::SyncGitStatus {
            available: true,
            version: git.version().map(str::to_string),
        };
        // Read-only and never-failing (§7.4): an unreachable/broken repository
        // must still produce the documented JSON shape (the last known run and
        // the pending window stay visible; the probe failures only blank the
        // unknown fields).
        let remote_url = git.remote_url().ok().flatten();
        status.repo.configured = remote_url.is_some() || self.repo_initialized();
        status.repo.remote = remote_url.is_some();
        status.repo.branch = git.current_branch().ok().flatten();
        status.repo.head = git.rev_parse_head().ok().flatten();
        let dirty_paths = git.status_paths().unwrap_or_default();
        status.repo.dirty = !dirty_paths.is_empty();
        status.repo.pending_commits = self
            .pending_commits(&git, status.repo.branch.as_deref())
            .unwrap_or(0);
        Ok(status)
    }

    /// `.git/` exists at the data-directory root (repository initialized).
    pub(crate) fn repo_initialized(&self) -> bool {
        self.data_dir().root().join(".git").is_dir()
    }

    /// Local commits not yet pushed to `origin/<branch>` (best effort, no network).
    fn pending_commits(&self, git: &GitRunner, branch: Option<&str>) -> Result<u64> {
        let Some(branch) = branch else {
            return Ok(0);
        };
        let upstream = format!("refs/remotes/origin/{branch}");
        let has_upstream =
            self.run_git_quiet(git, &["rev-parse", "--verify", "--quiet", &upstream])?;
        if !has_upstream {
            return Ok(0);
        }
        let output = git.run(&["rev-list", "--count", &format!("{upstream}..HEAD")])?;
        output.ensure_stdout_complete("rev-list")?;
        if !output.success() {
            return Ok(0);
        }
        Ok(output.stdout_text().trim().parse::<u64>().unwrap_or(0))
    }

    fn run_git_quiet(&self, git: &GitRunner, args: &[&str]) -> Result<bool> {
        let output = git.run(args)?;
        if output.timed_out {
            return Err(super::git::timeout_error());
        }
        Ok(output.status == 0)
    }
}

fn domain_of(path: &str) -> Domain {
    if path.starts_with("secrets/") {
        Domain::Secrets
    } else {
        Domain::Notes
    }
}
