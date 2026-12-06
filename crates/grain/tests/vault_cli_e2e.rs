//! P1 `grain vault` CLI end-to-end tests (tasks 5.1-5.3).
//!
//! These drive the **real `grain` binary** against a temporary data directory
//! with a real auto-started daemon, exactly like an operator would:
//! parse/usage errors must exit 2 before connecting, secrets go through stdin,
//! one-time codes are printed once, and read-only commands must not create the
//! user skeleton or touch `vault-state.json`.
//!
//! Debug-only test hooks are passed to the CLI (and inherited by the detached
//! daemon it starts): in-memory keyring, temporary machine-level agent directory
//! and cheap (but still reader-side-validated) KDF parameters.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use grain_core::config::Settings;
use grain_core::layout::DataDir;
use serde_json::{json, Value};
use tempfile::TempDir;

const GRAIN_BIN: &str = env!("CARGO_BIN_EXE_grain");
const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
const NEW_PASSWORD: &str = "Brand-New-Long-Password-3$";

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral port");
    listener.local_addr().unwrap().port()
}

struct VaultCli {
    _dir: TempDir,
    root: PathBuf,
    env: Vec<(String, String)>,
}

impl VaultCli {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path().to_path_buf();
        let data = DataDir::resolve_with(Some(&root), None, None).expect("resolve data dir");
        data.ensure_runtime().expect("runtime dirs");
        let mut settings = Settings::new();
        settings.set("daemon.port", json!(free_port())).unwrap();
        settings
            .set("daemon.startTimeoutSeconds", json!(30))
            .unwrap();
        settings.set("ipc.mode", json!("http")).unwrap();
        settings.save(&data.settings_path()).expect("save settings");
        let agent_dir = root.join("agent-state");
        let env = vec![
            ("GRAIN_TEST_VAULT_KEYRING".to_string(), "memory".to_string()),
            (
                "GRAIN_TEST_VAULT_AGENT_DIR".to_string(),
                agent_dir.to_string_lossy().into_owned(),
            ),
            ("GRAIN_TEST_VAULT_KDF".to_string(), "low".to_string()),
        ];
        Self {
            _dir: dir,
            root,
            env,
        }
    }

    fn run(&self, args: &[&str], stdin_text: Option<&str>) -> Output {
        let mut command = Command::new(GRAIN_BIN);
        command.arg("--data-dir").arg(&self.root).args(args);
        command.env_remove("GRAIN_HOME");
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = command
            .spawn()
            .unwrap_or_else(|error| panic!("spawn grain {args:?}: {error}"));
        if let Some(text) = stdin_text {
            child
                .stdin
                .as_mut()
                .expect("stdin pipe")
                .write_all(text.as_bytes())
                .expect("write stdin");
        }
        child.wait_with_output().expect("wait grain")
    }

    fn stop_daemon(&self) {
        let _ = self.run(&["daemon", "stop"], None);
    }
}

impl Drop for VaultCli {
    fn drop(&mut self) {
        self.stop_daemon();
        // Give the detached daemon a moment to release the single-instance lock
        // before the temporary directory is deleted.
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_exit(output: &Output, expected: i32, what: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{what} 退出码不符：stdout={} stderr={}",
        stdout_text(output),
        stderr_text(output)
    );
}

fn stdout_json(output: &Output, what: &str) -> Value {
    let stdout = stdout_text(output);
    let trimmed = stdout.trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "{what} stdout 必须是恰好一个 JSON 对象：{stdout}"
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|error| panic!("{what} 不是 JSON：{error}；stdout={stdout}"))
}

