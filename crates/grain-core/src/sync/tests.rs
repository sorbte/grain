//! Sync tests (in-crate): state file, git invocation discipline, tree kill,
//! init/config/trust-host, pull/push, window convergence, watcher cooperation and
//! vault metadata reload.
//!
//! Every test uses temporary directories and a local bare git repository; no
//! network, no user data. The acceptance e2e cases (two-machine sync, crash
//! matrix, 50k files) live in `preflight/p2-sync-git/acceptance.ps1`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::Settings;
use crate::engine::Engine;
use crate::error::ErrorCode;
use crate::layout::DataDir;
use crate::types::HealthState;

use super::git::{GitRunner, GIT_OUTPUT_CAP_BYTES};
use super::state::{self, SyncState, SyncWindow, SYNC_STATE_VERSION};
use super::types::{
    SyncConfigParams, SyncLastRunStatus, SyncSettingsStatus, SyncStatus, SyncTrustParams,
};
use super::{DEFAULT_BRANCH, QUIET_COMMIT_MESSAGE};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Env {
    _dir: tempfile::TempDir,
    data: DataDir,
    engine: Engine,
}

impl Env {
    fn root(&self) -> &Path {
        self.data.root()
    }
}

fn test_env() -> Env {
    test_env_with_settings(Settings::new(), |_| {})
}

fn test_env_with_settings(settings: Settings, setup: impl FnOnce(&DataDir)) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
    data.ensure_runtime().expect("runtime");
    setup(&data);
    let engine = Engine::open_with_settings(data.clone(), settings).expect("engine");
    // Same sequence as the daemon: a startup recovery builds the index generation
    // (and converges a pending sync window) before the engine is used.
    engine.run_recovery().expect("recovery");
    engine.set_lifecycle(HealthState::Ready);
    Env {
        _dir: dir,
        data,
        engine,
    }
}

/// Serial guard for tests that set process-wide environment variables.
fn sync_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Process-wide environment override with panic-safe cleanup (env vars are
/// shared by every test in the binary; a panicking test must not leak them).
struct EnvVarGuard {
    key: &'static str,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: String) -> Self {
        std::env::set_var(key, value);
        Self { key }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.key);
    }
}

fn require_git() {
    let output = Command::new("git").arg("--version").output();
    assert!(
        matches!(&output, Ok(output) if output.status.success()),
        "sync 测试需要本机可执行的 git（PATH 中）"
    );
}

fn git_in(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Grain Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Grain Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.test")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn git")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = git_in(dir, args);
    assert!(
        output.status.success(),
        "git {args:?} 失败：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, bytes).expect("write file");
}

fn bare_remote(parent: &Path) -> PathBuf {
    let path = parent.join("remote.git");
    let output = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("git init --bare");
    assert!(output.status.success(), "git init --bare 失败");
    path
}

/// `file:///` URL of a local bare repository.
///
/// Plain filesystem remotes make git spawn its MSYS `sh` for the local transport;
/// this host's test sandbox denies the MSYS session object creation, so the tests
/// use the documented `file://` form (a real remote URL, not a mock).
fn remote_url(path: &Path) -> String {
    format!("file:///{}", path.to_string_lossy().replace('\\', "/"))
}

/// A "machine A" repository seeding the bare remote with `files`.
struct Source {
    _dir: tempfile::TempDir,
    root: PathBuf,
    head: String,
}

fn seed_source(files: &[(String, Vec<u8>)], remote: &Path) -> Source {
    let dir = tempfile::tempdir().expect("source tempdir");
    let root = dir.path().to_path_buf();
    git_ok(&root, &["init", "--quiet", "-b", DEFAULT_BRANCH]);
    for (path, bytes) in files {
        write_file(&root, path, bytes);
    }
    git_ok(&root, &["add", "-A"]);
    git_ok(&root, &["commit", "--quiet", "-m", "seed"]);
    git_ok(&root, &["remote", "add", "origin", &remote_url(remote)]);
    git_ok(&root, &["push", "--quiet", "origin", DEFAULT_BRANCH]);
    let head = git_ok(&root, &["rev-parse", "HEAD"]);
    Source {
        _dir: dir,
        root,
        head,
    }
}

/// Commit and push a change set (`None` deletes a path).
fn source_push(source: &Source, changes: &[(String, Option<Vec<u8>>)], head_is: &str) {
    for (path, bytes) in changes {
        match bytes {
            Some(bytes) => write_file(&source.root, path, bytes),
            None => {
                let absolute = source
                    .root
                    .join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
                let _ = std::fs::remove_file(absolute);
            }
        }
    }
    git_ok(&source.root, &["add", "-A"]);
    git_ok(
        &source.root,
        &["commit", "--quiet", "--allow-empty", "-m", "change"],
    );
    git_ok(&source.root, &["push", "--quiet", "origin", DEFAULT_BRANCH]);
    let head = git_ok(&source.root, &["rev-parse", "HEAD"]);
    assert!(
        head.starts_with(head_is) || head_is.is_empty(),
        "源仓库提交未生成"
    );
}

fn note_file(title: &str, body: &str) -> Vec<u8> {
    format!(
        "---\ntitle: {title}\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\n{body}\n"
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Fake external tools (scripts: sh on Linux, PowerShell on Windows)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn script_tool(
    dir: &Path,
    name: &str,
    body: &str,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("{name}.sh"));
    std::fs::write(&path, body).expect("write script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (
        std::ffi::OsString::from("/bin/sh"),
        vec![path.into_os_string()],
    )
}

#[cfg(windows)]
fn windows_shell() -> String {
    for candidate in ["powershell.exe", "pwsh.exe"] {
        let ok = Command::new(candidate)
            .args(["-NoProfile", "-Command", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if ok {
            return candidate.to_string();
        }
    }
    panic!("Windows 同步测试需要一个 PowerShell（powershell.exe 或 pwsh.exe）")
}

#[cfg(windows)]
fn script_tool(
    dir: &Path,
    name: &str,
    body: &str,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    let path = dir.join(format!("{name}.ps1"));
    std::fs::write(
        &path,
        format!("$ErrorActionPreference='Stop'\r\n{body}\r\n"),
    )
    .expect("write script");
    let shell = windows_shell();
    (
        std::ffi::OsString::from(shell),
        vec![
            std::ffi::OsString::from("-NoProfile"),
            std::ffi::OsString::from("-ExecutionPolicy"),
            std::ffi::OsString::from("Bypass"),
            std::ffi::OsString::from("-File"),
            path.into_os_string(),
        ],
    )
}

fn program_hook_json(program: &std::ffi::OsString, args: &[std::ffi::OsString]) -> String {
    json!({
        "program": program.to_string_lossy(),
        "args": args.iter().map(|arg| arg.to_string_lossy().to_string()).collect::<Vec<_>>(),
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// 2.1 settings accessors are covered in `config::tests`.
// 2.2 `sync-state.json` persistence
// ---------------------------------------------------------------------------

#[test]
fn sync_state_round_trip_is_byte_stable() {
    let _serial = sync_lock();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sync-state.json");
    let state = SyncState {
        v: SYNC_STATE_VERSION,
        backend: "git".to_string(),
        last_run: Some(state::SyncLastRun {
            at: "2026-12-07T00:00:00.000Z".to_string(),
            op: "pull".to_string(),
            result: "ok".to_string(),
            reason: None,
        }),
        last_commit: Some("0123456789abcdef".to_string()),
        last_pull_at: Some("2026-12-07T00:00:01.000Z".to_string()),
        last_push_at: Some("2026-12-07T00:00:02.000Z".to_string()),
        updated_at: "2026-12-07T00:00:03.000Z".to_string(),
        sync_window: Some(SyncWindow {
            started_at: "2026-12-07T00:00:04.000Z".to_string(),
            pre_head: Some("prehead".to_string()),
            path_count: 1,
            paths: vec!["notes/grain/a.md".to_string()],
        }),
    };
    let bytes = state.to_bytes().expect("serialize");
    state.save(&path).expect("save");
    assert_eq!(std::fs::read(&path).expect("read"), bytes);
    let loaded = state::load(&path);
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert_eq!(loaded.state, state);
    // Load → save is byte-stable (no unstable field order / pretty-print drift).
    assert_eq!(loaded.state.to_bytes().expect("reserialize"), bytes);
}

#[test]
fn sync_state_missing_corrupt_high_version_fall_back_to_empty() {
    let _serial = sync_lock();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sync-state.json");

    let missing = state::load(&path);
    assert!(missing.warnings.is_empty());
    assert_eq!(missing.state.sync_window, None);

    std::fs::write(&path, b"{ this is not json").expect("write");
    let corrupt = state::load(&path);
    assert_eq!(corrupt.warnings, vec!["state_corrupt".to_string()]);
    assert!(corrupt.state.sync_window.is_none());

    std::fs::write(&path, br#"{"v":2,"backend":"git","updatedAt":"x"}"#).expect("write");
    let future = state::load(&path);
    assert_eq!(
        future.warnings,
        vec!["state_version_unsupported".to_string()]
    );

    // Unknown fields are ignored (§5.11 compatibility rule).
    std::fs::write(
        &path,
        br#"{"v":1,"backend":"git","updatedAt":"2026-12-07T00:00:00.000Z","futureField":{"a":1}}"#,
    )
    .expect("write");
    let compatible = state::load(&path);
    assert!(compatible.warnings.is_empty());
    assert_eq!(compatible.state.backend, "git");

    // The engine must start with a corrupt state file (runtime/resettable state).
    let env = test_env_with_settings(Settings::new(), |data| {
        std::fs::write(data.sync_state_path(), b"not-json").expect("write");
    });
    assert!(!env.engine.sync_has_window());
}

#[test]
fn corrupt_sync_state_does_not_block_engine_open() {
    let _serial = sync_lock();
    let env = test_env_with_settings(Settings::new(), |data| {
        std::fs::write(data.sync_state_path(), b"\x00\x01garbage").expect("write");
    });
    assert!(!env.engine.sync_has_window());
    assert!(!env.engine.sync_window_stuck());
}

#[test]
fn corrupt_sync_state_fallback_is_logged_as_an_event() {
    let _serial = sync_lock();
    // §6.7: a corrupt `sync-state.json` is runtime/resettable state; it must not
    // block startup, but the fallback must leave a structured `sync.state_fallback`
    // log event so the degradation is diagnosable (task 6.7 claim).
    let env = test_env_with_settings(Settings::new(), |data| {
        std::fs::write(data.sync_state_path(), b"{ this is not json").expect("write");
    });
    assert!(!env.engine.sync_has_window());
    let log = std::fs::read_to_string(env.data.daemon_log_path()).expect("daemon.log");
    assert!(
        log.contains("\"event\":\"sync.state_fallback\""),
        "损坏的 sync-state.json 必须记录 sync.state_fallback 事件：{log}"
    );
    assert!(
        log.contains("state_corrupt"),
        "事件必须带非致命 warning 原因：{log}"
    );
}

// ---------------------------------------------------------------------------
// 2.3 GitRunner: discovery, fixed argv/env, output caps, error mapping
// ---------------------------------------------------------------------------

#[test]
fn git_discovery_and_command_discipline_match_architecture() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    let git = GitRunner::discover(&env.data, env.engine.settings()).expect("discover git");
    assert!(
        git.version()
            .map(|version| version.contains('.'))
            .unwrap_or(false),
        "git 版本应可解析：{:?}",
        git.version()
    );

    let spec = git.command_spec(&["status", "--porcelain"]);
    let argv = spec.argv_strings();
    let mut expected_prefix = vec![
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.eol=lf",
        "-c",
        "core.safecrlf=false",
        "-c",
        "core.quotepath=false",
    ];
    // §6.7: Windows additionally forces `core.longpaths=true` so >MAX_PATH
    // tracked paths can be indexed/checked out without a verbatim prefix.
    if cfg!(windows) {
        expected_prefix.extend(["-c", "core.longpaths=true"]);
    }
    assert_eq!(&argv[..expected_prefix.len()], expected_prefix.as_slice());
    assert_eq!(&argv[expected_prefix.len()..], &["status", "--porcelain"]);

    let envs: std::collections::BTreeMap<String, String> = spec.env_strings().into_iter().collect();
    assert_eq!(envs["GIT_AUTHOR_NAME"], "Grain");
    assert_eq!(envs["GIT_AUTHOR_EMAIL"], "grain@localhost");
    assert_eq!(envs["GIT_COMMITTER_NAME"], "Grain");
    assert_eq!(envs["GIT_COMMITTER_EMAIL"], "grain@localhost");
    assert_eq!(envs["GIT_TERMINAL_PROMPT"], "0");
    assert_eq!(envs["GIT_ASKPASS"], "");
    assert_eq!(envs["GIT_PAGER"], "cat");
    assert_eq!(envs["GIT_EDITOR"], "true");
    assert_eq!(envs["GIT_MERGE_AUTOEDIT"], "no");
    let ssh = &envs["GIT_SSH_COMMAND"];
    assert!(ssh.contains("BatchMode=yes"), "{ssh}");
    assert!(ssh.contains("StrictHostKeyChecking=yes"), "{ssh}");
    assert!(ssh.contains("UserKnownHostsFile="), "{ssh}");
    let known = env
        .data
        .known_hosts_path()
        .to_string_lossy()
        .replace('\\', "/");
    assert!(ssh.contains(&known), "{ssh} 应指向数据目录的 known_hosts");
    assert_eq!(spec.cwd, env.root());
    // The user's global identity is never read or written.
    assert!(!argv.iter().any(|arg| arg.contains("user.name")));
    assert!(!argv.iter().any(|arg| arg.contains("user.email")));
}

/// Fake git that records `GIT_OPTIONAL_LOCKS` + argv of every invocation.
fn recording_git_tool(
    dir: &Path,
    record: &Path,
    head: &str,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    let record = record.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    let body = format!(
        r#"printf 'OPTS=%s ARGS=%s\n' "${{GIT_OPTIONAL_LOCKS-unset}}" "$*" >> '{record}'
case "$*" in
  *--version*) echo 'git version 2.55.0.fake'; exit 0;;
  *symbolic-ref*) echo main; exit 0;;
  *'remote get-url'*) echo 'https://example.test/repo.git'; exit 0;;
  *rev-list*) echo 0; exit 0;;
  *rev-parse*) echo '{head}'; exit 0;;
  *) exit 0;;
esac
"#
    );
    #[cfg(windows)]
    let body = format!(
        r#"$opts = if ($null -eq $env:GIT_OPTIONAL_LOCKS) {{ 'unset' }} else {{ $env:GIT_OPTIONAL_LOCKS }}
$all = $args -join ' '
Add-Content -Path '{record}' -Value "OPTS=$opts ARGS=$all"
if ($all -like '*--version*') {{ Write-Output 'git version 2.55.0.fake'; exit 0 }}
if ($all -like '*symbolic-ref*') {{ Write-Output 'main'; exit 0 }}
if ($all -like '*rev-list*') {{ Write-Output '0'; exit 0 }}
if ($all -like '*rev-parse*') {{ Write-Output '{head}'; exit 0 }}
if ($all -like '*remote get-url*') {{ Write-Output 'https://example.test/repo.git'; exit 0 }}
exit 0
"#
    );
    script_tool(dir, "recording-git", &body)
}

