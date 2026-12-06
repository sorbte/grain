//! `grain secret ...` command group (`docs/architecture.md` §7.1/§7.7).
//!
//! `secret list` is the same metadata page as `vault list` (IPC `vault.list`);
//! `secret get` is the same read surface as `vault get` (IPC `vault.get`,
//! `channel=cli`); `secret set`/`secret delete` are the secrets mutations
//! (IPC `vault.set`/`vault.delete`, single writer, recoverable trash).
//!
//! Output discipline (§7.7):
//! - plaintext only on stdout; a terminal-history warning goes to stderr;
//! - `secret set` reads the payload v1 JSON from stdin only — field values never
//!   appear on argv;
//! - `--json` is registered only on the read commands;
//! - `E_INVALID` exits 2 and every other `E_*` exits 3 (no new exit codes).

use std::io::Read;

use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::PageParams;
use grain_core::secrets::payload::validate_payload;
use grain_core::secrets::service::{
    SecretDeleteOutcome, SecretDeleteParams, SecretGetParams, SecretGetResult, SecretSetOutcome,
    SecretSetParams,
};
use grain_core::vault::crypto::SecretPayload;
use grain_core::vault::VaultList;

use crate::output;
use crate::SecretSub;

use super::{call, to_params, M_VAULT_DELETE, M_VAULT_GET, M_VAULT_LIST, M_VAULT_SET};

pub(crate) fn run(data_dir: &DataDir, sub: &SecretSub) -> Result<i32> {
    match sub {
        SecretSub::List {
            limit,
            offset,
            json,
        } => list(data_dir, *limit, *offset, *json),
        SecretSub::Get { title, field, json } => get(data_dir, title, field.as_deref(), *json),
        SecretSub::Set {
            title,
            fields_stdin: _,
        } => set(data_dir, title),
        SecretSub::Delete { title } => delete(data_dir, title),
    }
}

/// `grain secret list` / `grain vault list`: metadata only, no unlock.
pub(crate) fn list(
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

/// `grain secret get` / `grain vault get`: plaintext only on stdout.
pub(crate) fn get(data_dir: &DataDir, title: &str, field: Option<&str>, json: bool) -> Result<i32> {
    let params = SecretGetParams {
        title: title.to_string(),
        field: field.map(str::to_string),
        channel: None,
    };
    let result: SecretGetResult = call(data_dir, M_VAULT_GET, to_params(&params)?)?;
    // Never write plaintext diagnostics: the warning mentions no field value.
    eprintln!(
        "提示：明文会进入终端回滚记录；请勿在共享屏幕/不受信任的环境展示，也不要把输出粘贴到不可信位置。"
    );
    if json {
        output::print_json(&result)?;
        return Ok(0);
    }
    for field in &result.entry.fields {
        output::print_line(&format!("{}\t{}", field.key, field.value));
    }
    Ok(0)
}

/// `grain secret set <title> --fields-stdin`: payload v1 JSON from stdin only.
fn set(data_dir: &DataDir, title: &str) -> Result<i32> {
    let payload = read_payload_stdin()?;
    let params = SecretSetParams {
        title: title.to_string(),
        fields: payload.fields,
    };
    let outcome: SecretSetOutcome = call(data_dir, M_VAULT_SET, to_params(&params)?)?;
    output::print_line(&format!("{}: {}", outcome.action, outcome.path));
    Ok(0)
}

/// `grain secret delete <title>`: recoverable delete, no plaintext output.
fn delete(data_dir: &DataDir, title: &str) -> Result<i32> {
    let params = SecretDeleteParams {
        title: title.to_string(),
    };
    let outcome: SecretDeleteOutcome = call(data_dir, M_VAULT_DELETE, to_params(&params)?)?;
    output::print_line(&format!(
        "已删除 {}（回收站 {}，可用 grain trash restore 恢复）",
        outcome.path, outcome.trash_id
    ));
    Ok(0)
}

/// Read and validate the stdin payload v1 JSON.
///
/// The CLI validates structure/limits first so an invalid payload exits 2 with
/// no daemon round-trip; the daemon re-validates authoritatively before writing.
fn read_payload_stdin() -> Result<SecretPayload> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).map_err(|error| {
        GrainError::io_reason("stdin_read", format!("从 stdin 读取载荷失败：{error}"))
    })?;
    if raw.trim().is_empty() {
        return Err(GrainError::invalid_field(
            "fields",
            "secret set 需要 --fields-stdin 并从 stdin 提供 payload v1 JSON",
        ));
    }
    let payload: SecretPayload = serde_json::from_str(&raw).map_err(|_| {
        GrainError::invalid_field(
            "fields",
            "stdin 必须是 payload v1 JSON：{\"v\":1,\"fields\":[{\"key\":\"...\",\"value\":\"...\"}]}",
        )
    })?;
    validate_payload(&payload)?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_validation_rejects_malformed_stdin_shapes() {
        // The parser path itself is exercised through `read_payload_stdin`'s
        // validation contract (stdin cannot be injected directly here).
        let valid: SecretPayload =
            serde_json::from_str(r#"{"v":1,"fields":[{"key":"password","value":"x"}]}"#)
                .expect("valid payload");
        validate_payload(&valid).expect("valid payload accepted");
        for bad in [
            "",
            "not json",
            r#"{"v":1,"fields":[]}"#,
            r#"{"v":1,"fields":[{"key":"User","value":"x"}]}"#,
            r#"{"v":2,"fields":[{"key":"a","value":"x"}]}"#,
        ] {
            let parsed: std::result::Result<SecretPayload, _> = serde_json::from_str(bad);
            match parsed {
                Err(_) => {}
                Ok(payload) => assert!(
                    validate_payload(&payload).is_err(),
                    "invalid payload accepted: {bad}"
                ),
            }
        }
    }

    #[test]
    fn secret_set_never_registers_a_json_flag() {
        // Write commands must not accept `--json` (unknown option => exit 2).
        let error = crate::parse_entry_from([
            "grain",
            "secret",
            "set",
            "GitHub",
            "--fields-stdin",
            "--json",
        ])
        .expect_err("secret set must reject --json");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_eq!(error.exit_code(), 2);
        let error = crate::parse_entry_from(["grain", "secret", "delete", "GitHub", "--json"])
            .expect_err("secret delete must reject --json");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn secret_read_commands_accept_json_and_field() {
        for args in [
            vec!["secret", "list", "--json"],
            vec!["secret", "list", "--limit", "5", "--offset", "2", "--json"],
            vec!["secret", "get", "GitHub", "--json"],
            vec!["secret", "get", "GitHub", "--field", "password", "--json"],
            vec!["vault", "get", "GitHub", "--json"],
        ] {
            let entry =
                crate::parse_entry_from(std::iter::once("grain").chain(args.iter().copied()))
                    .unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert_eq!(entry.mode, crate::Mode::Run, "{args:?}");
        }
        // Without --fields-stdin the mutation is a usage error (exit 2).
        let error = crate::parse_entry_from(["grain", "secret", "set", "GitHub"])
            .expect_err("missing --fields-stdin");
        assert_eq!(error.exit_code(), 2);
    }
}
