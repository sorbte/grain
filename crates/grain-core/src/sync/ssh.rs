//! SSH host-trust helpers for `sync trust-host` (`docs/architecture.md` §6.7).
//!
//! The only way to learn a remote host key non-interactively is `ssh-keyscan`;
//! the fingerprint shown to the operator comes from `ssh-keygen -lf -`. Neither
//! tool ever accepts the key automatically: `.grain/known_hosts` is written only
//! by `sync trust-host --yes` and every git/ssh subprocess runs with
//! `StrictHostKeyChecking=yes` + `UserKnownHostsFile=.grain/known_hosts`, so an
//! unknown or changed host key fails the operation instead of being accepted.
//!
//! No private key material is read, printed or logged: host keys are public.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::error::{GrainError, Result};

use super::external_path;

/// Test-only override of the `ssh-keyscan` program (debug builds).
const KEYSCAN_HOOK: &str = "GRAIN_TEST_SSH_KEYSCAN";

/// How long one keyscan/fingerprint helper may run.
const SSH_TOOL_TIMEOUT_SECS: u64 = 20;

/// Host key material shown to the operator before any write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKey {
    /// One `known_hosts` line per key type (`host keytype base64`).
    pub lines: Vec<String>,
    /// `SHA256:…` fingerprint(s), one per key.
    pub fingerprints: Vec<String>,
}

impl HostKey {
    pub fn fingerprint_summary(&self) -> String {
        if self.fingerprints.is_empty() {
            return "(无指纹)".to_string();
        }
        self.fingerprints.join(", ")
    }
}

/// Discovered SSH helper programs.
#[derive(Debug, Clone)]
pub struct SshTools {
    keyscan_program: OsString,
    keyscan_prefix: Vec<OsString>,
    keygen_program: OsString,
}

impl SshTools {
    pub fn discover() -> Self {
        match super::test_program_hook(KEYSCAN_HOOK) {
            Some((program, args)) => Self {
                keyscan_program: program.into_os_string(),
                keyscan_prefix: args.into_iter().map(OsString::from).collect(),
                keygen_program: OsString::from("ssh-keygen"),
            },
            None => Self {
                keyscan_program: OsString::from("ssh-keyscan"),
                keyscan_prefix: Vec::new(),
                keygen_program: OsString::from("ssh-keygen"),
            },
        }
    }

    /// Scan the host for public host keys (`ssh-keyscan -T 10 -p <port> host`).
    pub fn keyscan(&self, host: &str, port: Option<u16>) -> Result<Vec<String>> {
        let mut args: Vec<OsString> = self.keyscan_prefix.clone();
        args.push(OsString::from("-T"));
        args.push(OsString::from("10"));
        if let Some(port) = port {
            args.push(OsString::from("-p"));
            args.push(OsString::from(port.to_string()));
        }
        args.push(OsString::from(host));
        let output = run_tool(&self.keyscan_program, &args, None, SSH_TOOL_TIMEOUT_SECS)?;
        let lines: Vec<String> = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect();
        if lines.is_empty() {
            return Err(GrainError::io_reason(
                "ssh_keyscan_failed",
                format!(
                    "无法获取远端主机 {host} 的公钥（ssh-keyscan 无输出）；请确认主机/端口可达后重试"
                ),
            ));
        }
        Ok(lines)
    }

    /// Fingerprint a `known_hosts` line with `ssh-keygen -lf -`.
    pub fn fingerprint(&self, key_line: &str) -> Result<String> {
        let args = [
            OsString::from("-l"),
            OsString::from("-f"),
            OsString::from("-"),
        ];
        let output = run_tool(
            &self.keygen_program,
            &args,
            Some(key_line.as_bytes()),
            SSH_TOOL_TIMEOUT_SECS,
        )?;
        // `256 SHA256:abc… host (ED25519)` → keep the fingerprint field.
        let fingerprint = output
            .split_whitespace()
            .nth(1)
            .map(str::to_string)
            .ok_or_else(|| {
                GrainError::io_reason(
                    "ssh_fingerprint_failed",
                    format!("无法解析 ssh-keygen 指纹输出：{}", output.trim()),
                )
            })?;
        Ok(fingerprint)
    }

