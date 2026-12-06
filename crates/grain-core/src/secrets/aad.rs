//! AAD construction and entry-path normalization (`docs/architecture.md` §5.3,
//! §8.6).
//!
//! An entry is bound to its vault and to its canonical relative path through
//! `AAD = main:v1:<vaultId>:<normalized relative path>`. The normalization
//! itself (backslash → `/`, NFC, original case, remove `./`, reject absolute
//! paths/`..`/NUL/control characters) and the AAD encoding are landed
//! `p1-vault-core` primitives (`vault::crypto`); this module is the single
//! consumer entry point so writer, reader and vault can never derive a
//! different AAD. Only `secrets/<name>.md` at exactly one level below
//! `secrets/` is addressable.
//!
//! Copying a ciphertext block to another path or vault is therefore detected as
//! an integrity failure on read; renaming requires decrypt-then-re-encrypt
//! (`vault::crypto::reseal_entry`, not exposed by this change).

use std::path::Path;

use crate::error::Result;

pub use crate::constants::SECRET_AAD_DOMAIN;

/// Normalize a relative entry path and enforce the `secrets/*.md` scope.
///
/// Delegates to the landed shared normalizer: `/` separated, NFC, original
/// case, no `./`/empty segments; rejects absolute paths, drive letters, `..`,
/// NUL, control characters, nested directories and any file outside
/// `secrets/*.md`.
pub fn normalize_entry_path(relative: &str) -> Result<String> {
    crate::vault::crypto::normalize_entry_path(relative)
}

/// Build the entry AAD bytes `main:v1:<vaultId>:<normalized path>` (`§5.3`).
///
/// `vault_id` must be 32 hexadecimal characters; the path goes through
/// [`normalize_entry_path`] first, so equivalent spellings always produce the
/// same AAD.
pub fn entry_aad_bytes(vault_id: &str, rel_path: &str) -> Result<Vec<u8>> {
    crate::vault::crypto::entry_aad(vault_id, rel_path)
}

/// Build the entry AAD as text.
///
/// AAD is not secret material (vault id + plaintext path); the text form is
/// used by contract tests and diagnostics only.
pub fn entry_aad_text(vault_id: &str, rel_path: &str) -> Result<String> {
    let bytes = entry_aad_bytes(vault_id, rel_path)?;
    String::from_utf8(bytes)
        .map_err(|_| crate::secrets::secret_integrity("密码条目 AAD 编码失败（内部错误）"))
}

