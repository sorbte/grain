//! Package secrets ciphertext-shell validation for import
//! (`docs/architecture.md` §6.8/§5.13; design D3; OpenSpec change
//! `p2-backup-restore`, task 2.6).
//!
//! Import moves `secrets/*.md` ciphertext entries without unlocking the vault:
//! no key material is parsed and nothing is decrypted. What import MUST prove
//! before writing is that every entry is a structurally valid v1 shell
//! (frontmatter + exactly one `grain-secret` block with `v=1`, base64
//! nonce/tag/data of the documented lengths, and a well-formed `vault` id), so a
//! package can never install entries that no vault can ever open.
//!
//! The shell parser is the landed [`crate::secrets::shell`] code (the same one
//! the read path uses); this module only applies the import-side error mapping:
//!
//! - structural damage → `E_INVALID` (`secret_shell_invalid`, the whole import
//!   is rejected before any write);
//! - a future shell version (`v>1`) → `E_UNSUPPORTED` (§5.12);
//! - `secrets/.vault/**` entries are skipped here (they are validated by
//!   [`super::vault`]).

use std::fs;
use std::path::Path;

use crate::error::{ErrorCode, ErrorContext, GrainError, Result};
use crate::secrets::shell::SecretShell;
use crate::types::Domain;

use super::package::PackageFile;
use super::{PACKAGE_READ_REASON, SECRET_SHELL_INVALID_REASON};

/// One structurally valid ciphertext shell found in the package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSecretShell {
    /// Data-directory-relative path (`secrets/<slug>.md`).
    pub path: String,
    /// Plaintext title from the shell frontmatter (never a field value).
    pub title: String,
    /// `grain-secret` block `vault` id (32 lowercase hex), still ciphertext-only.
    pub vault_id: String,
}

/// Validate every `secrets/*.md` entry of an extracted package as a v1
/// ciphertext shell (`§6.8`: no unlock, no decryption, no logging of values).
///
/// `content_dir` is the site's extracted `data/` root. The function is read-only
/// so a rejected package stays zero-change.
pub fn validate_package_secret_shells(
    content_dir: &Path,
    files: &[PackageFile],
) -> Result<Vec<PackageSecretShell>> {
    let mut shells = Vec::new();
    for file in files {
        if file.domain != Some(Domain::Secrets) {
            continue;
        }
        let path = content_dir.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let bytes = fs::read(&path).map_err(|error| {
            GrainError::io_reason(
                PACKAGE_READ_REASON,
                format!("读取解出的密码条目失败（{}）：{error}", file.path),
            )
        })?;
        let shell =
            SecretShell::parse(&bytes).map_err(|error| map_shell_error(&file.path, error))?;
        shells.push(PackageSecretShell {
            path: file.path.clone(),
            title: shell.title.clone(),
            vault_id: shell.block.vault.clone(),
        });
    }
    shells.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(shells)
}

