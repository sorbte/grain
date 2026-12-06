//! Shared constants that form the stable Grain contract.
//!
//! Values are taken from `docs/architecture.md` §5, §7, §8.6 and appendix A.
//! Changing any of these is a contract change and must go through the
//! architecture document and the matching capability spec first.

/// Only MCP protocol revision served by Grain (stateless, no `initialize`).
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// Data-directory format version stored in `authority.db.meta.format_version`.
pub const FORMAT_VERSION: u32 = 1;

/// Authority database schema version (`authority.db.meta.schema_version`).
pub const AUTHORITY_SCHEMA_VERSION: u32 = 1;

/// Index sidecar (`meta.db`) format version.
pub const INDEX_META_FORMAT_VERSION: u32 = 1;

/// Binary / crate version, injected by Cargo.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default HTTP port bound on 127.0.0.1 only.
pub const DEFAULT_PORT: u16 = 47821;

/// Default data-directory name below the user profile on Windows.
pub const DEFAULT_DATA_DIR_NAME_WINDOWS: &str = "Grain";
/// Default data-directory name below `$HOME` on Linux.
pub const DEFAULT_DATA_DIR_NAME_LINUX: &str = "Grain";

/// Required fields for a note.
pub const NOTE_REQUIRED_FIELDS: [&str; 3] = ["title", "project", "keywords"];

/// Fixed frontmatter field order used when serializing.
pub const FRONTMATTER_FIELD_ORDER: [&str; 7] = [
    "title", "project", "type", "tags", "keywords", "created", "updated",
];

/// Maximum body size accepted by every write surface: 8 MiB.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Maximum title length in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// Maximum number of tags and of keywords.
pub const MAX_LIST_ITEMS: usize = 32;

/// Maximum length of a single tag / keyword in characters.
pub const MAX_LIST_ITEM_CHARS: usize = 200;

/// Maximum query length in characters.
pub const MAX_QUERY_CHARS: usize = 1024;

/// Default / maximum number of search hits.
pub const SEARCH_LIMIT_DEFAULT: usize = 20;
pub const SEARCH_LIMIT_MAX: usize = 100;

/// Default / maximum page size for list commands.
pub const LIST_LIMIT_DEFAULT: usize = 100;
pub const LIST_LIMIT_MAX: usize = 1000;

/// Default maximum number of query tokens (`search.maxQueryTerms`).
pub const MAX_QUERY_TERMS: usize = 64;

/// IPC line limit: one JSON object per line, at most 32 MiB.
pub const IPC_LINE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// MCP request body limit default: 20 MiB.
pub const MCP_BODY_MAX_BYTES: usize = 20 * 1024 * 1024;

/// MCP request body limit minimum / maximum (appendix A).
pub const MCP_BODY_MIN_BYTES: usize = 16 * 1024 * 1024;
pub const MCP_BODY_MAX_BYTES_ALLOWED: usize = 64 * 1024 * 1024;

/// P0 MCP knowledge tools, exactly these eight (`§7.2`).
pub const KB_TOOLS: [&str; 8] = [
    "kb_search",
    "kb_get",
    "kb_list",
    "kb_store",
    "kb_update",
    "kb_delete",
    "kb_rename",
    "kb_man",
];

/// P1 secret tools (`§7.2`): list is read-only/no unlock, get/resolve write the
/// fail-closed read audit, set/delete mutate through the single writer.
pub const SECRET_TOOLS: [&str; 5] = [
    "secret_list",
    "secret_get",
    "secret_set",
    "secret_delete",
    "secret_resolve",
];

/// P1 MCP tool surface: the eight `kb_*` tools + `kb_status` + five
/// `secret_*` tools (exactly 14, `§7.2`).
pub const P1_TOOLS: [&str; 14] = [
    "kb_search",
    "kb_get",
    "kb_list",
    "kb_store",
    "kb_update",
    "kb_delete",
    "kb_rename",
    "kb_man",
    "kb_status",
    "secret_list",
    "secret_get",
    "secret_set",
    "secret_delete",
    "secret_resolve",
];

/// Tools that MUST NOT be exposed in P1 (P3 share-staging capability, `§7.2`).
pub const STAGING_TOOLS: [&str; 2] = ["staging_list", "staging_read"];

/// Historical P0 exclusion list; the P1 surface keeps the same guarantees for
/// the tools that stay outside the fourteen (`staging_*`).
pub const FORBIDDEN_P0_TOOLS: [&str; 4] =
    ["secret_list", "secret_get", "staging_list", "kb_status"];

/// HTTP header carrying the agent authorization key (`§6.6`/`§8.4`).
pub const AGENT_KEY_HEADER: &str = "x-grain-agent-key";

/// Number of hex characters in an agent authorization key (32 B, §6.6).
pub const AGENT_KEY_HEX_CHARS: usize = 64;