/// Extract the one-time grouped code (8×8 hex groups) from CLI stdout.
fn one_time_code(output: &Output) -> String {
    stdout_text(output)
        .lines()
        .map(str::trim)
        .find(|line| {
            let groups: Vec<&str> = line.split('-').collect();
            groups.len() == 8
                && groups
                    .iter()
                    .all(|group| group.len() == 8 && group.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .unwrap_or_else(|| panic!("未找到一次性编码：{}", stdout_text(output)))
        .to_string()
}

/// Walk the data directory excluding the daemon runtime `.grain/` directory.
fn user_tree(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if relative == ".grain" || relative.starts_with(".grain/") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(relative);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn vault_cli_full_lifecycle_uses_stdin_and_prints_one_time_codes_once() {
    let cli = VaultCli::new();

    // 1) Read-only status with no vault: exit 0, no user skeleton.
    let status = cli.run(&["vault", "status", "--json"], None);
    assert_exit(&status, 0, "status --json");
    let status = stdout_json(&status, "status --json");
    assert_eq!(
        status,
        json!({"vault": {"exists": false, "locked": true, "vaultId": null, "session": null}})
    );
    assert!(!cli.root.join("secrets").exists());
    assert!(!cli.root.join("notes").exists());

    // 2) Weak password from stdin: exit 2 (E_INVALID), no vault files.
    let weak = cli.run(
        &["vault", "init", "--password-stdin"],
        Some("Password1234\n"),
    );
    assert_exit(&weak, 2, "init weak password");
    assert!(
        stderr_text(&weak).contains("E_INVALID"),
        "{}",
        stderr_text(&weak)
    );
    assert!(!cli.root.join("secrets/.vault/meta.json").exists());

    // 3) Successful init: recovery code printed exactly once with a warning.
    let init = cli.run(
        &["vault", "init", "--password-stdin"],
        Some(&format!("{PASSWORD}\n")),
    );
    assert_exit(&init, 0, "init");
    let init_stdout = stdout_text(&init);
    assert!(init_stdout.contains("恢复码"), "{init_stdout}");
    assert!(init_stdout.contains("只显示这一次"), "{init_stdout}");
    assert!(!init_stdout.contains(PASSWORD), "password echoed");
    let recovery = one_time_code(&init);

    let status = stdout_json(&cli.run(&["vault", "status", "--json"], None), "status");
    assert_eq!(status["vault"]["exists"], true);
    assert_eq!(status["vault"]["locked"], true);
    assert!(status["vault"]["session"].is_null());
    assert_eq!(status["vault"]["vaultId"].as_str().unwrap().len(), 32);

    // 4) Unlock errors: wrong password is E_AUTH/exit 3; no credential or two
    // credentials are usage/E_INVALID before any daemon round-trip.
    let wrong = cli.run(
        &["vault", "unlock", "--password-stdin"],
        Some("Definitely-Wrong-Password-1\n"),
    );
    assert_exit(&wrong, 3, "unlock wrong password");
    assert!(stderr_text(&wrong).contains("E_AUTH"));
    assert_no_secret_echo(&wrong, "Definitely-Wrong-Password-1");

    let no_credential = cli.run(&["vault", "unlock"], None);
    assert_exit(&no_credential, 2, "unlock without credential");
    let two_credentials = cli.run(
        &[
            "vault",
            "unlock",
            "--password-stdin",
            "--recovery-code-stdin",
        ],
        None,
    );
    assert_exit(&two_credentials, 2, "unlock with two credentials");

    // 5) Successful unlock and truthful status.
    let unlock = cli.run(
        &["vault", "unlock", "--password-stdin"],
        Some(&format!("{PASSWORD}\n")),
    );
    assert_exit(&unlock, 0, "unlock");
    assert_no_secret_echo(&unlock, PASSWORD);
    let status = stdout_json(&cli.run(&["vault", "status", "--json"], None), "status");
    assert_eq!(status["vault"]["locked"], false);
    assert_eq!(status["vault"]["session"]["persistent"], false);
    assert!(status["vault"]["session"]["expiresAt"].is_string());
    assert!(status["vault"]["session"].get("keyring").is_some());

    // 6) vault list: empty and read-only.
    let list = cli.run(&["vault", "list", "--json"], None);
    assert_exit(&list, 0, "list --json");
    assert_eq!(
        stdout_json(&list, "list --json"),
        json!({"entries": [], "total": 0, "limit": 100, "offset": 0})
    );

    // 7) passwd via stdin, then old password stops working.
    let passwd = cli.run(
        &["vault", "passwd", "--new-password-stdin"],
        Some(&format!("{NEW_PASSWORD}\n")),
    );
    assert_exit(&passwd, 0, "passwd");
    assert_no_secret_echo(&passwd, NEW_PASSWORD);
    assert_exit(&cli.run(&["vault", "lock"], None), 0, "lock");
    let old = cli.run(
        &["vault", "unlock", "--password-stdin"],
        Some(&format!("{PASSWORD}\n")),
    );
    assert_exit(&old, 3, "old password rejected");
    let new = cli.run(
        &["vault", "unlock", "--password-stdin"],
        Some(&format!("{NEW_PASSWORD}\n")),
    );
    assert_exit(&new, 0, "new password unlocks");

    // 8) Agent create/list/revoke; the authorization code is printed once.
    let created = cli.run(&["vault", "agent", "create", "--label", "ci"], None);
    assert_exit(&created, 0, "agent create");
    let created_stdout = stdout_text(&created);
    assert!(created_stdout.contains("只显示这一次"), "{created_stdout}");
    let agent_key = one_time_code(&created);
    let agents_output = cli.run(&["vault", "agent", "list", "--json"], None);
    assert_exit(&agents_output, 0, "agent list --json");
    let agents = stdout_json(&agents_output, "agent list --json");
    assert_eq!(agents["agents"][0]["label"], "ci");
    assert!(agents["agents"][0].get("agentKey").is_none());
    assert!(!stdout_text(&agents_output).contains(&agent_key));
    assert_exit(
        &cli.run(&["vault", "agent", "revoke", "--label", "ci"], None),
        0,
        "agent revoke",
    );
    let agents = stdout_json(
        &cli.run(&["vault", "agent", "list", "--json"], None),
        "list",
    );
    assert_eq!(agents, json!({"agents": []}));

    // 9) Recovery code unlock path still works after the password change.
    assert_exit(
        &cli.run(&["vault", "lock"], None),
        0,
        "lock before recovery",
    );
    let recovery_unlock = cli.run(
        &["vault", "unlock", "--recovery-code-stdin"],
        Some(&format!(
            "{}\n",
            recovery.to_uppercase().replace('-', " - ")
        )),
    );
    assert_exit(&recovery_unlock, 0, "unlock with recovery code");

    // 10) The one-time codes never reappear in later output.
    let after = format!(
        "{}{}",
        stdout_text(&cli.run(&["vault", "status", "--json"], None)),
        stdout_text(&cli.run(&["vault", "agent", "list", "--json"], None))
    );
    assert!(!after.contains(&recovery));
    assert!(!after.contains(&agent_key));
}

fn assert_no_secret_echo(output: &Output, secret: &str) {
    let all = format!("{}{}", stdout_text(output), stderr_text(output));
    assert!(!all.contains(secret), "CLI output leaked a secret: {all}");
}

#[test]
fn vault_cli_keyfile_and_usage_errors() {
    let cli = VaultCli::new();
    let keyfile = cli.root.join("grain.key");

    // Write commands reject --json at parse time, before starting a daemon.
    for args in [
        vec!["vault", "init", "--password-stdin", "--json"],
        vec!["vault", "unlock", "--password-stdin", "--json"],
        vec!["vault", "lock", "--json"],
        vec!["vault", "passwd", "--new-password-stdin", "--json"],
        vec!["vault", "agent", "create", "--label", "ci", "--json"],
        vec!["vault", "agent", "revoke", "--label", "ci", "--json"],
    ] {
        let output = cli.run(&args, None);
        assert_exit(&output, 2, &format!("write command with --json: {args:?}"));
        assert!(
            !cli.root.join(".grain/daemon.json").exists(),
            "usage error must exit before connecting to the daemon ({args:?})"
        );
    }

    // init with --keyfile generates the 48 B keyfile, then unlock reads it.
    let keyfile_arg = keyfile.to_string_lossy().into_owned();
    let init = cli.run(
        &[
            "vault",
            "init",
            "--password-stdin",
            "--keyfile",
            &keyfile_arg,
        ],
        Some(&format!("{PASSWORD}\n")),
    );
    assert_exit(&init, 0, "init --keyfile");
    let key_bytes = std::fs::read(&keyfile).expect("keyfile generated");
    assert_eq!(key_bytes.len(), 48);
    assert_exit(&cli.run(&["vault", "lock"], None), 0, "lock");
    let unlock = cli.run(&["vault", "unlock", "--keyfile", &keyfile_arg], None);
    assert_exit(&unlock, 0, "unlock --keyfile");
    assert_eq!(
        std::fs::read(&keyfile).unwrap(),
        key_bytes,
        "keyfile modified"
    );

    // Wrong keyfile length is E_INVALID (exit 2); a wrong 48 B key is E_AUTH.
    let short = cli.root.join("short.key");
    std::fs::write(&short, [0u8; 12]).unwrap();
    let short_arg = short.to_string_lossy().into_owned();
    assert_exit(&cli.run(&["vault", "lock"], None), 0, "lock");
    assert_exit(
        &cli.run(&["vault", "unlock", "--keyfile", &short_arg], None),
        2,
        "wrong keyfile length",
    );
    let wrong = cli.root.join("wrong.key");
    std::fs::write(&wrong, [7u8; 48]).unwrap();
    let wrong_arg = wrong.to_string_lossy().into_owned();
    assert_exit(
        &cli.run(&["vault", "unlock", "--keyfile", &wrong_arg], None),
        3,
        "wrong keyfile value",
    );

    // Read-only commands never create the user skeleton or vault-state.json.
    let read_only = VaultCli::new();
    let before = user_tree(&read_only.root);
    for args in [
        vec!["vault", "status", "--json"],
        vec!["vault", "list", "--json"],
        vec!["vault", "agent", "list", "--json"],
    ] {
        let output = read_only.run(&args, None);
        assert_exit(&output, 0, &format!("read-only {args:?}"));
        assert!(!stderr_text(&output).contains("警告：["));
    }
    assert_eq!(
        user_tree(&read_only.root),
        before,
        "read-only created files"
    );
    assert!(!read_only.root.join("secrets").exists());
    assert!(!read_only.root.join("notes").exists());
    assert!(
        !read_only.root.join(".grain/vault-state.json").exists(),
        "read-only commands must not write vault-state.json"
    );
}