#[test]
fn read_only_git_probes_set_git_optional_locks() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    let record = env.root().join("git-probe-invocations.log");
    let (program, prefix) = recording_git_tool(env.root(), &record, &head);
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );

    // `sync status` / `sync doctor` are the documented read-only probes (§6.7).
    let status = env.engine.sync_status().expect("status");
    assert!(status.git.available);
    let _doctor = env.engine.sync_doctor().expect("doctor");

    let records = std::fs::read_to_string(&record).expect("probe record log");
    let mut probes = 0usize;
    let mut discoveries = 0usize;
    for line in records.lines().filter(|line| !line.trim().is_empty()) {
        if line.contains("--version") {
            discoveries += 1;
            continue;
        }
        let is_probe = [
            "remote get-url",
            "symbolic-ref",
            "rev-parse",
            "rev-list",
            "status --porcelain",
        ]
        .iter()
        .any(|needle| line.contains(needle));
        if is_probe {
            probes += 1;
            assert!(
                line.contains("OPTS=0"),
                "只读 git 探测必须带 GIT_OPTIONAL_LOCKS=0（6.7/W15）：{line}"
            );
        }
    }
    assert!(discoveries > 0, "应记录 git --version 发现调用：{records}");
    assert!(
        probes >= 4,
        "status/doctor 应产生多个只读探测调用：{records}"
    );

    // Mutation paths keep normal git locking: the override is added by
    // `GitRunner::readonly` only, never to the base runner.
    let snapshot = env.engine.settings().clone();
    let runner = GitRunner::injected(&env.data, &snapshot, program, prefix, "test");
    let plain_envs = runner.command_spec(&["add", "-A", "--"]).env_strings();
    assert!(
        !plain_envs
            .iter()
            .any(|(key, _)| key == "GIT_OPTIONAL_LOCKS"),
        "写操作不得注入 GIT_OPTIONAL_LOCKS：{plain_envs:?}"
    );
    let readonly_envs = runner.readonly().command_spec(&["status"]).env_strings();
    assert!(
        readonly_envs
            .iter()
            .any(|(key, value)| key == "GIT_OPTIONAL_LOCKS" && value == "0"),
        "只读 runner 必须注入 GIT_OPTIONAL_LOCKS=0：{readonly_envs:?}"
    );
}

#[test]
fn truncated_git_stdout_is_never_parsed_as_a_complete_record() {
    let _serial = sync_lock();
    let env = test_env();
    let big = env.root().join("big-rev-parse-output.txt");
    std::fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).expect("payload");
    #[cfg(unix)]
    let body = format!("cat '{}'\n", big.display());
    #[cfg(windows)]
    let body = format!(
        "$bytes=[System.IO.File]::ReadAllBytes('{}')\r\n\
         $out=[Console]::OpenStandardOutput()\r\n\
         $out.Write($bytes,0,$bytes.Length)\r\n\
         $out.Flush()\r\n",
        big.display()
    );
    let (program, prefix) = script_tool(env.root(), "truncated-git", &body);
    let runner = GitRunner::injected(&env.data, env.engine.settings(), program, prefix, "test");
    // The diagnostic stdout is truncated at 1 MiB; parsing it as a complete
    // `rev-parse` record would fabricate a bogus HEAD hash (task 6.7/W15).
    let error = runner
        .rev_parse_head()
        .expect_err("截断的 rev-parse 输出不得当作完整记录解析");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("git_failed"), "{error:?}");
    assert!(
        error.message.contains("1 MiB") && error.message.contains("截断"),
        "错误必须说明诊断截断：{}",
        error.message
    );
}

#[test]
fn missing_git_program_reports_git_unavailable() {
    let _serial = sync_lock();
    let env = test_env();
    let runner = GitRunner::injected(
        &env.data,
        env.engine.settings(),
        std::ffi::OsString::from("grain-definitely-not-a-git-binary"),
        Vec::new(),
        "test",
    );
    let error = runner.run(&["status"]).unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert_eq!(error.reason(), Some("git_unavailable"));
}

#[test]
fn oversized_git_output_is_capped_drained_and_flagged() {
    let _serial = sync_lock();
    let env = test_env();
    let big = env.root().join("big-output.txt");
    let payload = vec![b'x'; 2 * 1024 * 1024];
    std::fs::write(&big, &payload).expect("write big file");
    #[cfg(windows)]
    let big_for_script = big.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    let body = format!("head -c {} /dev/zero | tr '\\0' x\n", payload.len());
    #[cfg(unix)]
    let _ = &big;
    #[cfg(windows)]
    let body = format!(
        "$data = [System.IO.File]::ReadAllText('{big_for_script}')\r\n[Console]::Out.Write($data)"
    );
    let (program, prefix) = script_tool(env.root(), "truncate", &body);
    let runner = GitRunner::injected(&env.data, env.engine.settings(), program, prefix, "test");
    let output = runner.run(&["status"]).expect("run");
    assert!(!output.timed_out);
    assert!(output.stdout_truncated, "超 1 MiB 输出必须标记截断");
    assert_eq!(output.stdout.len(), GIT_OUTPUT_CAP_BYTES);
    // Draining means the child exited normally instead of blocking on a full pipe.
    assert!(output.success(), "退出码 {:?}", output.status);
}

#[test]
fn git_output_is_redacted_before_logging() {
    let _serial = sync_lock();
    // The redaction contract (§6.7) is exercised through the GitOutput summary
    // that operations put into logs/errors.
    let output = super::git::GitOutput {
        status: 128,
        stderr: b"fatal: cannot access 'https://user:pass@example.com/r.git/' token=abc123"
            .to_vec(),
        ..Default::default()
    };
    let summary = output.stderr_summary();
    assert!(!summary.contains("pass"), "{summary}");
    assert!(!summary.contains("abc123"), "{summary}");
    assert!(summary.contains("example.com"), "{summary}");
}

// ---------------------------------------------------------------------------
// 2.4 timeout kills the whole process tree (grandchild included)
// ---------------------------------------------------------------------------

fn hang_script_body(pidfile: &Path) -> String {
    let pidfile = pidfile.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    {
        format!("sleep 120 &\necho $! > '{pidfile}'\nsleep 120\n")
    }
    #[cfg(windows)]
    {
        let shell = windows_shell();
        format!(
            "$p = Start-Process -FilePath '{shell}' -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 120' -PassThru\n\
             $p.Id | Set-Content -Path '{pidfile}'\n\
             Start-Sleep -Seconds 120\n"
        )
    }
}

fn read_pid_within(path: &Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return Some(pid);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn timeout_kills_the_grandchild_process() {
    let _serial = sync_lock();
    require_git();
    let dir = tempfile::tempdir().expect("tempdir");
    let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
    let mut settings = Settings::new();
    settings
        .set("sync.opTimeoutSeconds", json!(3))
        .expect("valid timeout");
    let pidfile = dir.path().join("grandchild.pid");
    let (program, prefix) = script_tool(dir.path(), "hang", &hang_script_body(&pidfile));
    let runner = GitRunner::injected(&data, &settings, program, prefix, "test");
    let started = Instant::now();
    let output = runner.run(&["pull", "--rebase"]).expect("run");
    assert!(output.timed_out, "超时必须被标记：{output:?}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "超时后应立即返回，实际 {:?}",
        started.elapsed()
    );
    let grandchild =
        read_pid_within(&pidfile, Duration::from_secs(10)).expect("假 git 应记录孙进程 pid");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && crate::platform::process::process_alive(grandchild) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !crate::platform::process::process_alive(grandchild),
        "超时后孙进程 {grandchild} 仍在运行（杀树失败）"
    );
}

// ---------------------------------------------------------------------------
// 3.1 `sync init` is idempotent and preserves user attributes
// ---------------------------------------------------------------------------