    /// Full host key material for display + write.
    pub fn host_key(&self, host: &str, port: Option<u16>) -> Result<HostKey> {
        let lines = self.keyscan(host, port)?;
        let mut fingerprints = Vec::new();
        for line in &lines {
            fingerprints.push(self.fingerprint(line)?);
        }
        Ok(HostKey {
            lines,
            fingerprints,
        })
    }
}

/// Write the scanned host key lines into `.grain/known_hosts` (`0600`).
///
/// Append mode keeps existing entries for other hosts and only adds lines that
/// are not already present. Replace mode (`--force`) removes **only** the target
/// host's entries and keeps every other host's entries (other remotes stay
/// trusted; never wipe the whole file). The write goes through the atomic
/// platform layer.
pub fn write_known_hosts(
    path: &std::path::Path,
    host: &str,
    lines: &[String],
    force: bool,
) -> Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(GrainError::io_reason(
                "known_hosts_read",
                format!("读取 .grain/known_hosts 失败：{error}"),
            ))
        }
    };
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if force {
        // Drop every existing entry for this host (the old key must not linger)
        // but keep entries that pin other hosts.
        let retained: Vec<&str> = content
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return false;
                }
                !entry_matches_host(trimmed, host)
            })
            .collect();
        content = retained.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
    }
    for line in lines {
        if !content.lines().any(|existing| existing == line) {
            content.push_str(line);
            content.push('\n');
        }
    }
    crate::platform::atomic_write(path, content.as_bytes())?;
    #[cfg(unix)]
    crate::platform::set_private_perms(path, false)?;
    Ok(())
}

/// True when an existing `known_hosts` line already pins this host.
fn entry_matches_host(line: &str, host: &str) -> bool {
    let Some(entry_host) = line.split_whitespace().next() else {
        return false;
    };
    let bare = entry_host.trim_start_matches('[');
    let bare = bare.split(']').next().unwrap_or(bare);
    bare == host
}

/// True when `path` already has an entry for `host`.
pub fn known_hosts_has_host(path: &std::path::Path, host: &str) -> bool {
    match std::fs::read_to_string(path) {
        Ok(content) => content
            .lines()
            .map(str::trim)
            .any(|line| !line.is_empty() && entry_matches_host(line, host)),
        Err(_) => false,
    }
}

fn run_tool(
    program: &OsString,
    args: &[OsString],
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        GrainError::io_reason(
            "ssh_unavailable",
            format!(
                "找不到可用的 {}（{}）；请安装 OpenSSH 客户端（Git for Windows 自带）",
                external_path(&PathBuf::from(program)),
                error
            ),
        )
    })?;
    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(bytes).map_err(|error| {
                GrainError::io_reason("ssh_tool_io", format!("写入 ssh 工具 stdin 失败：{error}"))
            })?;
        }
    }
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(timeout_secs.max(1));
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                break child.wait_with_output().map_err(|error| {
                    GrainError::io_reason("ssh_tool_io", format!("读取 ssh 工具输出失败：{error}"))
                })?
            }
            Ok(None) => {}
            Err(error) => {
                return Err(GrainError::io_reason(
                    "ssh_tool_io",
                    format!("等待 ssh 工具失败：{error}"),
                ))
            }
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GrainError::io_reason(
                "timeout",
                format!(
                    "SSH 工具超过 {timeout_secs} 秒未完成，已终止；请检查网络/主机可达性后重试"
                ),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    if !output.status.success() {
        let stderr = crate::sync::git::redact(&String::from_utf8_lossy(&output.stderr));
        let detail = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(GrainError::io_reason(
            "ssh_tool_failed",
            format!(
                "SSH 工具执行失败（退出码 {:?}）：{detail}",
                output.status.code()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
