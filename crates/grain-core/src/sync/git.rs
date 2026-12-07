//! Git subprocess wrapper: discovery, fixed argv/env, output caps, timeout with
//! whole-process-tree kill and log redaction (`docs/architecture.md` §6.7/D2).
//!
//! Every operation runs with:
//! - a fixed identity (`Grain <grain@localhost>`) injected through the
//!   environment, so a missing global `user.name`/`user.email` never fails a
//!   commit and the user's global config is never read or written;
//! - `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false
//!   -c core.quotepath=false` so LF bytes survive a Windows round trip (plus
//!   `-c core.longpaths=true` on Windows so >MAX_PATH tracked files work
//!   without a `\\?\` prefix);
//! - a non-interactive environment (`GIT_TERMINAL_PROMPT=0`, empty
//!   `GIT_ASKPASS`, `GIT_PAGER=cat`, `GIT_EDITOR=true`, `GIT_MERGE_AUTOEDIT=no`)
//!   plus a fixed `GIT_SSH_COMMAND` that only trusts `.grain/known_hosts`;
//! - stdin closed, diagnostic stdout/stderr each capped at 1 MiB and drained
//!   afterwards (truncated diagnostics are never parsed);
//! - machine-readable path lists (`status -z`, `diff --name-only -z`,
//!   `ls-files -z`) streamed through a separate NUL-token channel with
//!   documented bounds (200000 paths / 64 MiB / 4096 B per path) — exceeding a
//!   bound fails with `E_IO`/`paths_overflow` before any convergence;
//! - a `sync.opTimeoutSeconds` deadline that terminates the whole process tree.

use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Settings;
use crate::error::{GrainError, Result};
use crate::layout::DataDir;
use crate::platform::process::TreeProcess;

use super::{external_path, git_unavailable_error};

/// Diagnostic stdout/stderr cap per invocation (`§6.7`: 1 MiB each, then drain).
///
/// Machine-readable path lists do **not** go through this buffer; they use the
/// streamed path-list channel below.
pub const GIT_OUTPUT_CAP_BYTES: usize = 1024 * 1024;

/// Documented bound on one streamed path list (`§6.7`): at most 200000 paths.
pub const PATH_LIST_MAX_PATHS: usize = 200_000;

/// Documented bound on one streamed path list (`§6.7`): at most 64 MiB of
/// accumulated path bytes.
pub const PATH_LIST_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Documented bound on one path in a streamed path list (`§6.7`): 4096 bytes.
pub const PATH_LIST_MAX_PATH_BYTES: usize = 4096;

/// Chunk size for streamed path-list reads (the raw stdout is never retained).
const PATH_LIST_CHUNK_BYTES: usize = 8 * 1024;

/// `context.reason` for exceeding a path-list bound (`§6.7`).
pub const PATHS_OVERFLOW_REASON: &str = "paths_overflow";

/// Streamed machine-readable output (`git status -z` / `diff --name-only -z` /
/// `ls-files -z`): NUL-separated tokens read incrementally, never buffered as a
/// whole and never truncated by the 1 MiB diagnostic cap (`§6.7`).
#[derive(Debug, Clone, Default)]
struct PathListOutput {
    /// NUL-separated raw tokens (bounded by [`PATH_LIST_MAX_PATHS`] and
    /// [`PATH_LIST_MAX_BYTES`]); empty when a bound was exceeded.
    tokens: Vec<Vec<u8>>,
}

/// Fixed commit identity (`§6.7`); never read from/written to global config.
pub const IDENTITY_NAME: &str = "Grain";
pub const IDENTITY_EMAIL: &str = "grain@localhost";

/// Byte/EOL overrides passed on every invocation (`§6.7`).
pub const FIXED_CONFIG_ARGS: [&str; 8] = [
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.eol=lf",
    "-c",
    "core.safecrlf=false",
    "-c",
    "core.quotepath=false",
];

/// Platform-specific fixed override (`§6.7`).
///
/// Git for Windows defaults `core.longpaths` to `false` and then refuses to
/// index/checkout tracked paths longer than `MAX_PATH`; the documented long-path
/// scenario requires the operation to succeed while never passing a `\\?\`
/// verbatim path to git. On other platforms this is empty (git handles long
/// paths natively).
#[cfg(windows)]
pub const PLATFORM_CONFIG_ARGS: [&str; 2] = ["-c", "core.longpaths=true"];
#[cfg(not(windows))]
pub const PLATFORM_CONFIG_ARGS: [&str; 0] = [];

/// Test-only override of the git program ({`program`,`args`} JSON), debug builds.
const GIT_PROGRAM_HOOK: &str = "GRAIN_TEST_GIT_PROGRAM";

/// Poll interval for `try_wait` while a git operation runs (`§6.7`).
const WAIT_POLL_MS: u64 = 50;

/// How many bytes of redacted stderr are kept in an error message.
const ERROR_DETAIL_MAX: usize = 400;

/// One fully-built command line: program + args + env + working directory.
///
/// Kept separate from [`GitRunner::run`] so contract tests can assert the exact
/// argument order and environment without spawning anything.
#[derive(Debug, Clone)]
pub struct GitCommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub envs: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