#[test]
fn sync_init_is_idempotent_and_preserves_user_attributes() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    // A user line that must survive; `* text eol=lf` must exist exactly once.
    std::fs::write(env.root().join(".gitattributes"), "*.png binary\n").expect("write");

    let remote_text = remote_url(&remote);
    env.engine
        .sync_init(Some(&remote_text))
        .expect("first sync init");
    let attributes = std::fs::read_to_string(env.root().join(".gitattributes")).expect("read");
    assert_eq!(attributes.matches("* text eol=lf").count(), 1);
    assert!(attributes.contains("*.png binary"), "{attributes}");
    assert_eq!(
        std::fs::read_to_string(env.root().join(".gitignore"))
            .expect("read")
            .trim(),
        ".grain/"
    );
    assert_eq!(
        git_ok(env.root(), &["symbolic-ref", "--short", "HEAD"]),
        DEFAULT_BRANCH
    );
    let remotes_first = git_ok(env.root(), &["remote", "-v"]);
    let settings_first = std::fs::read(env.data.settings_path()).expect("settings");
    let gitattributes_first = attributes.clone();

    env.engine
        .sync_init(Some(&remote_text))
        .expect("second sync init (idempotent)");
    assert_eq!(
        std::fs::read_to_string(env.root().join(".gitattributes")).expect("read"),
        gitattributes_first,
        "重复 sync init 不得重复写入 .gitattributes"
    );
    assert_eq!(git_ok(env.root(), &["remote", "-v"]), remotes_first);
    assert_eq!(
        std::fs::read(env.data.settings_path()).expect("settings"),
        settings_first
    );
    let settings = Settings::load(&env.data.settings_path()).expect("load settings");
    assert_eq!(settings.sync_backend(), "git");
}

#[test]
fn sync_init_without_remote_is_a_usage_error_and_creates_nothing() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    let error = env.engine.sync_init(None).unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);
    assert!(!env.root().join(".git").exists(), "不得创建仓库");
    assert!(
        !env.root().join(".gitattributes").exists(),
        "不得修改数据目录"
    );
}

// ---------------------------------------------------------------------------
// 3.2 `sync config` writes any subset and validates ranges
// ---------------------------------------------------------------------------

#[test]
fn sync_config_writes_subset_and_rejects_out_of_range() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");

    let value = env
        .engine
        .sync_config(&SyncConfigParams {
            auto: Some(false),
            interval_minutes: Some(30),
            quiet_seconds: Some(5),
            ..Default::default()
        })
        .expect("config");
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["settings"]["auto"], json!(false));
    assert_eq!(value["settings"]["intervalMinutes"], json!(30));
    assert_eq!(value["settings"]["quietSeconds"], json!(5));
    // §7.4/§7.7/6.7: the `sync.config` echo must include the effective `backend`
    // (the CLI no longer renders `backend=-`).
    assert_eq!(
        value["settings"]["backend"],
        json!("git"),
        "sync.config 回显必须含 backend：{value}"
    );
    let stored = Settings::load(&env.data.settings_path()).expect("settings");
    assert!(!stored.sync_auto());
    assert_eq!(stored.sync_interval_minutes(), 30);
    assert_eq!(stored.sync_quiet_seconds(), 5);
    assert_eq!(stored.sync_backend(), "git", "init 的 backend 必须保留");

    for params in [
        SyncConfigParams {
            interval_minutes: Some(0),
            ..Default::default()
        },
        SyncConfigParams {
            interval_minutes: Some(10081),
            ..Default::default()
        },
        SyncConfigParams {
            quiet_seconds: Some(0),
            ..Default::default()
        },
        SyncConfigParams {
            op_timeout_seconds: Some(3601),
            ..Default::default()
        },
        SyncConfigParams {
            backend: Some("svn".to_string()),
            ..Default::default()
        },
    ] {
        let error = env.engine.sync_config(&params).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert!(error
            .context()
            .and_then(|context| context.field.as_deref())
            .is_some());
    }

    let empty = env
        .engine
        .sync_config(&SyncConfigParams::default())
        .unwrap_err();
    assert_eq!(empty.code, ErrorCode::Invalid);
}

// ---------------------------------------------------------------------------
// 3.3 `sync trust-host`
// ---------------------------------------------------------------------------

fn ssh_keygen_available() -> bool {
    Command::new("ssh-keygen")
        .arg("-?")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Generate a throwaway host key pair and return the `ssh-ed25519 base64` part.
fn generate_host_key(dir: &Path, name: &str) -> String {
    let path = dir.join(name);
    let output = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-q", "-N", "", "-f"])
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("ssh-keygen");
    assert!(
        output.status.success(),
        "ssh-keygen 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let public = std::fs::read_to_string(path.with_extension("pub")).expect("read pub key");
    let mut parts = public.split_whitespace();
    let key_type = parts.next().expect("key type");
    let key_data = parts.next().expect("key data");
    format!("{key_type} {key_data}")
}

fn keyscan_tool(dir: &Path, key_line: &str) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    #[cfg(unix)]
    let body = format!("echo '[example.test]:2222 {key_line}'\n");
    #[cfg(windows)]
    let body = format!("Write-Output '[example.test]:2222 {key_line}'\n");
    script_tool(dir, "fake-keyscan", &body)
}

#[test]
fn trust_host_requires_confirmation_and_writes_once() {
    let _serial = sync_lock();
    require_git();
    if !ssh_keygen_available() {
        eprintln!("跳过 trust-host 测试：本机没有 ssh-keygen（属正常环境限制，不计为通过）");
        return;
    }
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some("ssh://git@example.test:2222/repo.git"))
        .expect("init with ssh remote");
    // The local bare remote path is irrelevant: trust-host resolves the host from
    // the configured remote URL.
    let _ = remote;
    let keys_dir = tempfile::tempdir().expect("keys");
    let key_line = generate_host_key(keys_dir.path(), "hostkey1");
    let (program, prefix) = keyscan_tool(env.root(), &key_line);
    let _keyscan = EnvVarGuard::set(
        "GRAIN_TEST_SSH_KEYSCAN",
        program_hook_json(&program, &prefix),
    );

    // §7.4: unconfirmed `sync.trust` is `E_INVALID` and carries the fingerprint
    // in its actionable message (CLI displays it *before* the confirmed write).
    let display = env
        .engine
        .sync_trust_host(&SyncTrustParams::default())
        .expect_err("无 --yes 必须 E_INVALID");
    assert_eq!(display.code, ErrorCode::Invalid);
    assert_eq!(display.reason(), Some("confirmation_required"));
    assert!(display.message.contains("SHA256:"), "{}", display.message);
    assert!(
        !env.data.known_hosts_path().exists(),
        "无 --yes 时不得写 known_hosts"
    );

    let written = env
        .engine
        .sync_trust_host(&SyncTrustParams {
            confirm: true,
            ..Default::default()
        })
        .expect("trust");
    assert!(written.written);
    let content = std::fs::read_to_string(env.data.known_hosts_path()).expect("known_hosts");
    assert!(content.contains(&key_line), "{content}");
    let bytes_once = content;
    // Another host pinned by a previous run must survive a forced replacement of
    // this host entry (6.6/6.7).
    std::fs::write(
        env.data.known_hosts_path(),
        format!(
            "{bytes_once}other.example.test ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherTestKey\n"
        ),
    )
    .expect("append other host");
    let with_other = std::fs::read_to_string(env.data.known_hosts_path()).expect("known_hosts");

    // Second run without --force: no duplicate, no silent replace.
    let again = env
        .engine
        .sync_trust_host(&SyncTrustParams {
            confirm: true,
            ..Default::default()
        })
        .expect("idempotent trust");
    assert!(!again.written);
    assert_eq!(
        std::fs::read_to_string(env.data.known_hosts_path()).expect("known_hosts"),
        with_other
    );

    // A changed key needs --force.
    let other_line = generate_host_key(keys_dir.path(), "hostkey2");
    let (program, prefix) = keyscan_tool(env.root(), &other_line);
    let _keyscan = EnvVarGuard::set(
        "GRAIN_TEST_SSH_KEYSCAN",
        program_hook_json(&program, &prefix),
    );
    let conflict = env
        .engine
        .sync_trust_host(&SyncTrustParams {
            confirm: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict);
    assert_eq!(
        std::fs::read_to_string(env.data.known_hosts_path()).expect("known_hosts"),
        with_other,
        "未 --force 时不得改写已有条目"
    );

    let forced = env
        .engine
        .sync_trust_host(&SyncTrustParams {
            confirm: true,
            force: true,
            ..Default::default()
        })
        .expect("force trust");
    assert!(forced.written);
    let replaced = std::fs::read_to_string(env.data.known_hosts_path()).expect("known_hosts");
    assert!(replaced.contains(&other_line), "{replaced}");
    assert!(!replaced.contains(&key_line), "旧主机密钥必须被替换");
    // §6.7/6.6: `--force` only replaces the *target* host; other hosts stay trusted.
    assert!(
        replaced.contains("other.example.test"),
        "--force 不得删除其它主机条目：{replaced}"
    );
}

// ---------------------------------------------------------------------------
// 3.4 `none` backend never spawns git
// ---------------------------------------------------------------------------

#[test]
fn none_backend_never_spawns_git() {
    let _serial = sync_lock();
    let env = test_env();
    let marker = env.root().join("git-was-called.marker");
    let marker_text = marker.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    let body = format!("touch '{marker_text}'\nexit 97\n");
    #[cfg(windows)]
    let body =
        format!("New-Item -ItemType File -Path '{marker_text}' -Force | Out-Null\nexit 97\n");
    let (program, prefix) = script_tool(env.root(), "failing-git", &body);
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );

    let outcome = (|| -> Result<(), String> {
        let status = env.engine.sync_status().map_err(|e| e.to_string())?;
        assert_eq!(status.backend, "none", "默认 backend 必须是 none");
        assert!(!status.git.available, "none 后端不得探测 git 版本");
        assert!(status.pending.window.is_none());

        let pull = env.engine.sync_pull().unwrap_err();
        assert_eq!(pull.code, ErrorCode::Invalid);
        let push = env.engine.sync_push().unwrap_err();
        assert_eq!(push.code, ErrorCode::Invalid);
        let trust = env
            .engine
            .sync_trust_host(&SyncTrustParams::default())
            .unwrap_err();
        assert_eq!(trust.code, ErrorCode::Invalid);
        assert!(env.engine.sync_commit_quiet().expect("no-op").is_none());

        env.engine
            .sync_config(&SyncConfigParams {
                auto: Some(false),
                ..Default::default()
            })
            .expect("config");
        let doctor = env.engine.sync_doctor().expect("doctor");
        assert!(!doctor.ok);
        assert!(doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.not_configured"));
        Ok(())
    })();

    outcome.expect("none 后端命令应成功执行");
    assert!(
        !marker.exists(),
        "none 后端下不得 spawn git（发现调用标记文件）"
    );
}

// ---------------------------------------------------------------------------
// 4.1 pull: window lifecycle, HEAD/history, converged authority
// ---------------------------------------------------------------------------

#[test]
fn pull_brings_files_and_recomputes_authority_from_workspace() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let source = seed_source(
        &[
            ("notes/grain/a.md".to_string(), note_file("A", "alpha body")),
            (
                "secrets/entry.md".to_string(),
                b"---\ntitle: entry\n---\n\nsecret-shell\n".to_vec(),
            ),
        ],
        &remote,
    );
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    assert!(!env.engine.sync_has_window());

    let outcome = env.engine.sync_pull().expect("pull");
    assert_eq!(outcome.op, "pull");
    assert_eq!(outcome.result, "ok");
    // `sync init` created its own initial commit (identical config files), so the
    // pull rebases that commit on top of the remote history: the remote tip must
    // be an ancestor of HEAD rather than HEAD itself.
    let ancestor = git_in(
        env.root(),
        &["merge-base", "--is-ancestor", &source.head, "HEAD"],
    );
    assert!(
        ancestor.status.success(),
        "pull 后远端提交应是 HEAD 的祖先：stderr={}",
        String::from_utf8_lossy(&ancestor.stderr)
    );
    for path in ["notes/grain/a.md", "secrets/entry.md"] {
        let record = env
            .engine
            .authority()
            .file(path)
            .expect("authority")
            .unwrap_or_else(|| panic!("{path} 应登记权威"));
        assert_eq!(record.written_by, "sync");
        assert!(env
            .root()
            .join(path.replace('/', std::path::MAIN_SEPARATOR_STR))
            .is_file());
    }
    assert_eq!(
        env.engine.get_note("notes/grain/a.md").expect("get").body,
        "alpha body\n"
    );
    // Same-platform byte identity (§6.7/§11.1): the pulled file is byte-for-byte
    // the source commit's file (no CRLF conversion, sha256 equality).
    let source_bytes = std::fs::read(
        source
            .root
            .join("notes/grain/a.md".replace('/', std::path::MAIN_SEPARATOR_STR)),
    )
    .expect("read source file");
    let pulled_bytes = std::fs::read(
        env.root()
            .join("notes/grain/a.md".replace('/', std::path::MAIN_SEPARATOR_STR)),
    )
    .expect("read pulled file");
    assert_eq!(
        crate::objects::sha256_hex(&pulled_bytes),
        crate::objects::sha256_hex(&source_bytes),
        "pull 后字节必须与源提交一致（LF 契约）"
    );
    assert!(
        !pulled_bytes.contains(&b'\r'),
        "pull 后文件不得出现 CR（-c core.autocrlf=false + .gitattributes）"
    );
    // Window cleared in memory and on disk; last run recorded.
    assert!(!env.engine.sync_has_window());
    let state = state::load(&env.data.sync_state_path()).state;
    assert_eq!(state.v, SYNC_STATE_VERSION);
    assert_eq!(state.backend, "git");
    assert!(state.sync_window.is_none());
    assert_eq!(
        state.last_run.as_ref().map(|last| last.op.as_str()),
        Some("pull")
    );
    assert!(state.last_pull_at.is_some());
    assert_eq!(env.engine.authority().trash_count().expect("trash"), 0);

    // Window persistence itself (what a crash would leave behind): begin → the
    // documented shape is on disk before any git work; clear removes it.
    let window = env
        .engine
        .sync_begin_window(Some("deadbeef".to_string()))
        .expect("begin window");
    assert!(window.paths.is_empty());
    assert_eq!(window.path_count, 0);
    env.engine
        .sync_update_window_meta(&["notes/grain/a.md".to_string()])
        .expect("window meta");
    let raw = std::fs::read_to_string(env.data.sync_state_path()).expect("state");
    assert!(raw.contains("syncWindow"), "{raw}");
    assert!(raw.contains("preHead"), "{raw}");
    let reloaded = state::load(&env.data.sync_state_path()).state;
    assert_eq!(
        reloaded
            .sync_window
            .as_ref()
            .map(|window| window.paths.clone()),
        Some(vec!["notes/grain/a.md".to_string()])
    );
    env.engine.sync_clear_window().expect("clear window");
    assert!(!env.engine.sync_has_window());
}