/// Import-side error mapping for a damaged shell: a future block version keeps
/// `E_UNSUPPORTED`; every structural problem is `E_INVALID` with the entry path
/// (the subsequent merge/replace phases then write nothing).
fn map_shell_error(path: &str, error: GrainError) -> GrainError {
    if error.code == ErrorCode::Unsupported {
        return error;
    }
    GrainError::invalid(format!(
        "包内密码条目 {path} 的密文外壳结构非法（{}）；整包拒绝导入，用户数据不变",
        error.message
    ))
    .with_context(ErrorContext {
        path: Some(path.to_string()),
        reason: Some(SECRET_SHELL_INVALID_REASON.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::shell::SecretShell;
    use crate::types::Domain;
    use crate::vault::crypto::{seal_entry, SecretField, SecretPayload, KEY_BYTES};
    use tempfile::tempdir;

    const VAULT_ID: &str = "abababababababababababababababab";
    const SENTINEL: &str = "s3cret-import-sentinel";

    fn valid_shell_bytes(path: &str) -> Vec<u8> {
        let payload = SecretPayload::new(vec![
            SecretField::new("username", "alice"),
            SecretField::new("password", SENTINEL),
        ]);
        let block = seal_entry(&[7u8; KEY_BYTES], VAULT_ID, path, &payload).unwrap();
        SecretShell::new("GitHub 账号", "2026-12-08", "2026-12-08", block)
            .unwrap()
            .render()
            .unwrap()
    }

    fn package_file(path: &str) -> PackageFile {
        PackageFile {
            path: path.to_string(),
            sha256: "00".repeat(32),
            bytes: 1,
            domain: Some(Domain::Secrets),
        }
    }

    /// Write `files` into `content_dir` (test fixtures only).
    fn write_content(content_dir: &Path, entries: &[(&str, &[u8])]) {
        for (path, bytes) in entries {
            let target = content_dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
    }

    fn validate(entries: &[(&str, &[u8])]) -> Result<Vec<PackageSecretShell>> {
        let dir = tempdir().unwrap();
        write_content(dir.path(), entries);
        let files: Vec<PackageFile> = entries.iter().map(|(path, _)| package_file(path)).collect();
        validate_package_secret_shells(dir.path(), &files)
    }

    fn assert_invalid(result: Result<Vec<PackageSecretShell>>) {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
        assert_eq!(error.reason(), Some(SECRET_SHELL_INVALID_REASON));
        assert!(
            !error.message.contains(SENTINEL),
            "错误信息不得含字段值：{error}"
        );
    }

    #[test]
    fn valid_shell_reports_title_and_vault_id_without_decrypting() {
        let bytes = valid_shell_bytes("secrets/github.md");
        let shells = validate(&[("secrets/github.md", &bytes)]).unwrap();
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].path, "secrets/github.md");
        assert_eq!(shells[0].title, "GitHub 账号");
        assert_eq!(shells[0].vault_id, VAULT_ID);
        // The function returned no plaintext payload: the sentinel field value
        // is not present anywhere in the parsed structure.
        let debug = format!("{shells:?}");
        assert!(!debug.contains(SENTINEL));
    }

    #[test]
    fn multiple_entries_are_sorted_and_vault_files_are_skipped() {
        let a = valid_shell_bytes("secrets/a.md");
        let b = valid_shell_bytes("secrets/b.md");
        let dir = tempdir().unwrap();
        write_content(
            dir.path(),
            &[
                ("secrets/b.md", &b),
                ("secrets/a.md", &a),
                ("secrets/.vault/meta.json", br#"{"v":1}"#),
            ],
        );
        let files = vec![
            package_file("secrets/b.md"),
            package_file("secrets/a.md"),
            PackageFile {
                path: "secrets/.vault/meta.json".to_string(),
                sha256: "00".repeat(32),
                bytes: 1,
                domain: None,
            },
        ];
        let shells = validate_package_secret_shells(dir.path(), &files).unwrap();
        assert_eq!(
            shells
                .iter()
                .map(|shell| shell.path.as_str())
                .collect::<Vec<_>>(),
            vec!["secrets/a.md", "secrets/b.md"]
        );
    }

    #[test]
    fn bad_base64_is_an_invalid_package_entry() {
        let mut text = String::from_utf8(valid_shell_bytes("secrets/github.md")).unwrap();
        // Replace the whole nonce line with a non-base64 value.
        let mutated = replace_block_line(&text, "nonce", "nonce: !!!not-base64!!!");
        text = mutated;
        assert_invalid(validate(&[("secrets/github.md", text.as_bytes())]));
    }

    #[test]
    fn future_block_version_is_unsupported() {
        let text = String::from_utf8(valid_shell_bytes("secrets/github.md"))
            .unwrap()
            .replace("v: 1", "v: 2");
        let error = validate(&[("secrets/github.md", text.as_bytes())]).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{error:?}");
    }

    #[test]
    fn missing_vault_id_is_invalid() {
        let text = String::from_utf8(valid_shell_bytes("secrets/github.md")).unwrap();
        let stripped: String = text
            .lines()
            .filter(|line| !line.starts_with("vault: "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_invalid(validate(&[("secrets/github.md", stripped.as_bytes())]));
    }

    #[test]
    fn non_hex_vault_id_and_corrupt_frontmatter_are_invalid() {
        let text = String::from_utf8(valid_shell_bytes("secrets/github.md")).unwrap();
        let bad_vault = replace_block_line(&text, "vault", "vault: not-a-vault-id");
        assert_invalid(validate(&[("secrets/github.md", bad_vault.as_bytes())]));

        // No frontmatter at all: not a valid entry shell.
        let block_start = text.find("```grain-secret").unwrap();
        assert_invalid(validate(&[(
            "secrets/github.md",
            &text.as_bytes()[block_start..],
        )]));
    }

    #[test]
    fn missing_extracted_file_is_an_io_error() {
        let dir = tempdir().unwrap();
        let files = vec![package_file("secrets/github.md")];
        let error = validate_package_secret_shells(dir.path(), &files).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some(PACKAGE_READ_REASON));
    }

    fn replace_block_line(text: &str, prefix: &str, replacement: &str) -> String {
        let mut lines: Vec<&str> = text.lines().collect();
        let needle = format!("{prefix}: ");
        for line in lines.iter_mut() {
            if line.starts_with(&needle) {
                *line = replacement;
                break;
            }
        }
        lines.join("\n")
    }
}
