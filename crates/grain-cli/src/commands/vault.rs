//! `grain vault ...` command group (`docs/architecture.md` §7.1/§7.4/§7.7).
//!
//! Read-only commands (`status`, `list`, `agent list`) support `--json` and do
//! not unlock, create the user skeleton or modify `vault-state.json`. Write
//! commands (`init`, `unlock`, `lock`, `passwd`, `agent create/revoke`) never
//! accept `--json` (the flag is not registered, so it is a usage error/exit 2)
//! and take passwords/recovery codes/new passwords from stdin only — secrets
//! never appear in argv. The one-time recovery code and agent authorization
//! code are printed exactly once, with a terminal-history warning.

use std::io::Read;
use std::path::{Path, PathBuf};

use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::{
    PageParams, VaultAgentCreateParams, VaultAgentRevokeParams, VaultCreateParams,
    VaultPasswdParams, VaultUnlockParams,
};
use grain_core::vault::VaultList;
use serde_json::Value;

use crate::output;
use crate::VaultSub;

use super::{
    call, call_raw, to_params, M_VAULT_AGENT_CREATE, M_VAULT_AGENT_LIST, M_VAULT_AGENT_REVOKE,
    M_VAULT_CREATE, M_VAULT_LIST, M_VAULT_LOCK, M_VAULT_PASSWD, M_VAULT_STATUS, M_VAULT_UNLOCK,
};

pub(crate) fn run(data_dir: &DataDir, sub: &VaultSub) -> Result<i32> {
    match sub {
        VaultSub::Status { json } => status(data_dir, *json),
        VaultSub::List {
            limit,
            offset,
            json,
        } => list(data_dir, *limit, *offset, *json),
        VaultSub::Init {
            password_stdin: _,
            keyfile,
        } => init(data_dir, keyfile.as_deref()),
        VaultSub::Unlock {
            password_stdin,
            recovery_code_stdin,
            keyfile,
        } => unlock(
            data_dir,
            *password_stdin,
            *recovery_code_stdin,
            keyfile.as_deref(),
        ),
        VaultSub::Lock => lock(data_dir),
        VaultSub::Get { title, field, json } => {
            super::secret::get(data_dir, title, field.as_deref(), *json)
        }
        VaultSub::Passwd {
            new_password_stdin: _,
        } => passwd(data_dir),
        VaultSub::Agent(agent) => match &agent.command {
            crate::VaultAgentSub::List { json } => agent_list(data_dir, *json),
            crate::VaultAgentSub::Create { label } => agent_create(data_dir, label),
            crate::VaultAgentSub::Revoke { label } => agent_revoke(data_dir, label),
        },
    }
}

/// Read one secret from stdin. Never echoes it and never puts it in an error.
fn read_stdin_secret(what: &str) -> Result<String> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).map_err(|error| {
        GrainError::io_reason("stdin_read", format!("从 stdin 读取{what}失败：{error}"))
    })?;
    parse_stdin_secret(&raw, what)
}

/// Consume stdin verbatim except for one trailing line ending.
///
/// A password may contain leading/trailing spaces; only `\n`/`\r\n` from the
/// shell pipe is removed. Empty input is `E_INVALID` (missing credential).
fn parse_stdin_secret(raw: &str, what: &str) -> Result<String> {
    let value = raw.strip_suffix('\n').unwrap_or(raw);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if value.is_empty() {
        return Err(
            GrainError::invalid(format!("{what}不能为空（请通过 stdin 提供）"))
                .with_reason("missing_credential"),
        );
    }
    Ok(value.to_string())
}

/// Resolve a CLI-supplied path to an absolute path so the daemon (which may run
/// with a different working directory) reads the same file.
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