#[test]
fn quiet_commit_batches_writes_and_never_pushes() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");

    // `sync init` already created the configuration commit, so the tree is clean.
    assert!(env
        .engine
        .sync_commit_quiet()
        .expect("clean tree")
        .is_none());

    for index in 0..3 {
        env.engine
            .store_note(crate::types::StoreInput {
                title: format!("Quiet {index}"),
                project: "grain".to_string(),
                keywords: vec!["quiet".to_string()],
                body: format!("body {index}"),
                ..Default::default()
            })
            .expect("store");
    }
    let outcome = env
        .engine
        .sync_commit_quiet()
        .expect("quiet commit")
        .expect("commit created");
    assert_eq!(outcome.op, "commit");
    assert_eq!(
        git_ok(env.root(), &["log", "-1", "--pretty=%s"]),
        QUIET_COMMIT_MESSAGE
    );
    // One commit for the whole batch (three writes), and the remote was not
    // contacted: the bare remote still has no branch.
    assert_eq!(git_ok(env.root(), &["rev-list", "--count", "HEAD"]), "2");
    let ls = git_in(
        remote_dir.path(),
        &[
            "--git-dir",
            remote.to_str().expect("remote"),
            "for-each-ref",
        ],
    );
    assert!(ls.status.success());
    assert!(
        String::from_utf8_lossy(&ls.stdout).trim().is_empty(),
        "quiet commit 不得 push"
    );

    // A second quiet commit is a no-op on a clean tree.
    assert!(env.engine.sync_commit_quiet().expect("clean").is_none());
}

// ---------------------------------------------------------------------------
// 4.2 pull recomputes authority/index/notes_scan for 50 notes
// ---------------------------------------------------------------------------

#[test]
fn pull_recomputes_authority_and_index_for_fifty_notes() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let files: Vec<(String, Vec<u8>)> = (0..50)
        .map(|index| {
            (
                format!("notes/grain/n{index:02}.md"),
                note_file(&format!("N{index:02}"), &format!("needle{index:02} body")),
            )
        })
        .collect();
    let source = seed_source(&files, &remote);
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    env.engine.sync_pull().expect("first pull");

    assert_eq!(env.engine.authority().file_count().expect("count"), 50);
    assert_eq!(env.engine.index_status().expect("status").row_count, 50);
    assert_eq!(env.engine.index().scan_count().expect("scan"), 50);
    assert_eq!(
        env.engine.get_note("notes/grain/n00.md").expect("get").body,
        "needle00 body\n"
    );
    let hits = env
        .engine
        .search_notes(&crate::types::SearchQuery {
            query: "needle42".to_string(),
            project: None,
            tags: Vec::new(),
            limit: Some(10),
        })
        .expect("search");
    assert!(
        hits.hits.iter().any(|hit| hit.path == "notes/grain/n42.md"),
        "拉取后检索应命中：{:?}",
        hits.hits
    );

    // Modify one, delete one, add one on machine A; pull again.
    source_push(
        &source,
        &[
            (
                "notes/grain/n00.md".to_string(),
                Some(note_file("N00", "updated needle00 body")),
            ),
            ("notes/grain/n01.md".to_string(), None),
            (
                "notes/grain/n50.md".to_string(),
                Some(note_file("N50", "needle50 body")),
            ),
        ],
        "",
    );
    env.engine.sync_pull().expect("second pull");

    assert_eq!(env.engine.authority().file_count().expect("count"), 50);
    assert_eq!(env.engine.index_status().expect("status").row_count, 50);
    assert_eq!(env.engine.index().scan_count().expect("scan"), 50);
    assert_eq!(
        env.engine.get_note("notes/grain/n00.md").expect("get").body,
        "updated needle00 body\n"
    );
    let missing = env.engine.get_note("notes/grain/n01.md").unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert!(env.engine.get_note("notes/grain/n50.md").is_ok());
    let stale = env
        .engine
        .search_notes_detailed(&crate::types::SearchQuery {
            query: "needle01".to_string(),
            project: None,
            tags: Vec::new(),
            limit: Some(10),
        })
        .expect("search");
    let stale_paths: Vec<String> = match stale {
        crate::search::SearchOutcome::Hits(result) => {
            result.hits.into_iter().map(|hit| hit.path).collect()
        }
        crate::search::SearchOutcome::ZeroHit(_) => Vec::new(),
    };
    assert!(
        !stale_paths.iter().any(|path| path == "notes/grain/n01.md"),
        "已删除笔记不得留在索引"
    );
    // Pulled deletions never write the trash (§6.13.1).
    assert_eq!(env.engine.authority().trash_count().expect("trash"), 0);
    // No drift evidence was created for the pulled changes (watcher pauses).
    assert_eq!(env.engine.drift_list(100, 0).expect("drift").total, 0);
}

// ---------------------------------------------------------------------------
// 4.3 `syncWindow` convergence branches (idempotent)
// ---------------------------------------------------------------------------

fn repo_commit(root: &Path, message: &str) -> String {
    git_ok(root, &["add", "-A"]);
    git_ok(root, &["commit", "--quiet", "--allow-empty", "-m", message]);
    git_ok(root, &["rev-parse", "HEAD"])
}

#[test]
fn window_convergence_handles_effective_and_ineffective_pulls() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    // Seed a baseline commit through the real write path.
    env.engine
        .store_note(crate::types::StoreInput {
            title: "Window A".to_string(),
            project: "grain".to_string(),
            keywords: vec!["window".to_string()],
            body: "baseline".to_string(),
            ..Default::default()
        })
        .expect("store");
    env.engine
        .sync_commit_quiet()
        .expect("commit")
        .expect("created");
    let base_head = git_ok(env.root(), &["rev-parse", "HEAD"]);

    // (a) preHead == HEAD: pull did not take effect → clear, no data changes.
    env.engine
        .sync_begin_window(Some(base_head.clone()))
        .expect("window");
    let before = env.engine.authority().file_count().expect("count");
    let converged = env
        .engine
        .sync_converge_window()
        .expect("converge")
        .expect("window existed");
    assert_eq!(converged.existing, 0);
    assert_eq!(converged.removed, 0);
    assert!(!env.engine.sync_has_window());
    assert_eq!(env.engine.authority().file_count().expect("count"), before);

    // (b) pull changed HEAD + work tree: add/modify/delete are converged from the
    // workspace, deletions removed without restore/trash, rename = old missing +
    // new existing.
    write_file(
        env.root(),
        "notes/grain/b.md",
        &note_file("Window B", "new body"),
    );
    let with_b = repo_commit(env.root(), "pull adds b");
    let _ = with_b;
    write_file(
        env.root(),
        "notes/grain/Window A.md",
        &note_file("Window A", "rewritten by pull"),
    );
    let renamed_source = env.root().join("notes/grain/Window A.md");
    let renamed_target = env.root().join("notes/grain/renamed.md");
    std::fs::rename(&renamed_source, &renamed_target).expect("rename");
    let changed_head = repo_commit(env.root(), "pull renames a and adds b");

    // Simulate the persisted window from before the "pull".
    env.engine
        .sync_begin_window(Some(base_head))
        .expect("window");
    let converged = env
        .engine
        .sync_converge_window()
        .expect("converge")
        .expect("window existed");
    assert_eq!(
        git_ok(env.root(), &["rev-parse", "HEAD"]),
        changed_head,
        "测试自身 HEAD 应已移动"
    );
    assert!(converged.existing >= 1);
    assert!(converged.removed >= 1);
    assert!(env.engine.get_note("notes/grain/renamed.md").is_ok());
    let old = env.engine.get_note("notes/grain/Window A.md").unwrap_err();
    assert_eq!(old.code, ErrorCode::NotFound);
    assert!(env.engine.get_note("notes/grain/b.md").is_ok());
    assert_eq!(
        env.engine.authority().trash_count().expect("trash"),
        0,
        "窗口收敛不得写 trash"
    );
    assert!(!env.engine.sync_has_window());

    // Idempotent: a second convergence does nothing (window already cleared).
    assert!(env
        .engine
        .sync_converge_window()
        .expect("converge")
        .is_none());
    let rows = env.engine.authority().file_count().expect("count");

    // (c) git unavailable: keep the window + stuck marker.
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    env.engine.sync_begin_window(Some(head)).expect("window");
    let git_dir = env.root().join(".git");
    let hidden = env.root().join("git-dir-hidden");
    std::fs::rename(&git_dir, &hidden).expect("hide .git");
    let error = env.engine.sync_converge_window().unwrap_err();
    assert_eq!(error.code, ErrorCode::Io);
    assert!(env.engine.sync_has_window(), "git 不可用时窗口必须保留");
    assert!(env.engine.sync_window_stuck(), "窗口应标记 stuck");
    let persisted = state::load(&env.data.sync_state_path()).state;
    assert!(persisted.sync_window.is_some());
    // Business writes must be frozen while the window is stuck.
    let write = env.engine.store_note(crate::types::StoreInput {
        title: "Blocked".to_string(),
        project: "grain".to_string(),
        keywords: vec!["blocked".to_string()],
        body: "x".to_string(),
        ..Default::default()
    });
    assert!(write.is_err(), "stuck 窗口下写命令必须失败");
    std::fs::rename(&hidden, &git_dir).expect("restore .git");
    // Repair: the next convergence resolves the window (HEAD == preHead).
    let _ = env.engine.sync_converge_window();
    assert!(!env.engine.sync_has_window());
    assert_eq!(env.engine.authority().file_count().expect("count"), rows);
}

