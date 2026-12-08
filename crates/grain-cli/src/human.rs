//! Human-readable rendering for CLI results (`docs/architecture.md` §7.7).
//!
//! stdout only carries results. The helpers here are pure formatting so the
//! script contract stays in the JSON types from `grain-core::types`; human
//! output is explicitly allowed to change.

use grain_core::error::SearchReason;
use grain_core::types::{
    DiskUsage, IndexStatus, Note, SearchResult, SubstringScan, SuggestedAction,
};
use serde_json::Value;

use crate::{
    AuditCmd, AuditSub, Command, DaemonCmd, DaemonSub, DiskCmd, DiskSub, DoctorCmd, DoctorSub,
    DriftCmd, DriftSub, IndexCmd, IndexSub, McpCmd, McpSub, NotesCmd, NotesSub, SecretCmd,
    SecretSub, SettingsCmd, SettingsSub, TrashCmd, TrashSub, VaultAgentCmd, VaultAgentSub,
    VaultCmd, VaultSub,
};

/// `true` when the command was invoked with `--json` (only registered on
/// documented read-only commands plus `bench`).
pub(crate) fn json_mode(command: &Command) -> bool {
    match command {
        Command::Notes(NotesCmd { command }) => match command {
            NotesSub::List { json, .. }
            | NotesSub::Get { json, .. }
            | NotesSub::Search { json, .. } => *json,
        },
        Command::Index(IndexCmd { command }) => match command {
            IndexSub::Status { json } => *json,
            IndexSub::Rebuild { .. } => false,
        },
        Command::Doctor(DoctorCmd { command }) => match command {
            DoctorSub::Check { json, .. } => *json,
        },
        Command::Settings(SettingsCmd { command }) => match command {
            SettingsSub::Get { json, .. } => *json,
            SettingsSub::Set { .. } => false,
        },
        Command::Daemon(DaemonCmd { command }) => match command {
            DaemonSub::Logs { .. }
            | DaemonSub::Start { .. }
            | DaemonSub::Ensure
            | DaemonSub::Status
            | DaemonSub::Stop
            | DaemonSub::Restart
            | DaemonSub::SetPort { .. } => false,
        },
        Command::Mcp(McpCmd { command }) => match command {
            McpSub::Info { json } => *json,
            McpSub::RotateToken | McpSub::Stdio => false,
        },
        Command::Drift(DriftCmd { command }) => match command {
            DriftSub::List { json, .. } | DriftSub::Show { json, .. } => *json,
            DriftSub::Restore { .. } | DriftSub::Purge { .. } => false,
        },
        Command::Trash(TrashCmd { command }) => match command {
            TrashSub::List { json, .. } => *json,
            TrashSub::Restore { .. } | TrashSub::Purge { .. } => false,
        },
        Command::Disk(DiskCmd { command }) => match command {
            DiskSub::Usage { json } => *json,
        },
        Command::Audit(AuditCmd { command }) => match command {
            AuditSub::Tail { json, .. } | AuditSub::Summary { json } => *json,
        },
        Command::Vault(VaultCmd { command }) => match command {
            VaultSub::Status { json }
            | VaultSub::List { json, .. }
            | VaultSub::Get { json, .. } => *json,
            VaultSub::Init { .. }
            | VaultSub::Unlock { .. }
            | VaultSub::Lock
            | VaultSub::Passwd { .. } => false,
            VaultSub::Agent(VaultAgentCmd { command }) => match command {
                VaultAgentSub::List { json } => *json,
                VaultAgentSub::Create { .. } | VaultAgentSub::Revoke { .. } => false,
            },
        },
        Command::Secret(SecretCmd { command }) => match command {
            SecretSub::List { json, .. } | SecretSub::Get { json, .. } => *json,
            SecretSub::Set { .. } | SecretSub::Delete { .. } => false,
        },
        Command::Sync(cmd) => match &cmd.command {
            crate::SyncSub::Status { json } | crate::SyncSub::Doctor { json } => *json,
            crate::SyncSub::Init { .. }
            | crate::SyncSub::Config { .. }
            | crate::SyncSub::Pull
            | crate::SyncSub::Push
            | crate::SyncSub::TrustHost { .. } => false,
        },
        Command::Backup(_) => false,
        Command::Skill | Command::Bench(_) => false,
    }
}