/// Verify that a normalized entry path cannot escape `root` through symbolic
/// links (§8.6 path containment).
///
/// The nearest existing ancestor is canonicalized and must stay under the
/// canonical root; missing trailing components are appended lexically. A
/// missing/unresolvable root is `E_IO`.
pub fn verify_entry_containment(root: &Path, normalized_relative: &str) -> Result<()> {
    crate::vault::crypto::verify_entry_containment(root, normalized_relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::secrets::contracts::testing::{FakeCrypto, FakeDenial, TestDir};
    use crate::secrets::contracts::SecretsCrypto;
    use crate::secrets::Credential;
    use crate::vault::crypto::{SecretField, SecretPayload};

    const PATH: &str = "secrets/github.md";

    fn vault_id() -> String {
        "ab".repeat(16)
    }

    fn payload() -> SecretPayload {
        SecretPayload::new(vec![
            SecretField::new("username", "alice"),
            SecretField::new("password", "s3cret-sentinel"),
        ])
    }

    #[test]
    fn aad_domain_is_main_v1() {
        assert_eq!(SECRET_AAD_DOMAIN, "main:v1");
        assert_eq!(
            crate::constants::SECRET_AAD_DOMAIN,
            super::SECRET_AAD_DOMAIN
        );
    }

    #[test]
    fn aad_is_the_documented_string() {
        let vault = vault_id();
        assert_eq!(
            entry_aad_text(&vault, PATH).unwrap(),
            format!("main:v1:{vault}:secrets/github.md")
        );
        // The AAD is domain-separated by vault id and by path.
        assert_ne!(
            entry_aad_bytes(&vault, PATH).unwrap(),
            entry_aad_bytes(&vault, "secrets/gitlab.md").unwrap()
        );
        assert_ne!(
            entry_aad_bytes(&vault, PATH).unwrap(),
            entry_aad_bytes(&"cd".repeat(16), PATH).unwrap()
        );
        // Invalid vault ids are rejected before any crypto call.
        assert_eq!(
            entry_aad_bytes("not-hex", PATH).unwrap_err().code,
            ErrorCode::Invalid
        );
        assert!(entry_aad_bytes(&vault, "notes/a.md").is_err());
    }

    #[test]
    fn paths_normalize_to_one_aad_as_documented() {
        let vault = vault_id();
        // `/` separators, `./`, empty segments, NFD -> NFC; case preserved.
        let expected = entry_aad_text(&vault, "secrets/github.md").unwrap();
        for spelling in [
            "secrets\\github.md",
            "./secrets//github.md",
            "secrets/github.md",
        ] {
            assert_eq!(entry_aad_text(&vault, spelling).unwrap(), expected);
        }
        assert_eq!(
            normalize_entry_path("secrets\\GitHub.md").unwrap(),
            "secrets/GitHub.md",
            "original case is preserved"
        );
        let decomposed = "secrets/cafe\u{0301}.md";
        assert_eq!(
            normalize_entry_path(decomposed).unwrap(),
            "secrets/caf\u{00e9}.md"
        );
        assert_eq!(
            entry_aad_text(&vault, decomposed).unwrap(),
            entry_aad_text(&vault, "secrets/caf\u{00e9}.md").unwrap()
        );
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        let vault = vault_id();
        let cases: [(&str, Option<&str>); 10] = [
            ("../secrets/a.md", Some("path_traversal")),
            ("secrets/../../a.md", Some("path_traversal")),
            ("/etc/secrets/a.md", Some("absolute_path")),
            ("C:/secrets/a.md", Some("absolute_path")),
            ("notes/a.md", Some("outside_secrets")),
            ("secrets/nested/a.md", Some("outside_secrets")),
            ("secrets/a.txt", None),
            ("secrets/.md", None),
            ("secrets/.vault/meta.md", Some("outside_secrets")),
            ("secrets/\u{0000}.md", None),
        ];
        for (path, reason) in cases {
            let error = normalize_entry_path(path).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{path}");
            if let Some(reason) = reason {
                assert_eq!(error.reason(), Some(reason), "{path}");
            }
            assert!(entry_aad_bytes(&vault, path).is_err(), "{path}");
        }
        // Control characters and trailing dot/space segments are rejected too.
        for path in ["secrets/a\n.md", "secrets/a.md.", "secrets/a.md "] {
            assert_eq!(
                normalize_entry_path(path).unwrap_err().code,
                ErrorCode::Invalid,
                "{path:?}"
            );
        }
    }

    #[test]
    fn containment_rejects_escape_and_accepts_missing_files() {
        let dir = TestDir::new("aad-containment");
        let root = dir.path();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        verify_entry_containment(root, "secrets/github.md").unwrap();

        let outside = TestDir::new("aad-outside");
        std::fs::write(outside.path().join("target.md"), b"x").unwrap();
        let link = root.join("secrets").join("escape.md");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path().join("target.md"), &link).unwrap();
            let error = verify_entry_containment(root, "secrets/escape.md").unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid);
            assert_eq!(error.reason(), Some("symlink_escape"));
        }
        #[cfg(windows)]
        {
            // Symlink creation may require Developer Mode/privilege; the
            // platform-neutral containment path is verified above either way.
            if std::os::windows::fs::symlink_file(outside.path().join("target.md"), &link).is_ok() {
                let error = verify_entry_containment(root, "secrets/escape.md").unwrap_err();
                assert_eq!(error.code, ErrorCode::Invalid);
                assert_eq!(error.reason(), Some("symlink_escape"));
            }
        }

        // A missing root cannot be confirmed contained -> E_IO.
        let missing = root.join("does-not-exist");
        assert_eq!(
            verify_entry_containment(&missing, "secrets/a.md")
                .unwrap_err()
                .code,
            ErrorCode::Io
        );
    }

    #[test]
    fn seal_uses_a_fresh_nonce_every_time() {
        let fake = FakeCrypto::new(&vault_id());
        let first = fake
            .seal(&Credential::HumanSession, PATH, &payload())
            .unwrap();
        let second = fake
            .seal(&Credential::HumanSession, PATH, &payload())
            .unwrap();
        assert_ne!(first.nonce, second.nonce);
        assert_ne!(first.data, second.data);
        assert_ne!(first.tag, second.tag);
        assert_eq!(first.v, 1);
        assert_eq!(first.vault, vault_id());
        // Different nonces still open to the same ordered payload.
        assert_eq!(
            fake.open(&Credential::HumanSession, PATH, &first).unwrap(),
            payload()
        );
        assert_eq!(
            fake.open(&Credential::HumanSession, PATH, &second).unwrap(),
            payload()
        );
    }

    #[test]
    fn opening_under_a_different_path_or_vault_is_integrity_failure() {
        let fake = FakeCrypto::new(&vault_id());
        let sealed = fake
            .seal(&Credential::HumanSession, PATH, &payload())
            .unwrap();

        for (name, path) in [
            ("different path", "secrets/gitlab.md"),
            (
                "normalized-equivalent path still differs",
                "secrets/GitHub.md",
            ),
        ] {
            let error = fake
                .open(&Credential::HumanSession, path, &sealed)
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::Io, "{name}");
            assert_eq!(error.reason(), Some("secret_integrity"), "{name}");
            for needle in ["alice", "s3cret-sentinel"] {
                assert!(!error.message.contains(needle), "{name}");
            }
        }

        // A copy of the ciphertext under another path is rejected.
        let error = fake
            .open(&Credential::HumanSession, "secrets/copied.md", &sealed)
            .unwrap_err();
        assert_eq!(error.reason(), Some("secret_integrity"));

        // The block is bound to its vault id: another vault cannot open it even
        // under the same path.
        let other_vault = FakeCrypto::new(&"cd".repeat(16));
        let error = other_vault
            .open(&Credential::HumanSession, PATH, &sealed)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));
    }

    #[test]
    fn wrong_credential_is_auth_not_integrity() {
        let fake = FakeCrypto::new(&vault_id()).denying(FakeDenial::Locked);
        let error = fake
            .open(&Credential::HumanSession, PATH, &dummy_block())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth);
        assert_eq!(crate::secrets::map_vault_error(error).code, ErrorCode::Auth);
    }

    /// A structurally valid block that is never expected to decrypt.
    fn dummy_block() -> crate::vault::crypto::SecretBlock {
        crate::vault::crypto::SecretBlock::new(
            1,
            vault_id(),
            [0u8; crate::vault::crypto::NONCE_BYTES],
            vec![1u8; 32],
            [0u8; crate::vault::crypto::TAG_BYTES],
        )
    }
}