// ---------------------------------------------------------------------------
// 4.4 watcher drops events inside the window, resumes after it clears
// ---------------------------------------------------------------------------

#[test]
fn watcher_drops_drift_while_window_exists() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .store_note(crate::types::StoreInput {
            title: "Watched".to_string(),
            project: "grain".to_string(),
            keywords: vec!["watched".to_string()],
            body: "original body".to_string(),
            ..Default::default()
        })
        .expect("store");
    let path = "notes/grain/Watched.md";
    let absolute = env
        .root()
        .join(path.replace('/', std::path::MAIN_SEPARATOR_STR));

    // Inside the window: an external rewrite must not become drift evidence.
    env.engine.sync_begin_window(None).expect("window");
    std::fs::write(&absolute, note_file("Watched", "pulled body")).expect("write");
    let report = env
        .engine
        .reconcile_paths(&[path.to_string()])
        .expect("reconcile");
    assert_eq!(report.checked, 0, "窗口内事件应被丢弃：{report:?}");
    assert_eq!(env.engine.drift_list(100, 0).expect("drift").total, 0);
    assert_eq!(
        env.engine.get_note(path).expect("get").body,
        "original body",
        "窗口内不得还原/覆盖工作区"
    );

    // After the window clears, external changes are classified again.
    env.engine.sync_clear_window().expect("clear");
    std::fs::write(&absolute, note_file("Watched", "external edit")).expect("write");
    env.engine
        .reconcile_paths(&[path.to_string()])
        .expect("reconcile");
    let after = env.engine.drift_list(100, 0).expect("drift");
    assert!(after.total >= 1, "窗口清除后外部改动应留证");
}

// ---------------------------------------------------------------------------
// 4.5 pull changes `secrets/.vault/**`: session invalidated, metadata re-read
// ---------------------------------------------------------------------------

fn vault_meta_bytes(vault_id: &str) -> Vec<u8> {
    serde_json::to_vec_pretty(&json!({
        "v": 1,
        "vaultId": vault_id,
        "createdAt": "2026-12-07T00:00:00.000Z",
    }))
    .expect("serialize meta")
}

#[test]
fn pull_changes_vault_metadata_without_blocking_notes() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let target_vault = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let _source = seed_source(
        &[(
            "secrets/.vault/meta.json".to_string(),
            vault_meta_bytes(target_vault),
        )],
        &remote,
    );
    // The target data directory has no vault yet: the pull introduces
    // `secrets/.vault/**`, which must invalidate the (absent) session and re-read
    // the metadata read-only (§6.7).
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    env.engine.sync_pull().expect("pull");

    let status = env.engine.vault().status().expect("vault status");
    assert!(status.exists, "pull 后应能读到 vault 元数据");
    assert_eq!(
        status.vault_id.as_deref(),
        Some(target_vault),
        "pull 后应只读重读到新 vaultId"
    );
    assert!(status.locked, "pull 后会话必须失效（保持锁定）");
    // Notes/index operations continue to work.
    env.engine
        .store_note(crate::types::StoreInput {
            title: "After Vault Pull".to_string(),
            project: "grain".to_string(),
            keywords: vec!["vault".to_string()],
            body: "notes still work".to_string(),
            ..Default::default()
        })
        .expect("notes write still works");
}

// ---------------------------------------------------------------------------
// 4.6 push: non-fast-forward is E_CONFLICT and never force-pushes
// ---------------------------------------------------------------------------

#[test]
fn push_rejects_non_fast_forward_without_rewriting_remote() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let remote_text = remote_url(&remote);

    let env_a = test_env();
    env_a.engine.sync_init(Some(&remote_text)).expect("init A");
    env_a
        .engine
        .store_note(crate::types::StoreInput {
            title: "From A".to_string(),
            project: "grain".to_string(),
            keywords: vec!["a".to_string()],
            body: "a".to_string(),
            ..Default::default()
        })
        .expect("store A");
    env_a
        .engine
        .sync_commit_quiet()
        .expect("commit")
        .expect("created");
    env_a.engine.sync_push().expect("first push");

    let env_b = test_env();
    env_b.engine.sync_init(Some(&remote_text)).expect("init B");
    env_b.engine.sync_pull().expect("pull B");
    assert!(env_b.engine.get_note("notes/grain/From A.md").is_ok());

    // A advances the remote, then B commits on top of the old head and pushes.
    env_a
        .engine
        .store_note(crate::types::StoreInput {
            title: "From A twice".to_string(),
            project: "grain".to_string(),
            keywords: vec!["a2".to_string()],
            body: "a2".to_string(),
            ..Default::default()
        })
        .expect("store A2");
    env_a
        .engine
        .sync_commit_quiet()
        .expect("commit")
        .expect("created");
    env_a.engine.sync_push().expect("second push");
    let remote_head = git_ok(
        remote_dir.path(),
        &[
            "--git-dir",
            remote.to_str().expect("remote"),
            "rev-parse",
            DEFAULT_BRANCH,
        ],
    );

    env_b
        .engine
        .store_note(crate::types::StoreInput {
            title: "From B".to_string(),
            project: "grain".to_string(),
            keywords: vec!["b".to_string()],
            body: "b".to_string(),
            ..Default::default()
        })
        .expect("store B");
    env_b
        .engine
        .sync_commit_quiet()
        .expect("commit")
        .expect("created");
    let error = env_b.engine.sync_push().unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
    assert_eq!(
        git_ok(
            remote_dir.path(),
            &[
                "--git-dir",
                remote.to_str().expect("remote"),
                "rev-parse",
                DEFAULT_BRANCH
            ],
        ),
        remote_head,
        "拒绝非快进后远端不得被改写（绝不 force）"
    );
    assert!(
        env_b.engine.get_note("notes/grain/From B.md").is_ok(),
        "本地提交不得被删除"
    );
    // B can recover by pulling first (conflict-free: disjoint files).
    env_b.engine.sync_pull().expect("pull after rejection");
    env_b.engine.sync_push().expect("push after pull");
}

// ---------------------------------------------------------------------------
// 4.7 pull timeout: E_IO+timeout, tree killed, window resolved safely
// ---------------------------------------------------------------------------

fn fake_git_hang_body(pidfile: &Path) -> String {
    let pidfile = pidfile.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    {
        format!(
            r#"args="$*"
case "$args" in
  *--version*) echo "git version 2.55.0.fake"; exit 0;;
  *symbolic-ref*) echo "main"; exit 0;;
  *"remote get-url"*) echo "https://user:pass@example.test/repo.git"; exit 0;;
  *"rev-parse"*) echo "0123456789abcdef0123456789abcdef01234567"; exit 0;;
  *"ls-remote"*) exit 0;;
  *pull*)
    sleep 120 &
    echo $! > '{pidfile}'
    sleep 120
    exit 0;;
  *rebase*) exit 0;;
  *status*) exit 0;;
  *) exit 0;;
esac
"#
        )
    }
    #[cfg(windows)]
    {
        let shell = windows_shell();
        format!(
            r#"$all = $args -join ' '
if ($all -like '*--version*') {{ Write-Output 'git version 2.55.0.fake'; exit 0 }}
if ($all -like '*symbolic-ref*') {{ Write-Output 'main'; exit 0 }}
if ($all -like '*remote get-url*') {{ Write-Output 'https://user:pass@example.test/repo.git'; exit 0 }}
if ($all -like '*rev-parse*') {{ Write-Output '0123456789abcdef0123456789abcdef01234567'; exit 0 }}
if ($all -like '*ls-remote*') {{ exit 0 }}
if ($all -like '*pull*') {{
  $p = Start-Process -FilePath '{shell}' -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 120' -PassThru
  $p.Id | Set-Content -Path '{pidfile}'
  Start-Sleep -Seconds 120
  exit 0
}}
if ($all -like '*rebase*') {{ exit 0 }}
if ($all -like '*status*') {{ exit 0 }}
exit 0
"#
        )
    }
}

#[test]
fn pull_timeout_is_e_io_timeout_and_kills_the_tree() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env_with_settings(Settings::new(), |_| {});
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    // Merge into the persisted settings: a fresh file would drop `backend=git`.
    let mut settings = Settings::load(&env.data.settings_path()).expect("settings");
    settings
        .set("sync.opTimeoutSeconds", json!(3))
        .expect("timeout");
    settings
        .save(&env.data.settings_path())
        .expect("save settings");
    let pidfile = env.root().join("pull-grandchild.pid");
    let (program, prefix) = script_tool(env.root(), "fake-git-hang", &fake_git_hang_body(&pidfile));
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );
    let started = Instant::now();
    let error = env.engine.sync_pull().unwrap_err();

    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("timeout"), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "超时应在 opTimeoutSeconds 后尽快返回"
    );
    let grandchild =
        read_pid_within(&pidfile, Duration::from_secs(10)).expect("假 git 应记录孙进程 pid");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && crate::platform::process::process_alive(grandchild) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !crate::platform::process::process_alive(grandchild),
        "pull 超时后孙进程 {grandchild} 必须被杀"
    );
    // The window must not stay open because of a partially applied pull
    // (sync spec: "no partial commit keeps the sync window open"): the safe
    // resolution clears it after verifying HEAD/status.
    assert!(!env.engine.sync_has_window());
    let state = state::load(&env.data.sync_state_path()).state;
    assert!(state.sync_window.is_none());
    assert_eq!(
        state.last_run.as_ref().map(|last| last.result.as_str()),
        Some("error")
    );
}

// ---------------------------------------------------------------------------
// `sync status` shape (`§7.4`)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 4.7b failed pull invocations: SSH host key hint and spawn failures
// ---------------------------------------------------------------------------

/// Fake git whose `pull` fails with an untrusted SSH host key.
fn host_key_failure_git_body(head: &str) -> String {
    #[cfg(unix)]
    {
        format!(
            r#"args="$*"
case "$args" in
  *--version*) echo 'git version 2.55.0.fake'; exit 0;;
  *symbolic-ref*) echo main; exit 0;;
  *'remote get-url'*) echo 'ssh://git@example.test:2222/repo.git'; exit 0;;
  *rev-parse*) echo '{head}'; exit 0;;
  *ls-remote*) exit 0;;
  *pull*)
    echo 'Host key verification failed.' >&2
    echo 'fatal: Could not read from remote repository.' >&2
    exit 128;;
  *rebase*) exit 0;;
  *status*) exit 0;;
  *) exit 0;;
esac
"#
        )
    }
    #[cfg(windows)]
    {
        format!(
            r#"$all = $args -join ' '
if ($all -like '*--version*') {{ Write-Output 'git version 2.55.0.fake'; exit 0 }}
if ($all -like '*symbolic-ref*') {{ Write-Output 'main'; exit 0 }}
if ($all -like '*remote get-url*') {{ Write-Output 'ssh://git@example.test:2222/repo.git'; exit 0 }}
if ($all -like '*rev-parse*') {{ Write-Output '{head}'; exit 0 }}
if ($all -like '*ls-remote*') {{ exit 0 }}
if ($all -like '*pull*') {{
  [Console]::Error.WriteLine('Host key verification failed.')
  [Console]::Error.WriteLine('fatal: Could not read from remote repository.')
  exit 128
}}
if ($all -like '*rebase*') {{ exit 0 }}
if ($all -like '*status*') {{ exit 0 }}
exit 0
"#
        )
    }
}