/// Default HTTP token length: 32 random bytes => 64 hex characters.
pub const TOKEN_BYTES: usize = 32;

/// Drift evidence directory name below `.grain/`.
pub const DRIFT_DIR_NAME: &str = "drift";

/// Content object storage directory name below `.grain/authority/`.
pub const OBJECTS_DIR_NAME: &str = "objects";

/// `authority.db` file name.
pub const AUTHORITY_DB_NAME: &str = "authority.db";

/// `meta.db` file name inside each index generation.
pub const INDEX_META_DB_NAME: &str = "meta.db";

/// `health.json` file name inside each index generation.
pub const INDEX_HEALTH_NAME: &str = "health.json";

/// Current-generation pointer file name below `.grain/index/`.
pub const INDEX_CURRENT_NAME: &str = "current";

/// `daemon.json` file name below `.grain/`.
pub const DAEMON_JSON_NAME: &str = "daemon.json";

/// `daemon.lock` file name below `.grain/`.
pub const DAEMON_LOCK_NAME: &str = "daemon.lock";

/// `token` file name below `.grain/`.
pub const TOKEN_FILE_NAME: &str = "token";

/// `settings.json` file name below `.grain/`.
pub const SETTINGS_FILE_NAME: &str = "settings.json";

/// `daemon.log` file name below `.grain/`.
pub const DAEMON_LOG_NAME: &str = "daemon.log";

/// `notes/` directory name in the data directory.
pub const NOTES_DIR_NAME: &str = "notes";

/// `secrets/` directory name in the data directory.
pub const SECRETS_DIR_NAME: &str = "secrets";

/// `.grain/` directory name in the data directory.
pub const GRAIN_DIR_NAME: &str = ".grain";

/// Filesystem-safe maximum filename length in bytes (slug target).
pub const MAX_SLUG_BYTES: usize = 120;

/// Maximum number of `-N` suffix attempts before `E_CONFLICT`.
pub const MAX_SLUG_SUFFIX: u32 = 999;

/// Fixed `notes_scan` fallback budget defaults (appendix A).
pub const SUBSTRING_BUDGET_MS_DEFAULT: u64 = 150;
pub const SUBSTRING_ALWAYS_BUDGET_MS_DEFAULT: u64 = 600;
pub const SUBSTRING_AUTO_MAX_DOCS_DEFAULT: u64 = 15_000;

/// Default index `maxSegments` before maintenance merges.
pub const INDEX_MAX_SEGMENTS_DEFAULT: u64 = 8;

/// Default daemon startup timeout in seconds.
pub const DAEMON_START_TIMEOUT_SECONDS: u64 = 120;

/// Graceful shutdown budget (seconds) from §4.3.
pub const SHUTDOWN_BUDGET_SECONDS: u64 = 5;

/// Bounded filesystem retry count (Windows sharing violations).
pub const FS_RETRY_ATTEMPTS: u32 = 5;
pub const FS_RETRY_MIN_MS: u64 = 50;
pub const FS_RETRY_MAX_MS: u64 = 1000;

/// `notes_scan` sidecar sample cap kept in `health.json`.
pub const HEALTH_SAMPLE_CAP: usize = 1000;

// ---------------------------------------------------------------------------
// Secret entries (`docs/architecture.md` §5.3/§6.6/§7.2)
//
// These are the single source of truth for the `p1-secrets-agent` format core.
// `vault::crypto` already encodes the same payload v1 contract for the landed
// vault primitives; `secrets::payload` uses these constants and cross-checks
// that the two definitions cannot drift without a test failure.
// ---------------------------------------------------------------------------

/// Secret entry block / plaintext payload format version (`§5.12`).
pub const SECRET_FORMAT_VERSION: u32 = 1;

/// AAD domain prefix for an entry inside the data directory (`§5.3`).
pub const SECRET_AAD_DOMAIN: &str = "main:v1";

/// Fenced code block language tag inside `secrets/<slug>.md` (`§5.3`).
pub const SECRET_BLOCK_FENCE: &str = "grain-secret";

/// AES-256-GCM nonce length of an entry block (`§5.3`: 12 bytes).
pub const SECRET_NONCE_BYTES: usize = 12;

/// AES-256-GCM detached tag length of an entry block (`§5.3`: 16 bytes).
pub const SECRET_TAG_BYTES: usize = 16;

/// Maximum size of one decrypted payload field value (`§5.3`: 8 KiB).
pub const SECRET_MAX_FIELD_VALUE_BYTES: usize = 8 * 1024;

/// Maximum size of the whole serialized decrypted payload (`§5.3`: 16 KiB).
pub const SECRET_MAX_PAYLOAD_BYTES: usize = 16 * 1024;

