//! Canonical `data.context.reason` values produced by the sync/SSH surface.
//!
//! `docs/architecture.md` §7.5 is the single source of truth for the documented
//! set; this table is the code-side mirror and is checked against the doc by
//! `reason_table_matches_architecture`. The `reason_literals_are_all_registered`
//! test scans this module's sibling sources and fails on any unregistered
//! `io_reason("…")`/`with_reason("…")` literal, so a new reason cannot appear
//! silently. The sync-related literals of the `grain-server`/`grain-cli` surfaces
//! are mirrored by `sync_surface_reasons_are_registered` (server `ipc.rs`) and
//! `sync_cli_reason_literals_are_registered` (CLI `commands/sync.rs`).

/// Stable reasons produced by `crates/grain-core/src/sync/**` (and the SSH
/// helpers) and documented in `docs/architecture.md` §7.5.
pub const ALL: &[&str] = &[
    // Git subprocess / repository state (`E_IO`).
    "git_unavailable",
    "timeout",
    "git_failed",
    "git_spawn",
    "paths_overflow",
    "sync_converge",
    "sync_read",
    "sync_state_encode",
    "sync_result_decode",
    "index",
    "dir_fsync_failed",
    // SSH trust (`E_IO`).
    "ssh_unavailable",
    "ssh_keyscan_failed",
    "ssh_fingerprint_failed",
    "ssh_tool_io",
    "ssh_tool_failed",
    "known_hosts_read",
    // Usage/conflict/state reasons (`E_INVALID`/`E_CONFLICT`/`E_BUSY`).
    "remote_missing",
    "detached_head",
    "no_commits",
    "non_fast_forward",
    "not_ssh_remote",
    "host_key_changed",
    "confirmation_required",
    "window_stuck",
    "maintenance",
    "sync_busy",
    "sync_not_configured",
];

/// `E_BUSY` reason for a second sync operation while one is already running
/// (`§6.7` single-flight gate; documented in `§7.5`).
pub const SYNC_BUSY: &str = "sync_busy";

/// True when `reason` is part of the documented sync/SSH reason set.
pub fn is_registered(reason: &str) -> bool {
    ALL.contains(&reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The documented sync/SSH reason tokens from `docs/architecture.md` §7.5.
    fn documented_reasons() -> Vec<String> {
        let architecture = include_str!("../../../../docs/architecture.md");
        let mut tokens: Vec<String> = Vec::new();
        for line in architecture.lines() {
            if !line.contains("同步（`sync.*`）") {
                continue;
            }
            let mut rest = line;
            while let Some(start) = rest.find('`') {
                let after = &rest[start + 1..];
                let Some(end) = after.find('`') else { break };
                let token = &after[..end];
                rest = &after[end + 1..];
                for candidate in token.split(['|', '、', ',', ' ']) {
                    let candidate = candidate.trim();
                    if !candidate.is_empty()
                        && candidate
                            .chars()
                            .all(|character| character.is_ascii_lowercase() || character == '_')
                    {
                        tokens.push(candidate.to_string());
                    }
                }
            }
        }
        tokens.sort();
        tokens.dedup();
        tokens
    }

    #[test]
    fn reason_table_matches_architecture() {
        let documented = documented_reasons();
        assert!(!documented.is_empty(), "§7.5 同步 reason 列表未找到");
        let mut table: Vec<String> = ALL.iter().map(|reason| reason.to_string()).collect();
        table.sort();
        table.dedup();
        for reason in &table {
            assert!(
                documented.contains(reason),
                "reason `{reason}` 未写入 docs/architecture.md §7.5"
            );
        }
        for reason in &documented {
            assert!(
                table.contains(reason),
                "docs/architecture.md §7.5 的 `{reason}` 不在代码 reason 常量表中"
            );
        }
        // Diagnostic truncation is an internal flag now, never a context.reason.
        assert!(!documented.contains(&"output_truncated".to_string()));
    }

    #[test]
    fn reason_literals_are_all_registered() {
        let sources = [
            ("git.rs", include_str!("git.rs")),
            ("ssh.rs", include_str!("ssh.rs")),
            ("ops.rs", include_str!("ops.rs")),
            ("window.rs", include_str!("window.rs")),
            ("mod.rs", include_str!("mod.rs")),
            ("state.rs", include_str!("state.rs")),
        ];
        for (name, source) in sources {
            for (needle, ruler) in [
                ("io_reason(\"", "io_reason"),
                ("with_reason(\"", "with_reason"),
            ] {
                let mut rest = source;
                while let Some(index) = rest.find(needle) {
                    let after = &rest[index + needle.len()..];
                    let Some(end) = after.find('"') else { break };
                    let reason = &after[..end];
                    rest = &after[end + 1..];
                    assert!(
                        is_registered(reason),
                        "{name} 使用了未登记的 {ruler} reason `{reason}`；\
                         请登记到 sync/reasons.rs 与 docs/architecture.md §7.5 或改用已登记 reason"
                    );
                }
            }
        }
    }
}