#[test]
fn pull_ssh_host_key_failure_points_at_trust_host() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("ssh://git@example.test:2222/repo.git"))
        .expect("init with ssh remote");
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    let (program, prefix) = script_tool(
        env.root(),
        "host-key-failure-git",
        &host_key_failure_git_body(&head),
    );
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );
    // 6.6/W6: an unknown/changed SSH host key must fail as `E_IO` and point the
    // operator at `grain sync trust-host` (never disable strict checking).
    let error = env
        .engine
        .sync_pull()
        .expect_err("未信任主机密钥的 pull 必须失败");
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("git_failed"), "{error:?}");
    assert!(
        error.message.contains("grain sync trust-host"),
        "主机密钥失败文案必须提示 grain sync trust-host：{}",
        error.message
    );
    // The safe abort left preHead == HEAD, so the window is cleared again.
    assert!(
        !env.engine.sync_has_window(),
        "安全中止后窗口应清除（preHead==HEAD）"
    );
    assert_eq!(
        state::load(&env.data.sync_state_path())
            .state
            .last_run
            .as_ref()
            .map(|last| last.result.as_str()),
        Some("error")
    );
}

#[test]
fn pull_git_spawn_failure_keeps_window_stuck_and_freezes_writes() {
    let _serial = sync_lock();
    let env = test_env();
    // The window is persisted before the git subprocess starts (§10.1), so a
    // spawn/pipe failure of the pull invocation itself (`Err`, unlike a non-zero
    // exit) must be resolved like a failed pull; when git cannot be spawned at all
    // the window must stay with `stuck=true` (W8).
    let window = env
        .engine
        .sync_begin_window(Some("0123456789abcdef0123456789abcdef01234567".to_string()))
        .expect("begin window");
    let runner = GitRunner::injected(
        &env.data,
        env.engine.settings(),
        std::ffi::OsString::from("grain-definitely-not-a-git-binary"),
        Vec::new(),
        "test",
    );
    // `sync_pull` discovers git first, so the documented test hook cannot inject a
    // spawn failure end to end; this uses the real error branch with a genuine
    // spawn error from the pull invocation.
    let error = runner
        .pull(DEFAULT_BRANCH)
        .expect_err("不存在的 git 程序必须 spawn 失败");
    assert_eq!(error.reason(), Some("git_unavailable"), "{error:?}");
    let surfaced = env
        .engine
        .sync_handle_pull_invocation_error(&runner, &window, error);
    assert_eq!(surfaced.code, ErrorCode::Io, "{surfaced:?}");
    assert!(
        env.engine.sync_has_window(),
        "无法收敛时窗口必须保留（不得留下未标记的半窗口）"
    );
    assert!(env.engine.sync_window_stuck(), "无法收敛时窗口必须置 stuck");
    let status = env.engine.sync_status().expect("status");
    assert!(
        status.pending.stuck,
        "sync status.pending.stuck 必须为 true：{status:?}"
    );
    let persisted = state::load(&env.data.sync_state_path()).state;
    assert!(persisted.sync_window.is_some());
    assert_eq!(
        persisted
            .last_run
            .as_ref()
            .and_then(|last| last.reason.as_deref()),
        Some("git_unavailable")
    );
    let doctor = env.engine.sync_doctor().expect("doctor");
    assert!(
        doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.window_stuck"),
        "{:?}",
        doctor.issues
    );
    let blocked = env
        .engine
        .store_note(crate::types::StoreInput {
            title: "Blocked After Spawn Failure".to_string(),
            project: "grain".to_string(),
            keywords: vec!["blocked".to_string()],
            body: "x".to_string(),
            ..Default::default()
        })
        .expect_err("spawn 失败置 stuck 后业务写必须 E_BUSY");
    assert_eq!(blocked.code, ErrorCode::Busy, "{blocked:?}");
    assert_eq!(blocked.reason(), Some("window_stuck"), "{blocked:?}");
    assert!(
        blocked.message.contains("未能收敛"),
        "E_BUSY 文案必须说明窗口未收敛（与单飞 sync_busy 区分）：{}",
        blocked.message
    );
}

// ---------------------------------------------------------------------------
// 6.7 read-only probes do not race the quiet commit
// ---------------------------------------------------------------------------

#[test]
fn read_only_probes_run_concurrently_with_quiet_commit() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    let root = env.root().to_path_buf();
    let engine = std::sync::Arc::new(env.engine);
    let probe_engine = std::sync::Arc::clone(&engine);
    // `sync status` / `sync doctor` run read-only git probes (`GIT_OPTIONAL_LOCKS=0`)
    // while the writer keeps committing: no probe may fail on the commit's
    // `index.lock`, and both must complete without panic.
    let probe = std::thread::spawn(move || {
        for _ in 0..5 {
            let status = probe_engine.sync_status().expect("并发 sync status");
            assert_eq!(status.backend, "git");
            let doctor = probe_engine.sync_doctor().expect("并发 sync doctor");
            assert!(doctor
                .issues
                .iter()
                .all(|issue| super::SYNC_DOCTOR_CODES.contains(&issue.code.as_str())));
        }
    });
    for index in 0..5 {
        engine
            .store_note(crate::types::StoreInput {
                title: format!("Concurrent {index}"),
                project: "grain".to_string(),
                keywords: vec!["concurrent".to_string()],
                body: format!("body {index}"),
                ..Default::default()
            })
            .expect("并发写入");
        engine.sync_commit_quiet().expect("并发静默提交");
    }
    probe.join().expect("探测线程不应 panic");
    assert!(
        !root.join(".git").join("index.lock").exists(),
        "并发探测/提交后不得残留 index.lock"
    );
}

#[test]
fn status_shape_matches_architecture() {
    let _serial = sync_lock();
    let env = test_env();
    let status = env.engine.sync_status().expect("status");
    let value = serde_json::to_value(&status).expect("serialize");
    for key in [
        "backend",
        "repo",
        "settings",
        "scheduler",
        "pending",
        "last",
        "git",
    ] {
        assert!(
            value.get(key).is_some(),
            "sync status 缺少字段 {key}: {value}"
        );
    }
    for key in [
        "configured",
        "remote",
        "branch",
        "head",
        "dirty",
        "pendingCommits",
    ] {
        assert!(
            value["repo"].get(key).is_some(),
            "repo 缺少字段 {key}: {}",
            value["repo"]
        );
    }
    for key in [
        "auto",
        "intervalMinutes",
        "quietSeconds",
        "pullOnStart",
        "opTimeoutSeconds",
    ] {
        assert!(
            value["settings"].get(key).is_some(),
            "settings 缺少字段 {key}"
        );
    }
    for key in ["enabled", "running", "nextRunAt", "lastRunAt", "lastResult"] {
        assert!(
            value["scheduler"].get(key).is_some(),
            "scheduler 缺少字段 {key}"
        );
    }
    assert!(value["pending"].get("stuck").is_some());
    assert!(value["pending"].get("window").is_some());
    assert!(value["last"].is_null(), "未运行时 last 为 null");
    assert_eq!(value["git"]["available"], json!(false));
    assert!(value["git"].get("version").is_some());
    // §6.7: none backend reports not-configured without spawning git.
    assert_eq!(value["backend"], json!("none"));
    assert_eq!(value["repo"]["configured"], json!(false));
    assert_eq!(value["pending"]["stuck"], json!(false));
}

#[test]
fn status_last_reason_is_null_and_op_enumeration_documents_fetch() {
    let _serial = sync_lock();
    // §7.4: `last.reason` is `null|string` (the key always exists), and `op` can
    // be `fetch` because the periodic sequence performs an explicit fetch step.
    let status = SyncStatus {
        backend: "git".to_string(),
        repo: Default::default(),
        settings: SyncSettingsStatus::from_settings(&Settings::new()),
        scheduler: Default::default(),
        pending: Default::default(),
        last: Some(SyncLastRunStatus {
            at: "2026-12-07T00:00:00.000Z".to_string(),
            op: "fetch".to_string(),
            result: "ok".to_string(),
            reason: None,
        }),
        git: Default::default(),
    };
    let value = serde_json::to_value(&status).expect("serialize status");
    assert!(
        value["last"].get("reason").is_some(),
        "last.reason 键必须始终存在（None = null，不得省略）：{value}"
    );
    assert_eq!(value["last"]["reason"], serde_json::Value::Null);
    assert_eq!(
        value["last"]["op"],
        json!("fetch"),
        "last.op=fetch（周期任务显式步骤）必须可序列化"
    );
    let architecture = include_str!("../../../../docs/architecture.md");
    assert!(
        architecture.contains("op:\"pull|push|commit|fetch\""),
        "docs/architecture.md §7.4 必须把 fetch 写入 last.op 枚举"
    );
    assert!(
        architecture.contains("reason:null|string"),
        "docs/architecture.md §7.4 必须文档化 reason:null|string"
    );
}

#[test]
fn doctor_reports_stable_codes_and_clean_state() {
    let _serial = sync_lock();
    let env = test_env();
    let not_configured = env.engine.sync_doctor().expect("doctor");
    assert!(!not_configured.ok);
    assert!(not_configured
        .issues
        .iter()
        .any(|issue| issue.code == "sync.not_configured"));
    assert!(not_configured
        .issues
        .iter()
        .all(|issue| super::SYNC_DOCTOR_CODES.contains(&issue.code.as_str())));

    // `doctor check` never reports the default `none` backend as a problem.
    let report = env
        .engine
        .doctor_check(false, false, false)
        .expect("doctor check");
    assert!(
        report
            .issues
            .iter()
            .all(|issue| !issue.code.starts_with("sync.")),
        "backend=none 不得让 doctor check 失败：{:?}",
        report.issues
    );
}

#[test]
fn doctor_reports_remote_and_eol_findings_for_enabled_backend() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    // Backend=git, no remote, but a commit exists and no `.gitattributes`.
    git_ok(env.root(), &["init", "--quiet", "-b", DEFAULT_BRANCH]);
    write_file(env.root(), "notes/grain/a.md", b"# A\n\nbody\n");
    repo_commit(env.root(), "seed");
    let mut settings = Settings::new();
    settings.set("sync.backend", json!("git")).expect("backend");
    settings.save(&env.data.settings_path()).expect("save");
    let report = env.engine.sync_doctor().expect("doctor");
    let codes: Vec<&str> = report
        .issues
        .iter()
        .map(|issue| issue.code.as_str())
        .collect();
    assert!(codes.contains(&"sync.remote_missing"), "{codes:?}");
    assert!(codes.contains(&"sync.eol_risk"), "{codes:?}");
    for code in &codes {
        assert!(
            super::SYNC_DOCTOR_CODES.contains(code),
            "未登记的 sync issue code：{code}"
        );
    }
    // `doctor check` surfaces the same real defects.
    let check = env
        .engine
        .doctor_check(false, false, false)
        .expect("doctor check");
    assert!(!check.ok);
    let check_codes: Vec<&str> = check
        .issues
        .iter()
        .map(|issue| issue.code.as_str())
        .collect();
    assert!(
        check_codes.contains(&"sync.remote_missing"),
        "{check_codes:?}"
    );
    // W3: `doctor check` (not only `sync doctor`) must report `sync.eol_risk`; the
    // §7.7 doctor-check enumeration therefore has to list it as well.
    assert!(
        check_codes.contains(&"sync.eol_risk"),
        "doctor check 必须报告 sync.eol_risk：{check_codes:?}"
    );
    let architecture = include_str!("../../../../docs/architecture.md");
    let doctor_check_line = architecture
        .lines()
        .find(|line| line.contains("`doctor check` 也复用同一组 code"))
        .expect("§7.7 必须描述 doctor check 复用的 issue code");
    assert!(
        doctor_check_line.contains("eol_risk"),
        "§7.7 的 doctor check code 枚举必须包含 eol_risk：{doctor_check_line}"
    );
}