/// Maximum characters of a payload field key (`^[a-z][a-z0-9_-]{0,63}$`, `§5.3`).
pub const SECRET_MAX_FIELD_KEY_CHARS: usize = 64;

/// Minimum number of refs accepted by `secret_resolve` (`§6.6`/§7.2: 1–50).
pub const SECRET_REFS_MIN: usize = 1;

/// Maximum number of refs accepted by `secret_resolve` (`§6.6`/§7.2: 1–50).
pub const SECRET_REFS_MAX: usize = 50;

/// Frontmatter fields that may be plaintext in a secret entry (`§5.3`).
pub const SECRET_FRONTMATTER_FIELDS: [&str; 3] = ["title", "created", "updated"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_the_stateless_revision() {
        assert_eq!(PROTOCOL_VERSION, "2026-07-28");
    }

    /// P0 knowledge tools stay exactly eight (not silently deleted); the P1
    /// surface adds `kb_status` + the five `secret_*` tools and must still not
    /// expose `staging_*` (`§7.2`, task 4.1).
    #[test]
    fn p1_tool_surface_is_exactly_fourteen() {
        assert_eq!(KB_TOOLS.len(), 8);
        for name in KB_TOOLS {
            assert!(name.starts_with("kb_"));
        }
        for forbidden in FORBIDDEN_P0_TOOLS {
            assert!(!KB_TOOLS.contains(&forbidden));
        }
        assert_eq!(P1_TOOLS.len(), 14);
        assert_eq!(SECRET_TOOLS.len(), 5);
        for name in KB_TOOLS {
            assert!(P1_TOOLS.contains(&name), "missing kb tool {name}");
        }
        assert!(P1_TOOLS.contains(&"kb_status"));
        for name in SECRET_TOOLS {
            assert!(P1_TOOLS.contains(&name), "missing secret tool {name}");
        }
        for forbidden in STAGING_TOOLS {
            assert!(
                !P1_TOOLS.contains(&forbidden),
                "staging tool must not be exposed: {forbidden}"
            );
        }
        // No tool name appears twice (a duplicate would still pass a set check).
        for (index, name) in P1_TOOLS.iter().enumerate() {
            assert!(
                !P1_TOOLS[..index].contains(name),
                "duplicate tool in P1 surface: {name}"
            );
        }
    }

    #[test]
    fn limits_match_architecture() {
        assert_eq!(MAX_BODY_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_TITLE_CHARS, 200);
        assert_eq!(MAX_LIST_ITEMS, 32);
        assert_eq!(MAX_LIST_ITEM_CHARS, 200);
        assert_eq!(IPC_LINE_MAX_BYTES, 32 * 1024 * 1024);
        assert_eq!(MCP_BODY_MAX_BYTES, 20 * 1024 * 1024);
        assert_eq!(SEARCH_LIMIT_DEFAULT, 20);
        assert_eq!(SEARCH_LIMIT_MAX, 100);
        assert_eq!(LIST_LIMIT_DEFAULT, 100);
        assert_eq!(LIST_LIMIT_MAX, 1000);
    }

    #[test]
    fn frontmatter_order_is_fixed() {
        assert_eq!(
            FRONTMATTER_FIELD_ORDER,
            ["title", "project", "type", "tags", "keywords", "created", "updated"]
        );
    }

    /// `docs/architecture.md` §5.3/§6.6/§7.2: the secret format limits are a
    /// stable contract consumed by `secrets::payload`/`secrets::refs`.
    #[test]
    fn secret_format_limits_match_architecture() {
        assert_eq!(SECRET_FORMAT_VERSION, 1);
        assert_eq!(SECRET_AAD_DOMAIN, "main:v1");
        assert_eq!(SECRET_BLOCK_FENCE, "grain-secret");
        assert_eq!(SECRET_NONCE_BYTES, 12);
        assert_eq!(SECRET_TAG_BYTES, 16);
        assert_eq!(SECRET_MAX_FIELD_VALUE_BYTES, 8 * 1024);
        assert_eq!(SECRET_MAX_PAYLOAD_BYTES, 16 * 1024);
        assert_eq!(SECRET_MAX_FIELD_KEY_CHARS, 64);
        assert_eq!(SECRET_REFS_MIN, 1);
        assert_eq!(SECRET_REFS_MAX, 50);
        assert_eq!(SECRET_FRONTMATTER_FIELDS, ["title", "created", "updated"]);
        // The "whole payload" limit must leave room for the per-field limit.
        const { assert!(SECRET_MAX_PAYLOAD_BYTES > SECRET_MAX_FIELD_VALUE_BYTES) };
        // `secret_set` reuses the note slug suffix range `-2`…`-999` (§5.3).
        assert_eq!(MAX_SLUG_SUFFIX, 999);
        const { assert!(SECRET_REFS_MIN <= SECRET_REFS_MAX) };
    }
}