/// `true` for `notes search`, the only command whose zero-hit maps to exit 1.
pub(crate) fn is_search(command: &Command) -> bool {
    matches!(
        command,
        Command::Notes(NotesCmd {
            command: NotesSub::Search { .. }
        })
    )
}

/// Human-readable byte count with binary units.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes < TIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.1} TiB", bytes as f64 / TIB as f64)
    }
}

/// Render a settings value for humans: strings verbatim, everything else as
/// compact JSON.
pub(crate) fn format_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

/// Collapse a snippet to a single line for the human list view.
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' || ch == ' ' {
            if !last_space && !out.is_empty() {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim_end().to_string()
}

/// Derive the honest zero-hit reason from a successful-but-empty search result.
pub(crate) fn search_zero_reason(result: &SearchResult) -> SearchReason {
    if result.index_stale {
        return SearchReason::IndexStale;
    }
    match result.substring_scan {
        SubstringScan::Skipped => SearchReason::FallbackSkipped,
        SubstringScan::Truncated => SearchReason::FallbackTruncated,
        SubstringScan::Scanned => SearchReason::NoResults,
    }
}

/// Repair command suggested by `index status` (`suggestedAction`).
pub(crate) fn suggested_action_hint(action: SuggestedAction) -> &'static str {
    match action {
        SuggestedAction::None => "无需操作",
        SuggestedAction::IndexRebuild => "grain index rebuild",
        SuggestedAction::RestoreDrift => "grain drift list（确认后 restore）",
        SuggestedAction::AcceptExternal => "grain index rebuild --accept-external",
        SuggestedAction::Doctor => "grain doctor check",
    }
}

/// Render an authoritative note as its Markdown form (frontmatter + body).
///
/// Uses the shared serializer so `notes get` and the write path agree on field
/// order (`docs/architecture.md` §5.2).
pub(crate) fn render_note_markdown(note: &Note) -> String {
    let frontmatter = grain_core::notes::Frontmatter {
        title: note.title.clone(),
        project: note.project.clone(),
        note_type: note.note_type.clone(),
        tags: note.tags.clone(),
        keywords: note.keywords.clone(),
        created: note.created.clone(),
        updated: note.updated.clone(),
        unknown: Vec::new(),
    };
    let bytes = grain_core::notes::render_note(&frontmatter, &note.body);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Multi-line human summary for `index status`.
pub(crate) fn format_index_status(status: &IndexStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!("initialized: {}\n", status.initialized));
    out.push_str(&format!("schemaVersion: {}\n", status.schema_version));
    out.push_str(&format!("rowCount: {}\n", status.row_count));
    out.push_str(&format!("secretCount: {}\n", status.secret_count));
    out.push_str(&format!("indexReady: {}\n", status.index_ready));
    out.push_str(&format!("state: {}\n", status.state.as_str()));
    out.push_str(&format!("pendingCount: {}\n", status.pending_count));
    out.push_str(&format!("unindexedCount: {}\n", status.unindexed_count));
    out.push_str(&format!("driftCount: {}\n", status.drift_count));
    out.push_str(&format!("trashCount: {}\n", status.trash_count));
    out.push_str(&format!("segments: {}\n", status.segments));
    out.push_str(&format!(
        "lastRebuildAt: {}\n",
        status.last_rebuild_at.as_deref().unwrap_or("（无）")
    ));
    out.push_str(&format!(
        "lastRebuildResult: {}\n",
        status.last_rebuild_result.as_deref().unwrap_or("（无）")
    ));
    out.push_str(&format!(
        "suggestedAction: {}（{}）\n",
        status.suggested_action.as_str(),
        suggested_action_hint(status.suggested_action)
    ));
    out
}