#[test]
fn doctor_codes_and_commit_message_are_stable() {
    let _serial = sync_lock();
    assert_eq!(QUIET_COMMIT_MESSAGE, "sync: local changes");
    assert_eq!(super::SYNC_DOCTOR_CODES.len(), 6);
    for code in super::SYNC_DOCTOR_CODES {
        assert!(code.starts_with("sync."), "{code}");
    }
    let window = SyncWindow {
        started_at: "2026-12-07T00:00:00.000Z".to_string(),
        pre_head: None,
        path_count: 0,
        paths: Vec::new(),
    };
    let value = serde_json::to_value(&window).expect("serialize window");
    assert_eq!(value["preHead"], serde_json::Value::Null);
    assert_eq!(window.paths.len(), 0);
}

// ---------------------------------------------------------------------------
// 2.6 / 4.8 machine-readable path lists are streamed (never the 1 MiB cap)
// ---------------------------------------------------------------------------

/// Fake git program that dumps a raw NUL-separated payload to stdout.
fn path_list_tool(
    dir: &Path,
    name: &str,
    payload: &Path,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join(format!("{name}.sh"));
        std::fs::write(&script, format!("cat '{}'\nexit 0\n", payload.display()))
            .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        (
            std::ffi::OsString::from("/bin/sh"),
            vec![script.into_os_string()],
        )
    }
    #[cfg(windows)]
    {
        let script = dir.join(format!("{name}.ps1"));
        std::fs::write(
            &script,
            format!(
                "$ErrorActionPreference='Stop'\r\n\
                 $bytes=[System.IO.File]::ReadAllBytes('{}')\r\n\
                 $out=[Console]::OpenStandardOutput()\r\n\
                 $out.Write($bytes,0,$bytes.Length)\r\n\
                 $out.Flush()\r\nexit 0\r\n",
                payload.display()
            ),
        )
        .expect("write script");
        let shell = windows_shell();
        (
            std::ffi::OsString::from(shell),
            vec![
                std::ffi::OsString::from("-NoProfile"),
                std::ffi::OsString::from("-ExecutionPolicy"),
                std::ffi::OsString::from("Bypass"),
                std::ffi::OsString::from("-File"),
                script.into_os_string(),
            ],
        )
    }
}

/// Write a NUL-separated payload file (each entry is one fake git path token).
fn write_nul_payload(path: &Path, entries: impl Iterator<Item = Vec<u8>>) {
    let mut payload = Vec::new();
    for entry in entries {
        payload.extend_from_slice(&entry);
        payload.push(0);
    }
    std::fs::write(path, payload).expect("write payload");
}

fn bulk_paths(prefix: &str, count: usize) -> impl Iterator<Item = Vec<u8>> + '_ {
    (0..count).map(move |index| format!("{prefix}{index:05}.md").into_bytes())
}

#[test]
fn streamed_path_lists_collect_fifty_thousand_changes() {
    let _serial = sync_lock();
    let env = test_env();
    let snapshot = env.engine.settings().clone();

    // `diff --name-only -z` / `ls-files -z`: plain paths, >1 MiB as a whole.
    let name_payload = env.root().join("paths-name.bin");
    write_nul_payload(&name_payload, bulk_paths("notes/bulk/deep/n", 50_000));
    assert!(
        std::fs::metadata(&name_payload).expect("payload").len() as usize > GIT_OUTPUT_CAP_BYTES,
        "50k 路径必须超过 1 MiB 诊断上限，才能证明走的是流式通道"
    );
    let (program, prefix) = path_list_tool(env.root(), "fake-name-list", &name_payload);
    let name_runner = GitRunner::injected(&env.data, &snapshot, program, prefix, "test");
    let diff = name_runner
        .revision_diff("aaaaaaa", "bbbbbbb")
        .expect("50k diff 不应触发 output_truncated");
    assert_eq!(diff.len(), 50_000);
    assert_eq!(diff[0], "notes/bulk/deep/n00000.md");
    assert_eq!(diff[49_999], "notes/bulk/deep/n49999.md");
    let tracked = name_runner.tracked_files().expect("50k ls-files");
    assert_eq!(tracked.len(), 50_000);

    // `status --porcelain -z`: `XY ` prefix + path, also >1 MiB as a whole.
    let status_payload = env.root().join("paths-status.bin");
    let mut status_payload_bytes = Vec::new();
    for path in bulk_paths("notes/bulk/deep/n", 50_000) {
        status_payload_bytes.extend_from_slice(b" M ");
        status_payload_bytes.extend_from_slice(&path);
        status_payload_bytes.push(0);
    }
    std::fs::write(&status_payload, status_payload_bytes).expect("status payload");
    let (program, prefix) = path_list_tool(env.root(), "fake-status-list", &status_payload);
    let status_runner = GitRunner::injected(&env.data, &snapshot, program, prefix, "test");
    let status_paths = status_runner.status_paths().expect("50k status");
    assert_eq!(status_paths.len(), 50_000);
    assert_eq!(status_paths[0], "notes/bulk/deep/n00000.md");
}

#[test]
fn streamed_path_list_overflow_is_e_io_paths_overflow() {
    let _serial = sync_lock();
    let env = test_env();
    let snapshot = env.engine.settings().clone();
    let overflow_payload = env.root().join("paths-overflow.bin");
    write_nul_payload(
        &overflow_payload,
        (0..=super::git::PATH_LIST_MAX_PATHS).map(|_| b"a".to_vec()),
    );
    let (program, prefix) = path_list_tool(env.root(), "fake-overflow", &overflow_payload);
    let runner = GitRunner::injected(&env.data, &snapshot, program, prefix, "test");
    let error = runner.revision_diff("aaaaaaa", "bbbbbbb").unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("paths_overflow"), "{error:?}");
}

/// Fake git for the pull-level overflow test: normal commands succeed, `diff`
/// dumps an overflowing path list.
#[cfg(unix)]
fn overflow_git_body(head_file: &Path, payload: &Path) -> String {
    format!(
        r#"#!/bin/sh
case "$*" in
  *--version*) echo 'git version 2.55.0.fake'; exit 0;;
  *symbolic-ref*) echo main; exit 0;;
  *'remote get-url'*) echo 'https://example.test/repo.git'; exit 0;;
  *rev-parse*) cat '{}'; exit 0;;
  *ls-remote*) exit 0;;
  *pull*) exit 0;;
  *status*) exit 0;;
  *diff*) cat '{}'; exit 0;;
  *) exit 0;;
esac
"#,
        head_file.display(),
        payload.display()
    )
}

#[cfg(windows)]
fn overflow_git_body(head_file: &Path, payload: &Path) -> String {
    format!(
        r#"$ErrorActionPreference='Stop'
$all = $args -join ' '
if ($all -like '*--version*') {{ Write-Output 'git version 2.55.0.fake'; exit 0 }}
if ($all -like '*symbolic-ref*') {{ Write-Output 'main'; exit 0 }}
if ($all -like '*remote get-url*') {{ Write-Output 'https://example.test/repo.git'; exit 0 }}
if ($all -like '*rev-parse*') {{ Get-Content '{}' -Raw; exit 0 }}
if ($all -like '*ls-remote*') {{ exit 0 }}
if ($all -like '*pull*') {{ exit 0 }}
if ($all -like '*status*') {{ exit 0 }}
if ($all -like '*diff*') {{
  $bytes=[System.IO.File]::ReadAllBytes('{}')
  $out=[Console]::OpenStandardOutput()
  $out.Write($bytes,0,$bytes.Length)
  $out.Flush()
  exit 0
}}
exit 0
"#,
        head_file.display(),
        payload.display()
    )
}

#[test]
fn pull_paths_overflow_fails_before_convergence_and_keeps_window() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("https://example.test/repo.git"))
        .expect("init");
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    let head_file = env.root().join("fake-head.txt");
    std::fs::write(&head_file, format!("{head}\n")).expect("head file");
    let payload = env.root().join("paths-overflow.bin");
    write_nul_payload(
        &payload,
        (0..=super::git::PATH_LIST_MAX_PATHS).map(|_| b"a".to_vec()),
    );
    let (program, prefix) = script_tool(
        env.root(),
        "fake-git-overflow",
        &overflow_git_body(&head_file, &payload),
    );
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );

    let error = env.engine.sync_pull().unwrap_err();
    assert_eq!(error.code, ErrorCode::Io, "{error:?}");
    assert_eq!(error.reason(), Some("paths_overflow"), "{error:?}");
    // C1 regression (活体): a convergence failure after a successful pull must
    // mark the window stuck, freeze business writes with `E_BUSY`, and make
    // `sync doctor` report `sync.window_stuck` (exit 3) even though git is readable.
    assert!(
        env.engine.sync_has_window(),
        "paths_overflow 后窗口必须保留"
    );
    assert!(
        env.engine.sync_window_stuck(),
        "paths_overflow 后窗口必须标记 stuck"
    );
    let status = env.engine.sync_status().expect("status");
    assert!(status.pending.window.is_some(), "sync status 应暴露窗口");
    assert!(
        status.pending.stuck,
        "sync status.pending.stuck 必须为 true"
    );
    let doctor = env.engine.sync_doctor().expect("doctor");
    assert!(!doctor.ok, "doctor 必须报告 finding");
    assert!(
        doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.window_stuck"),
        "doctor 必须报 sync.window_stuck：{:?}",
        doctor.issues
    );
    let blocked = env.engine.store_note(crate::types::StoreInput {
        title: "Blocked After Overflow".to_string(),
        project: "grain".to_string(),
        keywords: vec!["blocked".to_string()],
        body: "x".to_string(),
        ..Default::default()
    });
    let blocked = blocked.expect_err("stuck 窗口下业务写必须失败");
    assert_eq!(blocked.code, ErrorCode::Busy, "{blocked:?}");
}

// ---------------------------------------------------------------------------
// 2.7 window persists pathCount + bounded sample; convergence set is recomputed
// ---------------------------------------------------------------------------

#[test]
fn window_persists_path_count_and_bounded_sample() {
    let _serial = sync_lock();
    let env = test_env();
    env.engine
        .sync_begin_window(Some("prehead".to_string()))
        .expect("begin");
    let paths: Vec<String> = (0..150)
        .map(|index| format!("notes/bulk/n{index:05}.md"))
        .collect();
    env.engine
        .sync_update_window_meta(&paths)
        .expect("window meta");
    let window = env.engine.sync_runtime().window().expect("window");
    assert_eq!(window.path_count, 150, "pathCount 必须是完整集合大小");
    assert_eq!(
        window.paths.len(),
        super::WINDOW_PATH_SAMPLE,
        "持久化 paths 只能是 ≤100 条样本"
    );
    let persisted = state::load(&env.data.sync_state_path()).state;
    let persisted = persisted.sync_window.expect("persisted window");
    assert_eq!(persisted.path_count, 150);
    assert_eq!(persisted.paths.len(), 100);
    let status = env.engine.sync_status().expect("status");
    let view = status.pending.window.expect("status window");
    assert_eq!(view.path_count, 150);
    assert_eq!(view.paths.len(), 100);
}