fn status(data_dir: &DataDir, json: bool) -> Result<i32> {
    let raw = call_raw(data_dir, M_VAULT_STATUS, None)?;
    if json {
        output::print_json(&raw)?;
        return Ok(0);
    }
    let vault = raw.get("vault").cloned().unwrap_or(Value::Null);
    let exists = vault
        .get("exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !exists {
        output::print_line("exists: false（密码库未创建）");
        output::print_line("提示：运行 `grain vault init --password-stdin` 创建密码库");
        return Ok(0);
    }
    output::print_line("exists: true");
    let locked = vault.get("locked").and_then(Value::as_bool).unwrap_or(true);
    output::print_line(&format!("locked: {locked}"));
    if let Some(vault_id) = vault.get("vaultId").and_then(Value::as_str) {
        output::print_line(&format!("vaultId: {vault_id}"));
    }
    match vault.get("session") {
        Some(session) if !session.is_null() => {
            let persistent = session
                .get("persistent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let expires = session
                .get("expiresAt")
                .and_then(Value::as_str)
                .unwrap_or("<无>");
            let keyring = session
                .get("keyring")
                .and_then(|keyring| keyring.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("unprobed");
            output::print_line(&format!(
                "session: persistent={persistent} expiresAt={expires} keyring={keyring}"
            ));
        }
        _ => output::print_line("session: 无（已锁定）"),
    }
    Ok(0)
}

fn list(
    data_dir: &DataDir,
    limit: Option<usize>,
    offset: Option<usize>,
    json: bool,
) -> Result<i32> {
    let page = PageParams { limit, offset };
    let result: VaultList = call(data_dir, M_VAULT_LIST, to_params(&page)?)?;
    if json {
        output::print_json(&result)?;
        return Ok(0);
    }
    for entry in &result.entries {
        output::print_line(&format!(
            "{}\t{}\t{}\t{}",
            entry.path, entry.title, entry.created, entry.updated
        ));
    }
    output::print_line(&format!(
        "共 {} 条，本页 {} 条（limit={} offset={}）；仅明文元数据，无需解锁",
        result.total,
        result.entries.len(),
        result.limit,
        result.offset
    ));
    Ok(0)
}

fn init(data_dir: &DataDir, keyfile: Option<&Path>) -> Result<i32> {
    let password = read_stdin_secret("主密码")?;
    let keyfile = keyfile.map(absolute_path);
    let params = VaultCreateParams {
        password,
        keyfile: keyfile.map(|path| path.to_string_lossy().into_owned()),
    };
    let raw = call_raw(data_dir, M_VAULT_CREATE, to_params(&params)?)?;
    let vault_id = raw
        .get("vaultId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let recovery = raw
        .get("recoveryCode")
        .and_then(Value::as_str)
        .unwrap_or_default();
    output::print_line(&format!("密码库已创建（vaultId={vault_id}）"));
    output::print_line("恢复码（只显示这一次，请立即抄写到安全位置）：");
    output::print_line(recovery);
    output::print_line(
        "注意：恢复码不会再次显示；终端历史/截图可能泄漏它，请勿粘贴到不受信任的地方。",
    );
    Ok(0)
}

fn unlock(
    data_dir: &DataDir,
    password_stdin: bool,
    recovery_code_stdin: bool,
    keyfile: Option<&Path>,
) -> Result<i32> {
    let params = if password_stdin {
        VaultUnlockParams {
            password: Some(read_stdin_secret("主密码")?),
            recovery_code: None,
            keyfile: None,
        }
    } else if recovery_code_stdin {
        VaultUnlockParams {
            password: None,
            recovery_code: Some(read_stdin_secret("恢复码")?),
            keyfile: None,
        }
    } else if let Some(path) = keyfile {
        VaultUnlockParams {
            password: None,
            recovery_code: None,
            keyfile: Some(absolute_path(path).to_string_lossy().into_owned()),
        }
    } else {
        return Err(GrainError::invalid(
            "vault unlock 需要 --password-stdin / --recovery-code-stdin / --keyfile 之一",
        )
        .with_reason("credential_required"));
    };
    let raw = call_raw(data_dir, M_VAULT_UNLOCK, to_params(&params)?)?;
    let persistent = raw
        .get("persistent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if persistent {
        output::print_line("已解锁（不过期持久会话，依赖系统钥匙串；重启后按需恢复）");
    } else if let Some(expires) = raw.get("expiresAt").and_then(Value::as_str) {
        output::print_line(&format!("已解锁（会话过期时间：{expires}；访问不续期）"));
    } else {
        output::print_line("已解锁");
    }
    Ok(0)
}

fn lock(data_dir: &DataDir) -> Result<i32> {
    let raw = call_raw(data_dir, M_VAULT_LOCK, None)?;
    let locked = raw.get("locked").and_then(Value::as_bool).unwrap_or(true);
    output::print_line(&format!("已锁定（locked={locked}）；内存中的 DEK 已清除"));
    Ok(0)
}

fn passwd(data_dir: &DataDir) -> Result<i32> {
    let new_password = read_stdin_secret("新主密码")?;
    let params = VaultPasswdParams { new_password };
    let raw = call_raw(data_dir, M_VAULT_PASSWD, to_params(&params)?)?;
    let ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(true);
    output::print_line(&format!(
        "密码已更新（ok={ok}）；旧密码立即失效，条目密文不变"
    ));
    Ok(0)
}

fn agent_list(data_dir: &DataDir, json: bool) -> Result<i32> {
    let raw = call_raw(data_dir, M_VAULT_AGENT_LIST, None)?;
    if json {
        output::print_json(&raw)?;
        return Ok(0);
    }
    let agents = raw
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for agent in &agents {
        output::print_line(&format!(
            "{}\t{}\t{}",
            agent.get("label").and_then(Value::as_str).unwrap_or(""),
            agent
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or(""),
            agent.get("createdAt").and_then(Value::as_str).unwrap_or(""),
        ));
    }
    output::print_line(&format!(
        "共 {} 个 agent 凭据（仅 label/fingerprint/createdAt）",
        agents.len()
    ));
    Ok(0)
}

fn agent_create(data_dir: &DataDir, label: &str) -> Result<i32> {
    let params = VaultAgentCreateParams {
        label: label.to_string(),
    };
    let raw = call_raw(data_dir, M_VAULT_AGENT_CREATE, to_params(&params)?)?;
    let label = raw.get("label").and_then(Value::as_str).unwrap_or(label);
    let fingerprint = raw
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let agent_key = raw
        .get("agentKey")
        .and_then(Value::as_str)
        .unwrap_or_default();
    output::print_line(&format!(
        "agent 已创建（label={label}，fingerprint={fingerprint}）"
    ));
    output::print_line("授权码（只显示这一次，请立即保存；HTTP 头 X-Grain-Agent-Key 使用它）：");
    output::print_line(agent_key);
    output::print_line(
        "注意：授权码不会再次显示；终端历史/截图可能泄漏它。可随时用 `grain vault agent revoke --label` 吊销。",
    );
    Ok(0)
}

fn agent_revoke(data_dir: &DataDir, label: &str) -> Result<i32> {
    let params = VaultAgentRevokeParams {
        label: label.to_string(),
    };
    let raw = call_raw(data_dir, M_VAULT_AGENT_REVOKE, to_params(&params)?)?;
    let label = raw.get("label").and_then(Value::as_str).unwrap_or(label);
    let revoked = raw.get("revoked").and_then(Value::as_bool).unwrap_or(true);
    output::print_line(&format!("已吊销 agent（label={label}，revoked={revoked}）"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_secret_keeps_internal_and_trailing_spaces_but_strips_line_ending() {
        assert_eq!(
            parse_stdin_secret("abc def  \n", "密码").unwrap(),
            "abc def  "
        );
        assert_eq!(parse_stdin_secret("abc\r\n", "密码").unwrap(), "abc");
        assert_eq!(
            parse_stdin_secret("  leading", "密码").unwrap(),
            "  leading"
        );
        assert_eq!(parse_stdin_secret("密码密码", "密码").unwrap(), "密码密码");
    }

    #[test]
    fn empty_stdin_secret_is_invalid() {
        for raw in ["", "\n", "\r\n"] {
            let error = parse_stdin_secret(raw, "主密码").unwrap_err();
            assert_eq!(error.code, grain_core::ErrorCode::Invalid);
            assert_eq!(error.reason(), Some("missing_credential"));
        }
    }

    #[test]
    fn relative_cli_paths_are_resolved_to_absolute() {
        let resolved = absolute_path(Path::new("grain.key"));
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("grain.key"));
        let absolute = std::env::current_dir().unwrap().join("grain.key");
        assert_eq!(
            absolute_path(&absolute),
            absolute,
            "absolute paths stay untouched"
        );
    }
}
