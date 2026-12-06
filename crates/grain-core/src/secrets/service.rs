//! Secrets service types shared by the engine, IPC, CLI and MCP surfaces
//! (`docs/architecture.md` §5.3/§6.6/§7.2/§7.4, design D3–D11).
//!
//! These are the *observable* request/response shapes of
//! `secret_list/get/set/delete/resolve` and their IPC forms
//! `vault.list/get/set/delete/resolve`. They are serde-serializable so the
//! engine, the local IPC layer, the CLI and the MCP `structuredContent` all use
//! one definition (single-source contract, design D8).
//!
//! Nothing here performs IO, decryption or auditing; the engine
//! (`engine::secrets`) owns those steps and the fail-closed audit ordering.

use serde::{Deserialize, Serialize};

use crate::audit::AuditChannel;
use crate::error::{GrainError, Result};
use crate::vault::crypto::SecretField;

// ---------------------------------------------------------------------------
// Wire constants (design D11 / §7.2)
// ---------------------------------------------------------------------------

/// `secret_set` action for a brand-new entry.
pub const SECRET_ACTION_CREATED: &str = "created";
/// `secret_set` action for an overwritten entry.
pub const SECRET_ACTION_REPLACED: &str = "replaced";
/// `secret_delete` action.
pub const SECRET_ACTION_DELETED: &str = "deleted";
/// `secret_list` / `secret_get` channel: human CLI session.
pub const SECRET_CHANNEL_CLI: &str = "cli";
/// `secret_list` / `secret_get` channel: stdio MCP proxy (human session).
pub const SECRET_CHANNEL_MCP: &str = "mcp";

/// `secret_resolve` unresolved reason: title not found.
pub const RESOLVE_REASON_NOT_FOUND: &str = "not_found";
/// `secret_resolve` unresolved reason: requested field not present.
pub const RESOLVE_REASON_FIELD_NOT_FOUND: &str = "field_not_found";
/// `secret_resolve` unresolved reason: shell/ciphertext/payload damaged.
pub const RESOLVE_REASON_SECRET_INTEGRITY: &str = "secret_integrity";
/// `secret_resolve` unresolved reason: credential lost mid-call (race only).
pub const RESOLVE_REASON_VAULT_LOCKED: &str = "vault_locked";

// ---------------------------------------------------------------------------
// Read channel metadata (design D8)
// ---------------------------------------------------------------------------

/// Read channel supplied by the CLI/stdin caller (`channel: "cli"|"mcp"`).
///
/// Default is `cli`; only these two values are accepted and anything else is
/// `E_INVALID` (design D8). The HTTP MCP agent channel
/// (`mcp-agent-<label>`) is constructed by the server from the verified agent
/// label and never accepted from IPC parameters.
pub fn parse_read_channel(value: Option<&str>) -> Result<AuditChannel> {
    match value {
        None | Some(SECRET_CHANNEL_CLI) => Ok(AuditChannel::Cli),
        Some(SECRET_CHANNEL_MCP) => Ok(AuditChannel::Mcp),
        Some(other) => Err(GrainError::invalid_field(
            "channel",
            format!("channel 只能是 {SECRET_CHANNEL_CLI} 或 {SECRET_CHANNEL_MCP}，实际 {other:?}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// secret_list
// ---------------------------------------------------------------------------

/// One plaintext entry metadata row (`secret_list`, §7.2).
///
/// This is the same shape as the vault-core `VaultEntryMeta`; the list result
/// itself reuses [`crate::vault::VaultList`] so `vault.list` and `secret_list`
/// cannot drift apart (design D8).
pub type SecretEntryMeta = crate::vault::VaultEntryMeta;
/// `secret_list` result: `{entries,total,limit,offset}` (design D3/D4).
pub type SecretListResult = crate::vault::VaultList;

// ---------------------------------------------------------------------------
// secret_get / vault.get
// ---------------------------------------------------------------------------

/// One decrypted entry (`{path,title,created,updated,fields}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretEntry {
    pub path: String,
    pub title: String,
    pub created: String,
    pub updated: String,
    /// Ordered fields; the payload order is preserved (§5.3).
    pub fields: Vec<SecretField>,
}

/// `secret_get` / `vault get` result: `{entry:{...}}` (§7.2/§7.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretGetResult {
    pub entry: SecretEntry,
}

/// `vault.get` IPC parameters (`channel` optional, default `cli`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretGetParams {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

// ---------------------------------------------------------------------------
// secret_set / vault.set
// ---------------------------------------------------------------------------

/// `secret_set` / `vault.set` request: whole-entry replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretSetParams {
    pub title: String,
    /// Ordered, at least one field (§5.3 payload v1).
    pub fields: Vec<SecretField>,
}

/// `secret_set` / `vault.set` result: `{path,action}` (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretSetOutcome {
    pub path: String,
    /// `created` or `replaced`.
    pub action: String,
}

// ---------------------------------------------------------------------------
// secret_delete / vault.delete
// ---------------------------------------------------------------------------

/// `vault.delete` IPC parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretDeleteParams {
    pub title: String,
}