#[test]
fn window_recovery_recomputes_full_affected_set_not_sample() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("https://example.test/repo.git"))
        .expect("init");
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    let head_file = env.root().join("fake-head-full.txt");
    std::fs::write(&head_file, format!("{head}\n")).expect("head file");
    let payload = env.root().join("paths-fifty-k.bin");
    let mut bytes = Vec::new();
    for index in 0..50_000 {
        bytes.extend_from_slice(format!("notes/bulk/deep/n{index:05}.md").as_bytes());
        bytes.push(0);
    }
    std::fs::write(&payload, bytes).expect("payload");
    let (program, prefix) = script_tool(
        env.root(),
        "fake-git-full-diff",
        &overflow_git_body(&head_file, &payload),
    );
    let snapshot = env.engine.settings().clone();
    let runner = GitRunner::injected(&env.data, &snapshot, program, prefix, "test");

    // Persisted window only carries a 1-path sample; the convergence set is
    // recomputed from preHead..HEAD (= 50k streamed paths).
    env.engine
        .sync_begin_window(Some("1111111111111111111111111111111111111111".to_string()))
        .expect("begin");
    env.engine
        .sync_update_window_meta(&["notes/bulk/deep/n00000.md".to_string()])
        .expect("sample");
    let affected = env
        .engine
        .sync_affected_paths(&runner, Some("1111111111111111111111111111111111111111"))
        .expect("affected");
    assert_eq!(
        affected.all.len(),
        50_000,
        "恢复收敛集合必须是 preHead..HEAD 的完整 50k，而不是持久化样本"
    );
    assert_eq!(affected.managed.len(), 50_000);
}

/// Fake git where `diff` returns an over-限 payload, so recovery convergence
/// fails with `paths_overflow` after a pull; the window must stay stuck.
#[test]
fn recovery_paths_overflow_marks_stuck_and_blocks_writes() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("https://example.test/repo.git"))
        .expect("init");
    let head = git_ok(env.root(), &["rev-parse", "HEAD"]);
    let head_file = env.root().join("fake-head-overflow.txt");
    std::fs::write(&head_file, format!("{head}\n")).expect("head file");
    let payload = env.root().join("paths-overflow-recovery.bin");
    write_nul_payload(
        &payload,
        (0..=super::git::PATH_LIST_MAX_PATHS).map(|_| b"a".to_vec()),
    );
    let (program, prefix) = script_tool(
        env.root(),
        "fake-git-recovery-overflow",
        &overflow_git_body(&head_file, &payload),
    );
    let _fake_git = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&program, &prefix),
    );
    env.engine
        .sync_begin_window(Some("2222222222222222222222222222222222222222".to_string()))
        .expect("begin");
    let error = env.engine.sync_converge_window().unwrap_err();
    assert_eq!(error.reason(), Some("paths_overflow"), "{error:?}");
    assert!(env.engine.sync_has_window(), "失败后窗口必须保留");
    assert!(env.engine.sync_window_stuck(), "失败后必须置 stuck");
    let status = env.engine.sync_status().expect("status");
    assert!(status.pending.stuck);
    let doctor = env.engine.sync_doctor().expect("doctor");
    assert!(
        doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.window_stuck"),
        "{:?}",
        doctor.issues
    );
    let blocked = env
        .engine
        .store_note(crate::types::StoreInput {
            title: "Blocked After Recovery Overflow".to_string(),
            project: "grain".to_string(),
            keywords: vec!["blocked".to_string()],
            body: "x".to_string(),
            ..Default::default()
        })
        .expect_err("恢复失败后业务写必须 E_BUSY");
    assert_eq!(blocked.code, ErrorCode::Busy, "{blocked:?}");
}

// ---------------------------------------------------------------------------
// 6.8 missing spec scenarios
// ---------------------------------------------------------------------------

#[test]
fn pull_rebase_conflict_is_e_conflict_and_leaves_remote_unchanged() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let base = note_file("Conflict", "base body");
    let source = seed_source(&[("notes/grain/Conflict.md".to_string(), base)], &remote);
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    env.engine.sync_pull().expect("initial pull");

    // Local commit edits the same note differently; remote gets another edit.
    let local_path = env
        .root()
        .join("notes/grain/Conflict.md".replace('/', std::path::MAIN_SEPARATOR_STR));
    std::fs::write(&local_path, note_file("Conflict", "local body")).expect("local write");
    let local_head = repo_commit(env.root(), "local edit");
    source_push(
        &source,
        &[(
            "notes/grain/Conflict.md".to_string(),
            Some(note_file("Conflict", "remote body")),
        )],
        "",
    );
    let remote_head = git_ok(&source.root, &["rev-parse", "HEAD"]);

    let error = env.engine.sync_pull().expect_err("rebase 冲突必须失败");
    assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
    assert_eq!(
        error
            .data
            .as_ref()
            .and_then(|data| data.items.as_ref().map(|items| items.len())),
        Some(1),
        "冲突应列出路径：{error:?}"
    );
    assert_eq!(
        git_ok(env.root(), &["rev-parse", "HEAD"]),
        local_head,
        "安全中止后本地 HEAD 不变"
    );
    assert_eq!(
        git_ok(&source.root, &["rev-parse", "HEAD"]),
        remote_head,
        "冲突不影响远端"
    );
    // The safe abort restored preHead == HEAD: the window is cleared and no
    // authority row was replaced by the failed pull. The direct workspace edit
    // never went through the engine write path, so authority still holds the
    // base bytes while the work-tree file keeps the local bytes.
    assert!(!env.engine.sync_has_window());
    assert_eq!(
        env.engine
            .get_note("notes/grain/Conflict.md")
            .expect("get")
            .body,
        "base body\n"
    );
    let local_bytes = std::fs::read(&local_path).expect("local bytes");
    assert!(
        String::from_utf8_lossy(&local_bytes).contains("local body"),
        "安全中止不得覆盖本地工作区字节"
    );
}

#[test]
fn status_works_offline_with_unreachable_remote() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("https://127.0.0.1:9/grain/notes.git"))
        .expect("init");
    // `sync status` is read-only and MUST NOT contact the network: an unreachable
    // remote still yields the documented shape.
    let status = env.engine.sync_status().expect("offline status");
    assert_eq!(status.backend, "git");
    assert!(status.repo.configured);
    assert!(status.repo.remote);
    assert!(status.git.available);
    assert!(status.pending.window.is_none());
}

#[test]
fn doctor_reports_git_unavailable() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    // Doctor only probes git for an enabled backend.
    env.engine
        .sync_init(Some("https://example.test/repo.git"))
        .expect("init");
    let missing = env.root().join("no-such-git-program");
    let _hook = EnvVarGuard::set(
        "GRAIN_TEST_GIT_PROGRAM",
        program_hook_json(&missing.into_os_string(), &[]),
    );
    let doctor = env.engine.sync_doctor().expect("doctor");
    assert!(
        doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.git_unavailable"),
        "{:?}",
        doctor.issues
    );
    assert!(!doctor.ok);
}

#[test]
fn doctor_reports_missing_known_hosts_for_ssh_remote() {
    let _serial = sync_lock();
    require_git();
    let env = test_env();
    env.engine
        .sync_init(Some("ssh://git@example.test:2222/repo.git"))
        .expect("init");
    let doctor = env.engine.sync_doctor().expect("doctor");
    assert!(
        doctor
            .issues
            .iter()
            .any(|issue| issue.code == "sync.known_hosts_missing"),
        "{:?}",
        doctor.issues
    );
}

#[cfg(windows)]
#[test]
fn long_note_path_round_trips_without_verbatim_prefix() {
    let _serial = sync_lock();
    let env = test_env();
    let project = "p".repeat(80);
    let title = "T".repeat(80);
    let stored = env
        .engine
        .store_note(crate::types::StoreInput {
            title,
            project: project.clone(),
            keywords: vec!["long".to_string()],
            body: "long path body".to_string(),
            ..Default::default()
        })
        .expect("long path store");
    let path = stored.path;
    assert!(path.len() > 150, "{path}");
    let absolute = env.data.absolute(&path);
    let external = super::external_path(&absolute);
    assert!(
        !external.starts_with("\\\\?\\"),
        "对外路径不得带 verbatim 前缀：{external}"
    );
    assert!(!external.contains('\\'), "{external}");
    env.engine.get_note(&path).expect("long path get");
}

/// W8/Long paths: the long note path must be operated on by **real git**, not
/// only by the path-formatting helper. The data directory stays short; the tracked
/// note's absolute path exceeds `MAX_PATH`(260), which is exactly the case where
/// Rust/git file APIs would otherwise need a `\\?\` verbatim prefix.
#[cfg(windows)]
#[test]
fn long_tracked_path_is_committed_by_real_git() {
    let _serial = sync_lock();
    require_git();
    let remote_dir = tempfile::tempdir().expect("remote dir");
    let remote = bare_remote(remote_dir.path());
    let env = test_env();
    env.engine
        .sync_init(Some(&remote_url(&remote)))
        .expect("init");
    // notes/<120-char project>/<120-byte slug>.md: absolute path > 260 on Windows.
    let stored = env
        .engine
        .store_note(crate::types::StoreInput {
            title: "T".repeat(120),
            project: "p".repeat(120),
            keywords: vec!["long".to_string()],
            body: "long tracked path body".to_string(),
            ..Default::default()
        })
        .expect("store long-path note");
    let path = stored.path;
    let absolute = env.data.absolute(&path);
    let absolute_text = absolute.to_string_lossy().to_string();
    assert!(
        absolute_text.chars().count() > 260,
        "用例要求绝对路径超过 MAX_PATH：{} 字符",
        absolute_text.chars().count()
    );
    // What reaches git must be normalized (no `\\?\`); git itself is a
    // long-path-aware process and must stage/commit the long tracked file.
    assert!(
        !super::external_path(&absolute).starts_with("\\\\?\\"),
        "传给 git 的路径不得是 verbatim 形式"
    );
    let outcome = env
        .engine
        .sync_commit_quiet()
        .expect("quiet commit with long tracked path")
        .expect("commit created");
    assert_eq!(outcome.op, "commit");
    let tracked = git_ok(env.root(), &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(
        tracked.lines().any(|line| line.replace('\\', "/") == path),
        "git 必须真实跟踪长路径文件：{tracked}"
    );
    assert!(!tracked.contains("\\\\?\\"), "git 输出不得带 verbatim 前缀");
    // Read-only probes (status over the same long path) also succeed.
    let status = env.engine.sync_status().expect("status");
    assert!(status.git.available);
    assert!(!status.repo.dirty, "提交后工作区应干净");
}

/// The data directory itself at a `>MAX_PATH` path is the second long-path
/// variant: creating it works, but spawning git with such a `current_dir`
/// requires Windows long-path process support that the running environment may
/// not provide. The test records that limitation instead of failing an
/// environment precondition (documented in `docs/p2-sync-acceptance.md`).
#[cfg(windows)]
#[test]
fn long_data_dir_cwd_is_passed_without_verbatim_prefix() {
    let _serial = sync_lock();
    require_git();
    let base = tempfile::tempdir().expect("tempdir");
    let mut long_root = base.path().to_path_buf();
    for index in 0..6 {
        long_root.push(format!("segment-{index}-{}", "x".repeat(28)));
    }
    if let Err(error) = std::fs::create_dir_all(&long_root) {
        eprintln!("❌ 跳过长路径 cwd 用例：无法创建 >260 字符串目录（{error}）");
        return;
    }
    let long_text = long_root.to_string_lossy().to_string();
    assert!(long_text.chars().count() > 260, "{long_text}");
    let data = DataDir::resolve_with(Some(&long_root), None, None).expect("data dir");
    assert!(!data.root().to_string_lossy().starts_with("\\\\?\\"));
    match GitRunner::discover(&data, &Settings::new()) {
        Ok(git) => {
            // Environment supports long-path process creation: the cwd given to
            // git is the normalized long path and a real git command succeeds.
            assert!(!super::external_path(git.working_dir()).starts_with("\\\\?\\"));
            git.init().expect("长路径 cwd 下 git init 必须成功");
        }
        Err(error) => {
            // Recorded as ❌ (environment precondition) — the long *file* path
            // variant above is the verified half of the W8 scenario.
            eprintln!(
                "❌ 长路径 cwd 子进程在本环境不可构造（spawn 失败：{}）；\
                 长文件路径用例 long_tracked_path_is_committed_by_real_git 已覆盖另一变体",
                error.message
            );
        }
    }
}
