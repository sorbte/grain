//! Secrets format/model core (`docs/architecture.md` §5.3/§5.5/§6.6/§7.2).
//!
//! Scope of the OpenSpec change `p1-secrets-agent` tasks 2.1–2.5 and the
//! consumer-side part of task 1.2:
//!
//! * [`shell`] — `secrets/<slug>.md` entry shell: plaintext frontmatter
//!   (`title`/`created`/`updated`) plus exactly one `grain-secret` ciphertext
//!   block (`v`/`vault`/`nonce`/`data`/`tag`). Reuses the block codec landed by
//!   `p1-vault-core`; never re-implements cryptography.
//! * [`payload`] — decrypted payload v1 validation (ordered non-empty fields,
//!   field-key regex, 8 KiB per value, 16 KiB whole payload) with the limits
//!   from [`crate::constants`] as the single source.
//! * [`aad`] — AAD construction and entry-path normalization
//!   (`main:v1:<vaultId>:<normalized relative path>`), including the shared
//!   `secrets/*.md` scope and symlink-escape containment check.
//! * [`slug`] — deterministic title → path mapping and `-2`…`-999` collision
//!   suffixes with NFC + casefold collision detection.
//! * [`refs`] — `title` / `title#field` reference parsing for
//!   `secret_resolve` (1–50 refs, ordered, duplicates preserved).
//! * [`contracts`] — the consumer-side `SecretsCrypto` boundary adapted to the
//!   landed `p1-vault-core` facade, `Credential` re-export, `VaultAccessError`
//!   mapping and the fail-closed `AuditSink` consumption helper.
//!
//! Everything here is pure format/model logic: no engine write path, no CLI /
//! MCP surface, no network or user-data access. Tests use fixed keys and
//! in-memory/temporary data only. Test doubles (`testing`) are compiled only in
//! `cfg(test)` and are never wired into a production binary (design D1).

pub mod aad;
pub mod contracts;
pub mod payload;
pub mod refs;
pub mod service;
pub mod shell;
pub mod slug;

pub use crate::vault::crypto::{SecretBlock, SecretField, SecretPayload};
pub use aad::{
    entry_aad_bytes, entry_aad_text, normalize_entry_path, verify_entry_containment,
    SECRET_AAD_DOMAIN,
};
pub use contracts::{map_vault_error, vault_id_of, Credential, SecretsCrypto, VaultAccessError};
pub use payload::{is_valid_field_key, parse_payload_json, payload_to_json, validate_payload};
pub use refs::{parse_refs, SecretRef};
pub use shell::{SecretShell, SECRET_BLOCK_FENCE, SECRET_FRONTMATTER_FIELDS};
pub use slug::{
    path_for_title, resolve_secret_path, title_key, ExistingSecret, PathAction, ResolvedSecretPath,
};

use crate::error::GrainError;

/// `E_IO` with `context.reason = secret_integrity` (`§5.3`): the shell, block
/// or ciphertext binding is damaged and no plaintext may be returned.
pub(crate) fn secret_integrity(message: impl Into<String>) -> GrainError {
    GrainError::io_reason("secret_integrity", message)
}

/// `E_INVALID` carrying the offending `context.field` (design D11).
pub(crate) fn invalid_field(field: impl Into<String>, message: impl Into<String>) -> GrainError {
    GrainError::invalid_field(field, message)
}

/// `E_INVALID` with both `context.field` and `context.reason`.
///
/// `GrainError::with_reason` replaces the whole context, so the two parts must
/// be built together (same pitfall as `vault::crypto`'s `invalid_context`).
pub(crate) fn invalid_field_with_reason(
    field: impl Into<String>,
    message: impl Into<String>,
    reason: impl Into<String>,
) -> GrainError {
    GrainError::invalid(message).with_context(crate::error::ErrorContext {
        field: Some(field.into()),
        reason: Some(reason.into()),
        ..Default::default()
    })
}
