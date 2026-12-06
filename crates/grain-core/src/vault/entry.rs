//! AAD-bound entry encryption primitives (`docs/architecture.md` §5.3, §8.6).
//!
//! The implementation lives in [`super::crypto`]; this module re-exports the
//! public primitive surface and hosts its tests. The AAD is
//! `main:v1:<vaultId>:<normalized relative path>`; the path is passed through
//! the shared normalization function ([`crate::notes::normalize_path`] +
//! `secrets/*.md` scope) so Windows and Linux always derive the same AAD, and
//! [`verify_entry_containment`] rejects symbolic-link escapes when a real data
//! directory is available.

pub use super::crypto::{
    block_from_entry_bytes, entry_aad, normalize_entry_path, open_entry, reseal_entry, seal_entry,
    verify_entry_containment, EncodedSecretBlock, SecretBlock, SecretField, SecretPayload,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ErrorCode, GrainError};
    use crate::vault::crypto::{random_hex, KEY_BYTES, VAULT_ID_HEX};

    fn vault_id() -> String {
        random_hex(VAULT_ID_HEX / 2)
    }

    fn dek() -> [u8; KEY_BYTES] {
        [7u8; KEY_BYTES]
    }

    fn payload() -> SecretPayload {
        SecretPayload::new(vec![
            SecretField::new("username", "alice"),
            SecretField::new("password", "s3cret-value"),
        ])
    }

    #[test]
    fn round_trip_returns_the_ordered_fields() {
        let vault = vault_id();
        let block = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        assert_eq!(block.v, 1);
        assert_eq!(block.vault, vault);
        // The ciphertext covers the serialized payload; the tag is detached.
        assert!(!block.data.is_empty());
        assert_eq!(block.tag.len(), 16);
        let opened = open_entry(&dek(), &vault, "secrets/github.md", &block).unwrap();
        assert_eq!(opened, payload());
    }

    #[test]
    fn every_write_uses_a_fresh_nonce_and_ciphertext() {
        let vault = vault_id();
        let first = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        let second = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        assert_ne!(first.nonce, second.nonce);
        assert_ne!(first.data, second.data);
        assert_ne!(first.tag, second.tag);
        // Both decrypt fine.
        assert!(open_entry(&dek(), &vault, "secrets/github.md", &first).is_ok());
        assert!(open_entry(&dek(), &vault, "secrets/github.md", &second).is_ok());
    }

    #[test]
    fn path_mismatch_is_an_integrity_failure_without_plaintext() {
        let vault = vault_id();
        let block = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        let error = open_entry(&dek(), &vault, "secrets/gitlab.md", &block).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));
        // No plaintext or key material leaks through the message.
        for secret in ["alice", "s3cret-value", &vault] {
            assert!(!error.message.contains(secret));
        }
    }

    #[test]
    fn vault_mismatch_and_tampering_are_integrity_failures() {
        let vault = vault_id();
        let block = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        let other_vault = vault_id();
        let error = open_entry(&dek(), &other_vault, "secrets/github.md", &block).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));

        let mut tampered = block.clone();
        tampered.tag[0] ^= 0xff;
        let error = open_entry(&dek(), &vault, "secrets/github.md", &tampered).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));

        let mut tampered = block;
        tampered.data[0] ^= 0xff;
        assert!(open_entry(&dek(), &vault, "secrets/github.md", &tampered).is_err());
    }

    #[test]
    fn copy_to_another_path_fails_and_reseal_is_the_only_rename_path() {
        let vault = vault_id();
        let old = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        // Copying the ciphertext block to a new path is detected by the AAD.
        let error = open_entry(&dek(), &vault, "secrets/github-renamed.md", &old).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        // Decrypt-then-re-encrypt under the new path works.
        let renamed = reseal_entry(
            &dek(),
            &vault,
            "secrets/github.md",
            "secrets/github-renamed.md",
            &old,
        )
        .unwrap();
        assert!(open_entry(&dek(), &vault, "secrets/github.md", &renamed).is_err());
        assert!(open_entry(&dek(), &vault, "secrets/github-renamed.md", &renamed).is_ok());
    }

    #[test]
    fn unsupported_versions_fail_without_plaintext() {
        let vault = vault_id();
        let mut payload_v2 = payload();
        payload_v2.v = 2;
        let error = seal_entry(&dek(), &vault, "secrets/github.md", &payload_v2).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);

        let block = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        let mut block_v2 = block.clone();
        block_v2.v = 2;
        let error = open_entry(&dek(), &vault, "secrets/github.md", &block_v2).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);

        let mut block_v0 = block;
        block_v0.v = 0;
        assert_eq!(
            open_entry(&dek(), &vault, "secrets/github.md", &block_v0)
                .unwrap_err()
                .code,
            ErrorCode::Invalid
        );
    }

    #[test]
    fn payload_limits_are_enforced() {
        let vault = vault_id();
        let cases: Vec<(&str, SecretPayload, ErrorCode)> = vec![
            (
                "empty fields",
                SecretPayload::new(Vec::new()),
                ErrorCode::Invalid,
            ),
            (
                "uppercase key",
                SecretPayload::new(vec![SecretField::new("User", "x")]),
                ErrorCode::Invalid,
            ),
            (
                "leading digit key",
                SecretPayload::new(vec![SecretField::new("1user", "x")]),
                ErrorCode::Invalid,
            ),
            (
                "space in key",
                SecretPayload::new(vec![SecretField::new("user name", "x")]),
                ErrorCode::Invalid,
            ),
            (
                "duplicate key",
                SecretPayload::new(vec![
                    SecretField::new("user", "a"),
                    SecretField::new("user", "b"),
                ]),
                ErrorCode::Invalid,
            ),
            (
                "value too large",
                SecretPayload::new(vec![SecretField::new(
                    "big",
                    "x".repeat(crate::vault::crypto::MAX_FIELD_VALUE_BYTES + 1),
                )]),
                ErrorCode::Invalid,
            ),
            (
                "payload too large",
                SecretPayload::new(vec![
                    SecretField::new("a", "x".repeat(crate::vault::crypto::MAX_FIELD_VALUE_BYTES)),
                    SecretField::new("b", "x".repeat(crate::vault::crypto::MAX_FIELD_VALUE_BYTES)),
                    SecretField::new("c", "x".repeat(crate::vault::crypto::MAX_FIELD_VALUE_BYTES)),
                ]),
                ErrorCode::Invalid,
            ),
        ];
        for (name, payload, code) in cases {
            let error = seal_entry(&dek(), &vault, "secrets/github.md", &payload).unwrap_err();
            assert_eq!(error.code, code, "{name}");
        }
        // 64-character keys are the documented maximum and are accepted.
        let key = format!("a{}", "b".repeat(63));
        let payload = SecretPayload::new(vec![SecretField::new(key, "x")]);
        assert!(seal_entry(&dek(), &vault, "secrets/github.md", &payload).is_ok());
    }

    #[test]
    fn entry_paths_are_normalized_and_scoped_to_secrets_md() {
        // Normalization: backslashes, `./`, empty segments and NFD -> NFC.
        assert_eq!(
            normalize_entry_path("secrets\\github.md").unwrap(),
            "secrets/github.md"
        );
        assert_eq!(
            normalize_entry_path("./secrets//github.md").unwrap(),
            "secrets/github.md"
        );
        let decomposed = "secrets/cafe\u{0301}.md";
        assert_eq!(
            normalize_entry_path(decomposed).unwrap(),
            "secrets/caf\u{00e9}.md"
        );
        // AAD is identical for equivalent spellings.
        let vault = vault_id();
        let block = seal_entry(&dek(), &vault, "secrets\\cafe\u{0301}.md", &payload()).unwrap();
        assert!(open_entry(&dek(), &vault, "./secrets//caf\u{00e9}.md", &block).is_ok());

        for (path, reason) in [
            ("../secrets/a.md", "path_traversal"),
            ("/etc/secrets/a.md", "absolute_path"),
            ("notes/a.md", "outside_secrets"),
            ("secrets/nested/a.md", "outside_secrets"),
            ("secrets/a.txt", "invalid"),
            ("secrets/.vault", "invalid"),
        ] {
            let error = normalize_entry_path(path).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{path}");
            if reason != "invalid" {
                assert_eq!(error.reason(), Some(reason), "{path}");
            }
        }
        assert!(normalize_entry_path("secrets/\u{0000}.md").is_err());
    }

    #[test]
    fn encoded_block_round_trips_through_the_markdown_fence() {
        let vault = vault_id();
        let block = seal_entry(&dek(), &vault, "secrets/github.md", &payload()).unwrap();
        let encoded = EncodedSecretBlock::from_block(&block);
        let text = encoded.to_markdown_block();
        assert!(text.starts_with("```grain-secret\n"));
        assert!(text.trim_end().ends_with("```"));
        let markdown = format!("---\ntitle: GitHub\n---\n\n{text}");
        let extracted = EncodedSecretBlock::extract_from_markdown(&markdown).unwrap();
        assert_eq!(extracted, encoded);
        let decoded = extracted.to_block().unwrap();
        assert_eq!(decoded, block);
        assert_eq!(
            open_entry(&dek(), &vault, "secrets/github.md", &decoded).unwrap(),
            payload()
        );
        // BOM and CRLF are tolerated by the entry-file reader.
        let with_bom = format!("\u{feff}{}", markdown.replace('\n', "\r\n"));
        let encoded2 = block_from_entry_bytes(with_bom.as_bytes()).unwrap();
        assert_eq!(encoded2, encoded);
        // A missing fence or invalid base64 is an integrity failure.
        let error = EncodedSecretBlock::extract_from_markdown("no block here").unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));
    }

    #[test]
    fn containment_rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        verify_entry_containment(root, "secrets/github.md").unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("target.md"), b"x").unwrap();

        #[cfg(unix)]
        {
            let link = root.join("secrets").join("escape.md");
            std::os::unix::fs::symlink(outside.path().join("target.md"), &link).unwrap();
            let error = verify_entry_containment(root, "secrets/escape.md").unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid);
            assert_eq!(error.reason(), Some("symlink_escape"));
        }
        #[cfg(windows)]
        {
            // Creating symlinks on Windows needs Developer Mode/privilege; if it
            // is unavailable the platform-neutral containment check still runs
            // (verified above for normal paths).
            let link = root.join("secrets").join("escape.md");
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
    fn entry_aad_is_domain_separated_by_vault_and_path() {
        let vault = "ab".repeat(16);
        let aad = entry_aad(&vault, "secrets/github.md").unwrap();
        assert_eq!(
            String::from_utf8(aad).unwrap(),
            format!("main:v1:{vault}:secrets/github.md")
        );
        assert_ne!(
            entry_aad(&vault, "secrets/github.md").unwrap(),
            entry_aad(&vault, "secrets/gitlab.md").unwrap()
        );
        assert_ne!(
            entry_aad(&vault, "secrets/github.md").unwrap(),
            entry_aad(&"cd".repeat(16), "secrets/github.md").unwrap()
        );
        assert!(matches!(
            entry_aad("not-hex", "secrets/github.md").unwrap_err(),
            GrainError { .. }
        ));
    }
}