/// `secret_delete` / `vault.delete` result: `{path,action,trashId}` (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretDeleteOutcome {
    pub path: String,
    pub action: String,
    pub trash_id: String,
}

// ---------------------------------------------------------------------------
// secret_resolve / vault.resolve
// ---------------------------------------------------------------------------

/// `vault.resolve` IPC parameters (`channel` optional, default `cli`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretResolveParams {
    /// Raw refs (`title` or `title#field`); validated by the engine.
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

/// One resolved ref: `{ref,title,field,fields}` (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretResolved {
    /// Normalized `title` or `title#field` text.
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// For a `title#field` ref this holds exactly the requested field; for a
    /// bare `title` ref it holds all fields in payload order.
    pub fields: Vec<SecretField>,
}

/// One unresolved ref: `{ref,reason}` (§7.2 reason enum).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretUnresolved {
    #[serde(rename = "ref")]
    pub reference: String,
    /// `not_found` | `field_not_found` | `secret_integrity` | `vault_locked`.
    pub reason: String,
}

/// `secret_resolve` / `vault.resolve` result: partial success (design D10).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretResolveOutcome {
    pub resolved: Vec<SecretResolved>,
    pub unresolved: Vec<SecretUnresolved>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::vault::crypto::SecretField;
    use serde_json::json;

    /// Design D8: `channel` is optional, defaults to `cli`, and only
    /// `cli`/`mcp` are accepted; anything else is `E_INVALID` on `channel`.
    #[test]
    fn read_channel_parsing_defaults_and_rejects_other_values() {
        assert!(matches!(
            parse_read_channel(None).unwrap(),
            AuditChannel::Cli
        ));
        assert!(matches!(
            parse_read_channel(Some("cli")).unwrap(),
            AuditChannel::Cli
        ));
        assert!(matches!(
            parse_read_channel(Some("mcp")).unwrap(),
            AuditChannel::Mcp
        ));
        for bad in ["", "http", "mcp-agent-ci", "CLI", "share"] {
            let error = parse_read_channel(Some(bad)).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{bad:?}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("channel"),
                "{bad:?}"
            );
        }
    }

    /// The wire shapes are the documented ones (§7.2/§7.4/§7.7).
    #[test]
    fn wire_shapes_match_the_documented_contract() {
        assert_eq!(SECRET_CHANNEL_CLI, "cli");
        assert_eq!(SECRET_CHANNEL_MCP, "mcp");
        assert_eq!(SECRET_ACTION_CREATED, "created");
        assert_eq!(SECRET_ACTION_REPLACED, "replaced");
        assert_eq!(SECRET_ACTION_DELETED, "deleted");

        let resolved = SecretResolved {
            reference: "GitHub#password".to_string(),
            title: "GitHub".to_string(),
            field: Some("password".to_string()),
            fields: vec![SecretField::new("password", "x")],
        };
        let value = serde_json::to_value(&resolved).expect("resolved json");
        assert_eq!(value["ref"], json!("GitHub#password"));
        assert!(value.get("reference").is_none());
        assert_eq!(value["field"], json!("password"));

        let unresolved = SecretUnresolved {
            reference: "Missing".to_string(),
            reason: RESOLVE_REASON_NOT_FOUND.to_string(),
        };
        let value = serde_json::to_value(&unresolved).expect("unresolved json");
        assert_eq!(value["ref"], json!("Missing"));
        assert_eq!(value["reason"], json!("not_found"));
        assert!(value.get("reference").is_none());

        assert_eq!(
            serde_json::to_value(SecretResolveOutcome::default()).expect("outcome"),
            json!({"resolved": [], "unresolved": []})
        );
        // Optional params are omitted when unset (CLI passes no channel).
        assert_eq!(
            serde_json::to_value(SecretGetParams {
                title: "GitHub".to_string(),
                ..Default::default()
            })
            .expect("get params"),
            json!({"title": "GitHub"})
        );
    }
}