impl GitCommandSpec {
    /// Env pairs rendered as strings (tests/reports only; no secrets are ever
    /// present here — the identity is public and the SSH command contains only
    /// the known_hosts path).
    pub fn env_strings(&self) -> Vec<(String, String)> {
        self.envs
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    pub fn argv_strings(&self) -> Vec<String> {
        self.args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }
}

/// Result of one git invocation (output already capped/drained).
#[derive(Debug, Clone, Default)]
pub struct GitOutput {
    /// Exit code (`-1` when the child was terminated by a signal/timeout).
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && self.status == 0
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Redacted, single-line stderr excerpt for logs and error messages.
    pub fn stderr_summary(&self) -> String {
        stderr_excerpt(&self.stderr, self.status)
    }

    /// A diagnostic stdout stream that hit the 1 MiB cap must never be parsed as
    /// a complete record (§6.7/W15). Returns `E_IO`/`git_failed`.
    pub fn ensure_stdout_complete(&self, what: &str) -> Result<()> {
        if self.stdout_truncated {
            return Err(GrainError::io_reason(
                "git_failed",
                format!(
                    "git {what} stdout 超过 1 MiB 诊断上限被截断，不能当作完整记录解析；\
                     请缩小同步范围或检查仓库状态"
                ),
            ));
        }
        Ok(())
    }
}

/// Redacted, single-line stderr excerpt (bounded) for logs and errors.
fn stderr_excerpt(stderr: &[u8], status: i32) -> String {
    let redacted = redact(&String::from_utf8_lossy(stderr));
    let mut text = redacted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if text.chars().count() > ERROR_DETAIL_MAX {
        text = text.chars().take(ERROR_DETAIL_MAX).collect::<String>() + "…";
    }
    if text.is_empty() {
        format!("退出码 {status}")
    } else {
        text
    }
}

/// A discovered git executable plus the invocation template.
#[derive(Debug, Clone)]
pub struct GitRunner {
    settings: Settings,
    program: OsString,
    /// Interpreter/script prefix for the test hook (empty in production).
    prefix: Vec<OsString>,
    version: Option<String>,
    known_hosts: PathBuf,
    cwd: PathBuf,
    /// Extra env pairs for read-only probes (`GIT_OPTIONAL_LOCKS=0`).
    extra_env: Vec<(OsString, OsString)>,
}

impl GitRunner {
    /// Discover git by running `git --version` (§6.7). Failure is a truthful
    /// `E_IO`/`git_unavailable` (an environment problem, not an unsupported
    /// capability; no new error code).
    pub fn discover(data_dir: &DataDir, settings: &Settings) -> Result<Self> {
        let (program, prefix) = match super::test_program_hook(GIT_PROGRAM_HOOK) {
            Some((program, args)) => (
                program.into_os_string(),
                args.into_iter().map(OsString::from).collect::<Vec<_>>(),
            ),
            None => (OsString::from("git"), Vec::new()),
        };
        let runner = Self {
            settings: settings.clone(),
            program,
            prefix,
            version: None,
            known_hosts: data_dir.known_hosts_path(),
            cwd: data_dir.root().to_path_buf(),
            extra_env: Vec::new(),
        };
        let output = runner.run_with_timeout(&["--version"], 15)?;
        if !output.success() {
            return Err(git_unavailable_error(output.stderr_summary()));
        }
        let text = output.stdout_text();
        let version = text
            .trim()
            .strip_prefix("git version ")
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                git_unavailable_error(format!("无法解析 `git --version` 输出：{}", text.trim()))
            })?;
        Ok(Self {
            version: Some(version),
            ..runner
        })
    }

    /// Explicit program injection (unit tests; also the building block for the
    /// P3 share backend which reuses this runner).
    pub fn injected(
        data_dir: &DataDir,
        settings: &Settings,
        program: impl Into<OsString>,
        prefix: Vec<OsString>,
        version: &str,
    ) -> Self {
        Self {
            settings: settings.clone(),
            program: program.into(),
            prefix,
            version: Some(version.to_string()),
            known_hosts: data_dir.known_hosts_path(),
            cwd: data_dir.root().to_path_buf(),
            extra_env: Vec::new(),
        }
    }

    /// Clone for **read-only probes** (`sync status` / `sync doctor`): sets
    /// `GIT_OPTIONAL_LOCKS=0` so a probe can never create or refresh
    /// `index.lock` and race a quiet commit's `git add` (W15). Mutation paths
    /// must use the original runner.
    pub fn readonly(&self) -> Self {
        let mut clone = self.clone();
        clone
            .extra_env
            .push((OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0")));
        clone
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn working_dir(&self) -> &std::path::Path {
        &self.cwd
    }

    /// `GIT_SSH_COMMAND` value (`§6.7`): strict checking, only `.grain/known_hosts`.
    pub fn ssh_command(&self) -> String {
        // `GIT_SSH_COMMAND` is run through a shell by git, so the path is quoted
        // and uses forward slashes (Windows backslashes would be eaten).
        let path = external_path(&self.known_hosts).replace('"', "\\\"");
        format!(
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=\"{path}\""
        )
    }

    /// Full argv/env template for one git invocation (no process is spawned).
    pub fn command_spec(&self, args: &[&str]) -> GitCommandSpec {
        let mut full: Vec<OsString> =
            Vec::with_capacity(4 + PLATFORM_CONFIG_ARGS.len() + self.prefix.len() + args.len());
        full.extend(self.prefix.iter().cloned());
        full.extend(FIXED_CONFIG_ARGS.iter().map(OsString::from));
        full.extend(PLATFORM_CONFIG_ARGS.iter().map(OsString::from));
        full.extend(args.iter().map(OsString::from));
        GitCommandSpec {
            program: self.program.clone(),
            args: full,
            envs: {
                let mut envs = self.fixed_envs();
                envs.extend(self.extra_env.iter().cloned());
                envs
            },
            cwd: self.cwd.clone(),
        }
    }

    fn fixed_envs(&self) -> Vec<(OsString, OsString)> {
        let env = |key: &str, value: &str| (OsString::from(key), OsString::from(value));
        vec![
            env("GIT_AUTHOR_NAME", IDENTITY_NAME),
            env("GIT_AUTHOR_EMAIL", IDENTITY_EMAIL),
            env("GIT_COMMITTER_NAME", IDENTITY_NAME),
            env("GIT_COMMITTER_EMAIL", IDENTITY_EMAIL),
            env("GIT_TERMINAL_PROMPT", "0"),
            env("GIT_ASKPASS", ""),
            env("GIT_PAGER", "cat"),
            env("GIT_EDITOR", "true"),
            env("GIT_MERGE_AUTOEDIT", "no"),
            env("GIT_SSH_COMMAND", &self.ssh_command()),
            // Stable English diagnostics for the documented failure classification.
            env("LC_ALL", "C"),
            env("LANGUAGE", "C"),
        ]
    }

    /// Run git with the configured `sync.opTimeoutSeconds` deadline.
    pub fn run(&self, args: &[&str]) -> Result<GitOutput> {
        let timeout = self.settings.sync_op_timeout_seconds().clamp(1, 3600);
        self.run_with_timeout(args, timeout)
    }

    /// Run git with an explicit timeout (seconds).
    pub fn run_with_timeout(&self, args: &[&str], timeout_secs: u64) -> Result<GitOutput> {
        let started = Instant::now();
        let (_spec, mut process) = self.spawn_process(args)?;
        let stdout_pipe = process
            .stdout()
            .ok_or_else(|| GrainError::io_reason("git_spawn", "无法读取 git stdout 管道"))?;
        let stderr_pipe = process
            .stderr()
            .ok_or_else(|| GrainError::io_reason("git_spawn", "无法读取 git stderr 管道"))?;
        let stdout_reader = std::thread::spawn(move || read_capped(stdout_pipe));
        let stderr_reader = std::thread::spawn(move || read_capped(stderr_pipe));
        let (status, timed_out) = wait_process(process, started, timeout_secs);
        let (stdout, stdout_truncated) =
            stdout_reader.join().unwrap_or_else(|_| (Vec::new(), false));
        let (stderr, stderr_truncated) =
            stderr_reader.join().unwrap_or_else(|_| (Vec::new(), false));
        Ok(GitOutput {
            status: status.unwrap_or(-1),
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            timed_out,
            duration_ms: elapsed_ms(started),
        })
    }

    /// Run a machine-readable path-list command (`status -z` / `diff -z` /
    /// `ls-files -z`, `§6.7`).
    ///
    /// stdout is parsed incrementally by [`read_path_tokens`] (NUL-separated,
    /// bounded, never through the 1 MiB diagnostic buffer); stderr stays capped
    /// and drained for diagnostics. A bound violation returns `E_IO`
    /// `context.reason=paths_overflow` with **no** partial path list, before the
    /// caller applies any convergence.
    ///
    /// `prefix_len` is the number of leading bytes each raw token carries before
    /// the path itself (`3` for `git status --porcelain`'s `XY ` prefix, `0` for
    /// name-only/ls-files); the per-path bound applies to the path bytes.
    fn run_path_list(&self, args: &[&str], prefix_len: usize) -> Result<PathListOutput> {
        let timeout = self.settings.sync_op_timeout_seconds().clamp(1, 3600);
        let started = Instant::now();
        let (_spec, mut process) = self.spawn_process(args)?;
        let stdout_pipe = process
            .stdout()
            .ok_or_else(|| GrainError::io_reason("git_spawn", "无法读取 git stdout 管道"))?;
        let stderr_pipe = process
            .stderr()
            .ok_or_else(|| GrainError::io_reason("git_spawn", "无法读取 git stderr 管道"))?;
        let stdout_reader = std::thread::spawn(move || read_path_tokens(stdout_pipe, prefix_len));
        let stderr_reader = std::thread::spawn(move || read_capped(stderr_pipe));
        let (status, timed_out) = wait_process(process, started, timeout);
        let tokens = stdout_reader
            .join()
            .unwrap_or_else(|_| Err(GrainError::io_reason("git_spawn", "路径清单读取线程异常")));
        let (stderr, _stderr_truncated) =
            stderr_reader.join().unwrap_or_else(|_| (Vec::new(), false));
        if timed_out {
            return Err(timeout_error());
        }
        // A bound violation wins over exit-code classification and yields no
        // partial result (nothing has been converged at this point).
        let tokens = tokens?;
        if status.unwrap_or(-1) != 0 {
            return Err(self.failure_error_with(&stderr, status.unwrap_or(-1), "路径清单"));
        }
        Ok(PathListOutput { tokens })
    }

    /// Spawn the configured git program with the fixed argv/env/cwd and the
    /// non-interactive stdio setup (`§6.7`).
    fn spawn_process(&self, args: &[&str]) -> Result<(GitCommandSpec, TreeProcess)> {
        let spec = self.command_spec(args);
        let mut command = Command::new(&spec.program);
        command.args(&spec.args).current_dir(&spec.cwd);
        for (key, value) in &spec.envs {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process = TreeProcess::spawn(&mut command).map_err(|error| {
            git_unavailable_error(format!(
                "启动 {} 失败：{error}",
                spec.program.to_string_lossy()
            ))
        })?;
        Ok((spec, process))
    }

    // -----------------------------------------------------------------------
    // Repository operations
    // -----------------------------------------------------------------------

    /// `git init` (idempotent; an existing repository is re-initialized).
    pub fn init(&self) -> Result<GitOutput> {
        self.checked(self.run(&["init", "--quiet"])?, "init")
    }

    /// Configured `origin` URL, if any.
    pub fn remote_url(&self) -> Result<Option<String>> {
        let output = self.run(&["remote", "get-url", "origin"])?;
        if output.timed_out {
            return Err(timeout_error());
        }
        output.ensure_stdout_complete("remote get-url")?;
        if output.status != 0 {
            return Ok(None);
        }
        let url = output.stdout_text().trim().to_string();
        Ok(if url.is_empty() { None } else { Some(url) })
    }

    /// Create or update the `origin` remote (idempotent).
    pub fn set_remote(&self, url: &str) -> Result<()> {
        let existing = self.remote_url()?;
        if existing.is_some() {
            self.checked(
                self.run(&["remote", "set-url", "origin", url])?,
                "remote set-url",
            )?;
        } else {
            self.checked(self.run(&["remote", "add", "origin", url])?, "remote add")?;
        }
        Ok(())
    }

    /// Checked-out branch (`None` when HEAD is detached).
    pub fn current_branch(&self) -> Result<Option<String>> {
        let output = self.run(&["symbolic-ref", "--short", "HEAD"])?;
        if output.timed_out {
            return Err(timeout_error());
        }
        output.ensure_stdout_complete("symbolic-ref")?;
        if output.status != 0 {
            return Ok(None);
        }
        let branch = output.stdout_text().trim().to_string();
        Ok(if branch.is_empty() {
            None
        } else {
            Some(branch)
        })
    }

    /// `HEAD` commit hash, or `None` for an empty repository (no commit yet).
    ///
    /// `git rev-parse --verify --quiet HEAD` exits 1 for an unborn branch and 128
    /// when the directory is not a repository at all; the latter must surface as
    /// an error (the window convergence keeps the window `stuck`, §6.13.1).
    pub fn rev_parse_head(&self) -> Result<Option<String>> {
        let output = self.run(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
        if output.timed_out {
            return Err(timeout_error());
        }
        output.ensure_stdout_complete("rev-parse")?;
        match output.status {
            0 => {
                let head = output.stdout_text().trim().to_string();
                Ok(if head.is_empty() { None } else { Some(head) })
            }
            // Unborn branch: no commit yet, not an error.
            1 => Ok(None),
            _ => {
                let stderr = output.stderr_text().to_ascii_lowercase();
                if stderr.contains("not a git repository") || stderr.contains("not a repository") {
                    return Err(GrainError::io_reason(
                        "git_failed",
                        format!(
                            "无法读取 git 仓库（{}）：{}",
                            external_path(&self.cwd),
                            output.stderr_summary()
                        ),
                    ));
                }
                // Other `--verify --quiet` "unknown revision" variants also mean
                // "no HEAD yet".
                Ok(None)
            }
        }
    }

    /// True when the remote has `refs/heads/<branch>` (network call).
    pub fn has_remote_branch(&self, branch: &str) -> Result<bool> {
        let output = self.run(&["ls-remote", "--exit-code", "--heads", "origin", branch])?;
        if output.timed_out {
            return Err(timeout_error());
        }
        match output.status {
            0 => Ok(true),
            // 2 = no matching ref (`git ls-remote --exit-code`).
            2 => Ok(false),
            _ => Err(self.failure_error(&output, "ls-remote")),
        }
    }

    /// Paths with uncommitted changes, limited to the tracked scope.
    ///
    /// Uses `git status --porcelain -z` with `--untracked-files=all` and scoped
    /// pathspecs; renames contribute both the new and the old path (convergence
    /// treats them as "new exists" + "old missing", §6.13.1). The output is
    /// streamed through the machine-readable channel (`§6.7`), not the 1 MiB
    /// diagnostic buffer.
    pub fn status_paths(&self) -> Result<Vec<String>> {
        let specs = self.scope_specs();
        let mut args: Vec<&str> = vec![
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
        ];
        args.extend(specs.iter().map(String::as_str));
        let output = self.run_path_list(&args, 3)?;
        Ok(parse_status_tokens(output.tokens))
    }

    /// Paths changed between two commits (`git diff --name-only`, renames split).
    ///
    /// Streamed through the machine-readable channel (`§6.7`): a 50k-path change
    /// set is collected completely and never hits the 1 MiB diagnostic cap.
    pub fn revision_diff(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let range = format!("{from}..{to}");
        let mut args: Vec<&str> = vec!["diff", "--name-only", "-z", "--no-renames", &range, "--"];
        let specs = self.scope_specs();
        args.extend(specs.iter().map(String::as_str));
        let output = self.run_path_list(&args, 0)?;
        Ok(parse_name_tokens(output.tokens))
    }

    /// Every path tracked at the current `HEAD`, limited to the tracked scope.
    ///
    /// Used when the pull lands on a previously empty repository: `preHead` is
    /// `None`, so there is no commit range to diff; every tracked file is "new".
    /// Streamed through the machine-readable channel (`§6.7`).
    pub fn tracked_files(&self) -> Result<Vec<String>> {
        let mut args: Vec<&str> = vec!["ls-files", "-z", "--"];
        let specs = self.scope_specs();
        args.extend(specs.iter().map(String::as_str));
        let output = self.run_path_list(&args, 0)?;
        Ok(parse_name_tokens(output.tokens))
    }

    /// Stage every change inside the tracked scope.
    pub fn add_scope(&self, specs: &[String]) -> Result<()> {
        if specs.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec!["add", "-A", "--"];
        args.extend(specs.iter().map(String::as_str));
        self.checked(self.run(&args)?, "add")?;
        Ok(())
    }

    /// True when the index differs from `HEAD` (staged changes to commit).
    pub fn has_staged_changes(&self) -> Result<bool> {
        let output = self.run(&["diff", "--cached", "--quiet"])?;
        if output.timed_out {
            return Err(timeout_error());
        }
        match output.status {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.failure_error(&output, "diff --cached")),
        }
    }

    /// Create a local commit with the given message (never pushes).
    pub fn commit(&self, message: &str) -> Result<GitOutput> {
        self.checked(self.run(&["commit", "--quiet", "-m", message])?, "commit")
    }

    /// `git fetch origin <branch>`: refresh the remote-tracking ref without
    /// touching the work tree (periodic sequence step 2, §6.7).
    pub fn fetch(&self, branch: &str) -> Result<GitOutput> {
        self.run(&["fetch", "origin", branch])
    }

    /// `git pull --rebase --autostash origin <branch>`.
    pub fn pull(&self, branch: &str) -> Result<GitOutput> {
        self.run(&["pull", "--rebase", "--autostash", "origin", branch])
    }

    /// `git push origin <branch>` (never force, §6.7).
    pub fn push(&self, branch: &str) -> Result<GitOutput> {
        self.run(&["push", "origin", branch])
    }

    /// Best-effort `git rebase --abort` after a conflict (§6.7).
    pub fn rebase_abort(&self) {
        let _ = self.run(&["rebase", "--abort"]);
    }

    /// Unmerged paths of a conflicted working tree (`git status --porcelain`).
    ///
    /// Best effort (conflict diagnostics); streamed like [`Self::status_paths`].
    pub fn unmerged_paths(&self) -> Vec<String> {
        match self.run_path_list(&["status", "--porcelain", "-z"], 3) {
            Ok(output) => parse_unmerged_tokens(output.tokens),
            Err(_) => Vec::new(),
        }
    }

    /// Configure `branch.<name>.remote/merge` so plain `git pull` works after
    /// `sync init` (the pull path still passes remote+branch explicitly).
    pub fn configure_upstream(&self, branch: &str) -> Result<()> {
        self.checked(
            self.run(&["config", &format!("branch.{branch}.remote"), "origin"])?,
            "config",
        )?;
        self.checked(
            self.run(&[
                "config",
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{branch}"),
            ])?,
            "config",
        )?;
        Ok(())
    }

    /// Rename the current *unborn* branch (`git init` default) without touching
    /// history: only valid when no commit exists yet (§6.7 keeps the branch name
    /// deterministic so two machines created by `sync init` agree on `main`).
    pub fn set_unborn_branch(&self, branch: &str) -> Result<()> {
        self.checked(
            self.run(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?,
            "symbolic-ref",
        )?;
        Ok(())
    }

    fn scope_specs(&self) -> Vec<String> {
        // The tracked scope always exists as a pathspec (git accepts a
        // non-matching pathspec for `status`/`diff` without an error).
        super::TRACKED_SPECS
            .iter()
            .map(|spec| (*spec).to_string())
            .collect()
    }

    fn checked(&self, output: GitOutput, what: &str) -> Result<GitOutput> {
        if output.success() {
            return Ok(output);
        }
        Err(self.failure_error(&output, what))
    }

    fn failure_error(&self, output: &GitOutput, what: &str) -> GrainError {
        if output.timed_out {
            return timeout_error();
        }
        self.failure_error_with(&output.stderr, output.status, what)
    }

    /// Build the documented `E_IO`/`git_failed` error from a raw status/stderr.
    fn failure_error_with(&self, stderr: &[u8], status: i32, what: &str) -> GrainError {
        GrainError::io_reason(
            "git_failed",
            format!(
                "git {what} 失败（退出码 {status}）：{}",
                stderr_excerpt(stderr, status)
            ),
        )
    }
}

/// `sync.opTimeoutSeconds` deadline exceeded → `E_IO` + `context.reason=timeout`
/// (the whole process tree has already been terminated by [`GitRunner::run`]).
pub fn timeout_error() -> GrainError {
    GrainError::io_reason(
        "timeout",
        "git 操作超时（sync.opTimeoutSeconds），已终止整棵进程树；请检查远端可达性后重试",
    )
}

/// A streamed path list exceeded a documented bound (`§6.7`).
///
/// The partial result is discarded; the caller must fail before applying any
/// per-path convergence.
pub fn paths_overflow_error(detail: &str) -> GrainError {
    GrainError::io_reason(
        PATHS_OVERFLOW_REASON,
        format!(
            "git 路径清单超过文档上限（{detail}；上限：{PATH_LIST_MAX_PATHS} 个路径、\
             累计 {PATH_LIST_MAX_BYTES} 字节、单路径 {PATH_LIST_MAX_PATH_BYTES} 字节）；\
             已丢弃部分结果，未应用收敛。请拆分仓库或缩小同步范围"
        ),
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// Wait for the child up to the deadline, killing the whole process tree on
/// timeout (`§6.7`). Returns `(exit_code, timed_out)`.
fn wait_process(
    mut process: TreeProcess,
    started: Instant,
    timeout_secs: u64,
) -> (Option<i32>, bool) {
    let deadline = started + Duration::from_secs(timeout_secs.max(1));
    loop {
        match process.try_wait() {
            Ok(Some(status)) => return (status.code(), false),
            Ok(None) => {}
            Err(_) => return (None, false),
        }
        if Instant::now() >= deadline {
            // A leftover ssh/pager grandchild would otherwise keep the pipe
            // open and block the readers.
            process.kill_tree();
            return (process.wait().ok().and_then(|status| status.code()), true);
        }
        std::thread::sleep(Duration::from_millis(WAIT_POLL_MS));
    }
}

/// Read a pipe keeping at most [`GIT_OUTPUT_CAP_BYTES`] and draining the rest so
/// the child can never block on a full pipe (`§6.7`).
fn read_capped(mut reader: impl Read) -> (Vec<u8>, bool) {
    let mut kept: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let room = GIT_OUTPUT_CAP_BYTES.saturating_sub(kept.len());
                if room == 0 {
                    truncated = true;
                    continue;
                }
                let take = room.min(read);
                kept.extend_from_slice(&buffer[..take]);
                if take < read {
                    truncated = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (kept, truncated)
}

/// Stream a NUL-separated machine-readable path list (`§6.7`).
///
/// Reads 8 KiB chunks and accumulates only the current token plus the collected
/// paths — the raw stdout is never retained, so the 1 MiB diagnostic cap does not
/// apply. Bounds: at most [`PATH_LIST_MAX_PATHS`] paths, at most
/// [`PATH_LIST_MAX_BYTES`] accumulated path bytes, each path at most
/// [`PATH_LIST_MAX_PATH_BYTES`] bytes. On the first violation the partial result
/// is dropped, the remaining stream is still drained (the child must not block),
/// and `E_IO`/`paths_overflow` is returned.
///
/// `prefix_len` is the fixed prefix before the path in each token (`3` for
/// `git status --porcelain`'s `XY ` prefix, `0` for plain path lists).
fn read_path_tokens(mut reader: impl Read, prefix_len: usize) -> Result<Vec<Vec<u8>>> {
    let mut tokens: Vec<Vec<u8>> = Vec::new();
    let mut accumulated: usize = 0;
    let mut pending: Vec<u8> = Vec::new();
    let mut discarding = false;
    let mut overflow: Option<GrainError> = None;
    let mut buffer = [0u8; PATH_LIST_CHUNK_BYTES];

    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut start = 0usize;
        for index in 0..read {
            if overflow.is_some() {
                // Drain without accumulating; keep the tokenizer in sync.
                if buffer[index] == 0 {
                    pending.clear();
                    discarding = false;
                }
                continue;
            }
            if buffer[index] != 0 {
                continue;
            }
            if discarding {
                discarding = false;
                pending.clear();
            } else {
                let mut token = std::mem::take(&mut pending);
                token.extend_from_slice(&buffer[start..index]);
                if !token.is_empty() {
                    if let Err(error) =
                        push_path_token(&mut tokens, &mut accumulated, token, prefix_len)
                    {
                        tokens.clear();
                        overflow = Some(error);
                    }
                }
            }
            start = index + 1;
        }
        if overflow.is_none() && start < read {
            pending.extend_from_slice(&buffer[start..read]);
            if pending.len().saturating_sub(prefix_len) > PATH_LIST_MAX_PATH_BYTES {
                overflow = Some(paths_overflow_error("单路径过长"));
                pending.clear();
                discarding = true;
            }
        }
    }
    // `git -z` always NUL-terminates entries; tolerate a missing final terminator.
    if overflow.is_none() && !discarding && !pending.is_empty() {
        if let Err(error) = push_path_token(&mut tokens, &mut accumulated, pending, prefix_len) {
            tokens.clear();
            overflow = Some(error);
        }
    }
    match overflow {
        Some(error) => Err(error),
        None => Ok(tokens),
    }
}

/// Enforce the documented bounds and append one streamed path token.
fn push_path_token(
    tokens: &mut Vec<Vec<u8>>,
    accumulated: &mut usize,
    token: Vec<u8>,
    prefix_len: usize,
) -> Result<()> {
    let path_len = token.len().saturating_sub(prefix_len);
    if path_len > PATH_LIST_MAX_PATH_BYTES {
        return Err(paths_overflow_error("单路径过长"));
    }
    if tokens.len() >= PATH_LIST_MAX_PATHS {
        return Err(paths_overflow_error("路径数过多"));
    }
    *accumulated = accumulated.saturating_add(path_len);
    if *accumulated > PATH_LIST_MAX_BYTES {
        return Err(paths_overflow_error("累计路径字节过多"));
    }
    tokens.push(token);
    Ok(())
}

/// Parse streamed `git status --porcelain -z --no-renames` tokens into paths.
fn parse_status_tokens(tokens: Vec<Vec<u8>>) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in tokens {
        if entry.len() < 4 {
            continue;
        }
        // `XY PATH` — the path starts after the status and the separating space.
        if let Ok(text) = std::str::from_utf8(&entry[3..]) {
            if !text.is_empty() {
                paths.push(text.replace('\\', "/"));
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Parse streamed `git status --porcelain -z` tokens for unmerged paths.
fn parse_unmerged_tokens(tokens: Vec<Vec<u8>>) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in tokens {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let unmerged = matches!(
            status,
            b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU"
        );
        if !unmerged {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&entry[3..]) {
            paths.push(text.replace('\\', "/"));
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Parse streamed `git diff --name-only -z` / `git ls-files -z` tokens.
fn parse_name_tokens(tokens: Vec<Vec<u8>>) -> Vec<String> {
    let mut paths: Vec<String> = tokens
        .into_iter()
        .filter_map(|entry| std::str::from_utf8(&entry).ok().map(str::to_owned))
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.replace('\\', "/"))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

// ---------------------------------------------------------------------------
// Redaction (§6.7: git output is redacted before it reaches logs/reports)
// ---------------------------------------------------------------------------

/// Remove credential material from git output before logging.
///
/// Handles URL userinfo (`https://user:pass@host/…`, `ssh://token@host`) and
/// `password=`/`token=`-style assignments. Free text bodies (file content) are
/// never part of git stdout/stderr for the operations this module runs.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let no_userinfo = redact_url_userinfo(line);
        out.push_str(&redact_assignments(&no_userinfo));
    }
    out
}

fn redact_url_userinfo(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(index) = rest.find("://") {
        let (before, after) = rest.split_at(index + 3);
        out.push_str(before);
        let end = after
            .find(|character: char| {
                character == '/'
                    || character == '?'
                    || character == '#'
                    || character.is_whitespace()
                    || character == '"'
                    || character == '\''
                    || character == '\\'
            })
            .unwrap_or(after.len());
        let authority = &after[..end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("<redacted>@");
                out.push_str(&authority[at + 1..]);
            }
            None => out.push_str(authority),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

const CREDENTIAL_KEYS: [&[u8]; 5] = [b"password", b"passwd", b"token", b"secret", b"passphrase"];

fn redact_assignments(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        let matched = CREDENTIAL_KEYS.iter().find(|key| {
            index + key.len() <= bytes.len()
                && bytes[index..index + key.len()].eq_ignore_ascii_case(key)
                // A key must start at a boundary (not inside another word).
                && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
        });
        let Some(key) = matched else {
            index += 1;
            continue;
        };
        let mut separator = index + key.len();
        while separator < bytes.len() && bytes[separator] == b' ' {
            separator += 1;
        }
        if separator >= bytes.len()
            || (bytes[separator] != b'='
                && bytes[separator] != b':'
                && !(bytes[separator] == b'\t'))
        {
            index += 1;
            continue;
        }
        // Keep the key and separator, drop the value up to the next delimiter.
        out.extend_from_slice(&bytes[copied..=separator]);
        let mut value_start = separator + 1;
        while value_start < bytes.len()
            && (bytes[value_start] == b' ' || bytes[value_start] == b'\t')
        {
            value_start += 1;
        }
        out.extend_from_slice(&bytes[separator + 1..value_start]);
        out.extend_from_slice(b"<redacted>");
        let mut value_end = value_start;
        while value_end < bytes.len()
            && !bytes[value_end].is_ascii_whitespace()
            && bytes[value_end] != b'"'
            && bytes[value_end] != b'\''
            && bytes[value_end] != b','
            && bytes[value_end] != b'\n'
        {
            value_end += 1;
        }
        copied = value_end;
        index = value_end;
    }
    out.extend_from_slice(&bytes[copied..]);
    // The slice boundaries are ASCII positions in a valid UTF-8 string.
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_removes_url_userinfo_and_credential_assignments() {
        let https = "fatal: unable to access 'https://user:pass@example.com/repo.git/': 403";
        let redacted = redact(https);
        assert!(!redacted.contains("pass"), "{redacted}");
        assert!(!redacted.contains("user:"), "{redacted}");
        assert!(
            redacted.contains("<redacted>@example.com/repo.git"),
            "{redacted}"
        );

        let ssh = "ssh://token@example.com/notes.git";
        let redacted = redact(ssh);
        assert!(!redacted.contains("token"), "{redacted}");
        assert_eq!(redacted, "ssh://<redacted>@example.com/notes.git");

        let assignment = "remote: password=hunter2 token: abc123 ok";
        let redacted = redact(assignment);
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(!redacted.contains("abc123"), "{redacted}");
        assert!(redacted.contains("password=<redacted>"), "{redacted}");

        // Unrelated text and normal remotes survive untouched.
        let plain = "Already up to date.\nhttps://example.com/repo.git";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn status_porcelain_tokens_are_parsed() {
        let tokens = vec![
            b" M notes/grain/a.md".to_vec(),
            b"?? notes/grain/b.md".to_vec(),
            b"D  notes/grain/c.md".to_vec(),
        ];
        assert_eq!(
            parse_status_tokens(tokens),
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/b.md".to_string(),
                "notes/grain/c.md".to_string()
            ]
        );
    }

    #[test]
    fn unmerged_tokens_are_selected() {
        let tokens = vec![
            b"UU notes/grain/a.md".to_vec(),
            b" M notes/grain/b.md".to_vec(),
            b"AA notes/grain/c.md".to_vec(),
        ];
        assert_eq!(
            parse_unmerged_tokens(tokens),
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/c.md".to_string()
            ]
        );
    }

    #[test]
    fn name_only_tokens_dedup_and_sort() {
        let tokens = vec![
            b"notes/b.md".to_vec(),
            b"notes/a.md".to_vec(),
            b"notes/b.md".to_vec(),
        ];
        assert_eq!(
            parse_name_tokens(tokens),
            vec!["notes/a.md".to_string(), "notes/b.md".to_string()]
        );
    }

    fn fixed_reader(data: Vec<u8>) -> std::io::Cursor<Vec<u8>> {
        std::io::Cursor::new(data)
    }

    #[test]
    fn streamed_path_list_collects_sixty_thousand_paths_past_the_diagnostic_cap() {
        let mut payload = Vec::new();
        for index in 0..60_000 {
            payload.extend_from_slice(format!("notes/bulk/{index:05}.md").as_bytes());
            payload.push(0);
        }
        assert!(
            payload.len() > GIT_OUTPUT_CAP_BYTES,
            "60k 路径必须超过 1 MiB 诊断上限，才能证明走的是流式通道（{} 字节）",
            payload.len()
        );
        let tokens = read_path_tokens(fixed_reader(payload), 0).expect("收集 60k 路径");
        assert_eq!(tokens.len(), 60_000);
        assert_eq!(tokens[0], b"notes/bulk/00000.md");
        assert_eq!(tokens[59_999], b"notes/bulk/59999.md");
    }

    #[test]
    fn streamed_path_list_status_prefix_is_not_counted_as_path_bytes() {
        // A 4096-byte path behind `git status`'s `XY ` prefix is still legal.
        let mut token = b" M ".to_vec();
        token.extend(std::iter::repeat_n(b'x', PATH_LIST_MAX_PATH_BYTES));
        let tokens = read_path_tokens(
            fixed_reader(format!("{}\0", String::from_utf8(token).unwrap()).into_bytes()),
            3,
        )
        .expect("路径本身 4096 字节应允许");
        assert_eq!(tokens.len(), 1);
    }

    #[test]
    fn streamed_path_list_rejects_too_many_paths_without_partial_result() {
        let mut payload = Vec::new();
        for _ in 0..=PATH_LIST_MAX_PATHS {
            payload.extend_from_slice(b"a\0");
        }
        let error =
            read_path_tokens(fixed_reader(payload), 0).expect_err("超过 200000 路径必须失败");
        assert_eq!(error.reason(), Some(PATHS_OVERFLOW_REASON));
        assert!(error.message.contains("200000"), "{}", error.message);
        // The reader returns `Err`, i.e. no partial list can reach convergence.
    }

    #[test]
    fn streamed_path_list_rejects_oversized_single_path() {
        let mut payload = vec![b'x'; PATH_LIST_MAX_PATH_BYTES + 1];
        payload.push(0);
        let error = read_path_tokens(fixed_reader(payload), 0).expect_err("单路径超限必须失败");
        assert_eq!(error.reason(), Some(PATHS_OVERFLOW_REASON));
        assert!(error.message.contains("单路径"), "{}", error.message);
    }

    /// Generates `remaining` NUL-terminated paths of `path.len()` bytes without
    /// ever materialising the full stream (used for the 64 MiB bound).
    struct RepeatingTokenReader {
        remaining: usize,
        written: usize,
        path_len: usize,
    }

    impl Read for RepeatingTokenReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let mut written = 0;
            while written < buffer.len() && self.remaining > 0 {
                if self.written < self.path_len {
                    buffer[written] = b'x';
                    self.written += 1;
                } else {
                    buffer[written] = 0;
                    self.written = 0;
                    self.remaining -= 1;
                }
                written += 1;
            }
            Ok(written)
        }
    }

    #[test]
    fn streamed_path_list_rejects_cumulative_bytes_without_partial_result() {
        let path_len = 4000;
        let paths = PATH_LIST_MAX_BYTES / path_len + 2;
        let reader = RepeatingTokenReader {
            remaining: paths,
            written: 0,
            path_len,
        };
        let error = read_path_tokens(reader, 0).expect_err("累计路径字节超限必须失败");
        assert_eq!(error.reason(), Some(PATHS_OVERFLOW_REASON));
        assert!(error.message.contains("累计"), "{}", error.message);
    }
}