/// Multi-line human summary for `disk usage`.
///
/// Shows the effective quota limits next to the measured bytes and marks
/// over-limit categories with the documented remediation command. Healthy
/// output stays concise (no markers, no commands). The numbers come from the
/// same `quota` object serialized by `--json` so the two cannot disagree.
pub(crate) fn format_disk_usage(usage: &DiskUsage) -> String {
    let quota = &usage.quota;
    let mut out = String::new();
    out.push_str(&format!("dataDir: {}\n", usage.data_dir));
    out.push_str(&format!("notes: {}\n", format_bytes(usage.notes)));
    out.push_str(&format!("secrets: {}\n", format_bytes(usage.secrets)));
    out.push_str(&format!("authority: {}\n", format_bytes(usage.authority)));
    out.push_str(&format!("objects: {}\n", format_bytes(usage.objects)));
    out.push_str(&format!("index: {}\n", format_bytes(usage.index)));
    out.push_str(&format!("audit: {}\n", format_bytes(usage.audit)));
    out.push_str(&format!(
        "drift: {} / {}（keepDays={}）{}\n",
        format_bytes(usage.drift),
        format_bytes(quota.drift.max_bytes),
        quota.drift.keep_days,
        limit_marker(quota.drift.over, "over limit — 运行 grain drift purge")
    ));
    out.push_str(&format!(
        "trash: {} / {}（keepDays={}）{}\n",
        format_bytes(usage.trash),
        format_bytes(quota.trash.max_bytes),
        quota.trash.keep_days,
        limit_marker(quota.trash.over, "over limit — 运行 grain trash purge")
    ));
    out.push_str(&format!("shares: {}\n", format_bytes(usage.shares)));
    out.push_str(&format!(
        "backup: {}（备份限额：maxBytes={}，partMaxBytes={}，maxParts={}）\n",
        format_bytes(usage.backup),
        format_bytes(quota.backup.max_bytes),
        format_bytes(quota.backup.part_max_bytes),
        quota.backup.max_parts
    ));
    let free_note = if usage.free_bytes == 0 {
        "（无法查询剩余空间或磁盘已满）"
    } else {
        ""
    };
    out.push_str(&format!(
        "freeBytes: {} / minFreeBytes={}{}{}\n",
        format_bytes(usage.free_bytes),
        format_bytes(quota.storage.min_free_bytes),
        free_note,
        limit_marker(
            quota.storage.below,
            "below limit — 释放磁盘空间或调低 storage.minFreeBytes"
        )
    ));
    out
}

/// ` over limit`/` below limit` suffix, empty when healthy.
fn limit_marker(active: bool, text: &str) -> String {
    if active {
        format!(" {text}")
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use grain_core::storage::quota::{BackupLimits, CategoryQuota, QuotaReport, StorageQuota};
    use grain_core::types::{IndexHealthState, SearchHit, SearchResult, SubstringScan};

    fn cli(args: &[&str]) -> crate::Cli {
        crate::Cli::try_parse_from(std::iter::once("grain").chain(args.iter().copied()))
            .unwrap_or_else(|error| panic!("parse {args:?}: {error}"))
    }

    #[test]
    fn json_mode_only_for_documented_read_only_commands() {
        assert!(json_mode(&cli(&["notes", "list", "--json"]).command));
        assert!(json_mode(&cli(&["notes", "get", "a.md", "--json"]).command));
        assert!(json_mode(&cli(&["notes", "search", "q", "--json"]).command));
        assert!(json_mode(&cli(&["index", "status", "--json"]).command));
        assert!(json_mode(
            &cli(&["doctor", "check", "--deep", "--json"]).command
        ));
        assert!(json_mode(&cli(&["settings", "get", "--json"]).command));
        assert!(json_mode(&cli(&["mcp", "info", "--json"]).command));
        assert!(json_mode(&cli(&["drift", "list", "--json"]).command));
        assert!(json_mode(
            &cli(&["drift", "show", "20260101T000000Z", "--json"]).command
        ));
        assert!(json_mode(&cli(&["trash", "list", "--json"]).command));
        assert!(json_mode(&cli(&["disk", "usage", "--json"]).command));

        assert!(!json_mode(&cli(&["index", "rebuild"]).command));
        assert!(!json_mode(
            &cli(&["settings", "set", "daemon.port", "47821"]).command
        ));
        assert!(!json_mode(&cli(&["daemon", "status"]).command));
        assert!(!json_mode(&cli(&["mcp", "rotate-token"]).command));
        assert!(!json_mode(
            &cli(&["drift", "restore", "ts", "path"]).command
        ));
        assert!(!json_mode(&cli(&["trash", "restore", "id"]).command));
        assert!(!json_mode(&cli(&["skill"]).command));
        assert!(!json_mode(&cli(&["bench", "--json"]).command));
    }

    #[test]
    fn search_detection_is_exact() {
        assert!(is_search(&cli(&["notes", "search", "q"]).command));
        assert!(!is_search(&cli(&["notes", "list"]).command));
        assert!(!is_search(&cli(&["notes", "get", "a.md"]).command));
    }

    #[test]
    fn bytes_are_rendered_with_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn values_render_strings_verbatim_and_others_as_json() {
        assert_eq!(format_value(&Value::String("git".into())), "git");
        assert_eq!(format_value(&Value::Bool(true)), "true");
        assert_eq!(format_value(&serde_json::json!({"a": 1})), r#"{"a":1}"#);
    }

    #[test]
    fn one_line_collapses_whitespace() {
        assert_eq!(one_line("hello\nworld\t!"), "hello world !");
        assert_eq!(one_line("  中文\n内容  "), "中文 内容");
    }

    #[test]
    fn zero_hit_reason_follows_completeness_flags() {
        let base = SearchResult {
            hits: Vec::new(),
            index_stale: false,
            substring_scan: SubstringScan::Scanned,
            total_hits: 0,
        };
        assert_eq!(search_zero_reason(&base), SearchReason::NoResults);

        let mut stale = base.clone();
        stale.index_stale = true;
        stale.substring_scan = SubstringScan::Skipped;
        assert_eq!(search_zero_reason(&stale), SearchReason::IndexStale);

        let mut skipped = base.clone();
        skipped.substring_scan = SubstringScan::Skipped;
        assert_eq!(search_zero_reason(&skipped), SearchReason::FallbackSkipped);

        let mut truncated = base;
        truncated.substring_scan = SubstringScan::Truncated;
        assert_eq!(
            search_zero_reason(&truncated),
            SearchReason::FallbackTruncated
        );
    }

    #[test]
    fn suggested_action_hints_are_actionable() {
        assert_eq!(suggested_action_hint(SuggestedAction::None), "无需操作");
        assert!(suggested_action_hint(SuggestedAction::IndexRebuild).contains("index rebuild"));
        assert!(
            suggested_action_hint(SuggestedAction::AcceptExternal).contains("--accept-external")
        );
    }

    #[test]
    fn index_status_rendering_mentions_state_and_repair_command() {
        let status = IndexStatus {
            initialized: true,
            schema_version: 1,
            row_count: 7,
            secret_count: 0,
            index_ready: false,
            state: IndexHealthState::Degraded,
            pending_count: 1,
            unindexed_count: 2,
            drift_count: 3,
            trash_count: 4,
            last_rebuild_at: None,
            last_rebuild_result: None,
            suggested_action: SuggestedAction::IndexRebuild,
            segments: 2,
        };
        let text = format_index_status(&status);
        assert!(text.contains("state: degraded"));
        assert!(text.contains("rowCount: 7"));
        assert!(text.contains("grain index rebuild"));
    }

    #[test]
    fn disk_usage_rendering_lists_categories() {
        let usage = DiskUsage {
            data_dir: "C:\\Grain".into(),
            notes: 1024,
            ..DiskUsage::default()
        };
        let text = format_disk_usage(&usage);
        assert!(text.contains("dataDir: C:\\Grain"));
        assert!(text.contains("notes: 1.0 KiB"));
    }

    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;

    fn quota(trash: CategoryQuota, drift: CategoryQuota, storage: StorageQuota) -> QuotaReport {
        QuotaReport {
            trash,
            drift,
            storage,
            backup: BackupLimits {
                max_bytes: 128 * GIB,
                part_max_bytes: 2 * GIB,
                max_parts: 64,
            },
        }
    }

    #[test]
    fn disk_usage_human_healthy_stays_concise() {
        let usage = DiskUsage {
            data_dir: "C:\\Grain".into(),
            trash: 1024,
            free_bytes: 100 * GIB,
            quota: quota(
                CategoryQuota::measure(1024, GIB, 30),
                CategoryQuota::measure(0, 512 * MIB, 30),
                StorageQuota::measure(Some(100 * GIB), 256 * MIB, 7),
            ),
            ..DiskUsage::default()
        };
        let text = format_disk_usage(&usage);
        assert!(text.contains("drift: 0 B / 512.0 MiB（keepDays=30）"));
        assert!(text.contains("trash: 1.0 KiB / 1.0 GiB（keepDays=30）"));
        assert!(text.contains("freeBytes: 100.0 GiB / minFreeBytes=256.0 MiB"));
        assert!(text.contains("backup: 0 B（备份限额：maxBytes=128.0 GiB"));
        assert!(
            !text.contains("over limit"),
            "healthy output must not mark over: {text}"
        );
        assert!(
            !text.contains("below limit"),
            "healthy output must not mark below: {text}"
        );
        assert!(!text.contains("grain trash purge"));
        assert!(!text.contains("grain drift purge"));
    }

    #[test]
    fn disk_usage_human_marks_over_limit_with_remediation() {
        let usage = DiskUsage {
            data_dir: "C:\\Grain".into(),
            drift: GIB,
            trash: 2 * GIB,
            free_bytes: 100 * GIB,
            quota: quota(
                CategoryQuota::measure(2 * GIB, GIB, 30),
                CategoryQuota::measure(GIB, 512 * MIB, 30),
                StorageQuota::measure(Some(100 * GIB), 256 * MIB, 7),
            ),
            ..DiskUsage::default()
        };
        let text = format_disk_usage(&usage);
        assert!(
            text.contains(
                "trash: 2.0 GiB / 1.0 GiB（keepDays=30） over limit — 运行 grain trash purge"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "drift: 1.0 GiB / 512.0 MiB（keepDays=30） over limit — 运行 grain drift purge"
            ),
            "{text}"
        );
        assert!(!text.contains("below limit"));
    }

    #[test]
    fn disk_usage_human_marks_low_free_space() {
        let usage = DiskUsage {
            data_dir: "C:\\Grain".into(),
            free_bytes: 100 * MIB,
            quota: quota(
                CategoryQuota::measure(0, GIB, 30),
                CategoryQuota::measure(0, 512 * MIB, 30),
                StorageQuota::measure(Some(100 * MIB), 256 * MIB, 7),
            ),
            ..DiskUsage::default()
        };
        let text = format_disk_usage(&usage);
        assert!(
            text.contains(
                "freeBytes: 100.0 MiB / minFreeBytes=256.0 MiB below limit — 释放磁盘空间或调低 storage.minFreeBytes"
            ),
            "{text}"
        );
        assert!(!text.contains("over limit"));
    }

    #[test]
    fn disk_usage_human_marks_zero_free_space_as_unknown() {
        let usage = DiskUsage {
            data_dir: "C:\\Grain".into(),
            free_bytes: 0,
            quota: quota(
                CategoryQuota::measure(0, GIB, 30),
                CategoryQuota::measure(0, 512 * MIB, 30),
                StorageQuota::measure(None, 256 * MIB, 7),
            ),
            ..DiskUsage::default()
        };
        let text = format_disk_usage(&usage);
        assert!(
            text.contains("freeBytes: 0 B / minFreeBytes=256.0 MiB（无法查询剩余空间或磁盘已满）"),
            "{text}"
        );
        assert!(
            !text.contains("below limit"),
            "unknown must not be reported as below"
        );
    }

    #[test]
    fn search_hit_rendering_uses_single_line_snippets() {
        let hit = SearchHit {
            path: "notes/grain/a.md".into(),
            title: "A".into(),
            project: "grain".into(),
            tags: Vec::new(),
            keywords: Vec::new(),
            snippet: "第一行\n第二行".into(),
            score: Some(1.5),
        };
        assert_eq!(one_line(&hit.snippet), "第一行 第二行");
    }

    #[test]
    fn note_markdown_uses_the_shared_frontmatter_serializer() {
        let note = Note {
            path: "notes/grain/连接池.md".into(),
            title: "连接池".into(),
            project: "grain".into(),
            note_type: Some("experience".into()),
            tags: vec!["rust".into()],
            keywords: vec!["sql".into()],
            created: "2026-12-05".into(),
            updated: "2026-12-05".into(),
            body: "正文内容\n".into(),
        };
        let markdown = render_note_markdown(&note);
        assert!(markdown.starts_with("---\n"), "markdown={markdown}");
        assert!(markdown.contains("title: 连接池"), "markdown={markdown}");
        assert!(markdown.contains("正文内容"), "markdown={markdown}");
    }
}
