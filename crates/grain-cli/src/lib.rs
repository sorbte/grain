//! Grain CLI (`docs/architecture.md` §7.1/§7.7).
//!
//! The CLI parses arguments and delegates read/write/management operations to
//! the daemon over local IPC; it never opens the authority database. Only
//! documented control commands (`daemon start/status/stop/logs/set-port`,
//! `bench`, `skill`) run locally.
//!
//! Contract highlights:
//! - global `--data-dir` is accepted at any command depth, `--version` only at
//!   the top level, help is hierarchical and unknown commands/options exit 2;
//! - `--json` is registered only on documented read-only commands (plus
//!   `bench`), so a write command carrying `--json` is an unknown option (exit 2);
//! - stdout carries results only, diagnostics go to stderr, and exit codes are
//!   0 success / 1 `notes search` zero-hit / 2 usage or `E_INVALID` /
//!   3 every other runtime error and doctor findings.

// `GrainError` is the stable CLI/IPC/MCP error contract (its JSON shape is
// documented in §7.5); boxing it would change that shared public API, so the
// size lint is allowed crate-wide instead of reshaping the shared type.
#![allow(clippy::result_large_err)]

use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand};

pub mod output;

mod commands;
mod human;

/// Top-level `grain` command.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "grain",
    version,
    about = "Grain：本地优先的 AI 个人知识库（Markdown 事实源，单一 daemon 写者）",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Data directory (defaults to GRAIN_HOME or ~/Grain).
    #[arg(long = "data-dir", global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Notes read commands.
    Notes(NotesCmd),
    /// Search index status and rebuild.
    Index(IndexCmd),
    /// Diagnostics.
    Doctor(DoctorCmd),
    /// Local settings.
    Settings(SettingsCmd),
    /// Daemon lifecycle.
    Daemon(DaemonCmd),
    /// MCP info, token rotation and stdio proxy.
    Mcp(McpCmd),
    /// Drift evidence.
    Drift(DriftCmd),
    /// Trash.
    Trash(TrashCmd),
    /// Disk usage.
    Disk(DiskCmd),
    /// Read-only audit log queries (`tail`/`summary`).
    ///
    /// 审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。
    Audit(AuditCmd),
    /// Password vault (read-only status/list/agent list; write commands take
    /// secrets from stdin only).
    Vault(VaultCmd),
    /// Secret entries (`list`/`get`/`set`/`delete`; `get` is the same read
    /// surface as `vault get`, `list` the same metadata page as `vault list`).
    Secret(SecretCmd),
    /// Git sync backend (`init`/`config`/`pull`/`push`/`status`/`doctor`/`trust-host`).
    Sync(SyncCmd),
    /// Backup package export (`backup export`; import belongs to a later change).
    Backup(BackupCmd),
    /// Print the built-in usage manual (same source as MCP `kb_man`).
    Skill,
    /// Deterministic search/index benchmark in a temporary directory.
    Bench(BenchCmd),
}

#[derive(Debug, Clone, Args)]
pub struct NotesCmd {
    #[command(subcommand)]
    pub command: NotesSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum NotesSub {
    /// List notes by path (default limit 100, max 1000).
    List {
        #[arg(long)]
        project: Option<String>,
        /// Comma-separated tags; any match.
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Get one note by path (whole Markdown to stdout).
    Get {
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Search notes (zero hits exit 1 with an honest reason).
    Search {
        query: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct IndexCmd {
    #[command(subcommand)]
    pub command: IndexSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum IndexSub {
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Rebuild the index without blocking reads.
    Rebuild {
        #[arg(long)]
        accept_external: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct DoctorCmd {
    #[command(subcommand)]
    pub command: DoctorSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DoctorSub {
    /// Read-only unless --fix-acl; findings exit 3.
    Check {
        #[arg(long)]
        deep: bool,
        #[arg(long)]
        perf: bool,
        #[arg(long)]
        fix_acl: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct SettingsCmd {
    #[command(subcommand)]
    pub command: SettingsSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SettingsSub {
    Get {
        key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Set {
        key: String,
        value: String,
    },
}

#[derive(Debug, Clone, Args)]
pub struct DaemonCmd {
    #[command(subcommand)]
    pub command: DaemonSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DaemonSub {
    /// Start in background and wait for readiness.
    Start {
        #[arg(long)]
        foreground: bool,
    },
    /// Start if not running and wait for readiness.
    Ensure,
    /// Report status; exits 0 even when stopped.
    Status,
    /// Graceful stop; idempotent.
    Stop,
    Restart,
    Logs {
        #[arg(long)]
        follow: bool,
    },
    SetPort {
        port: u16,
    },
}

#[derive(Debug, Clone, Args)]
pub struct McpCmd {
    #[command(subcommand)]
    pub command: McpSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum McpSub {
    Info {
        #[arg(long)]
        json: bool,
    },
    /// Rotate the bearer token; old tokens stop working immediately.
    RotateToken,
    /// NDJSON stdio proxy for stdio-only clients.
    Stdio,
}

#[derive(Debug, Clone, Args)]
pub struct DriftCmd {
    #[command(subcommand)]
    pub command: DriftSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DriftSub {
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    Show {
        ts: String,
        #[arg(long)]
        json: bool,
    },
    Restore {
        ts: String,
        path: String,
    },
    Purge {
        #[arg(long)]
        older_than: Option<u64>,
    },
}

#[derive(Debug, Clone, Args)]
pub struct TrashCmd {
    #[command(subcommand)]
    pub command: TrashSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum TrashSub {
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    Restore {
        id: String,
    },
    Purge {
        #[arg(long)]
        older_than: Option<u64>,
    },
}

#[derive(Debug, Clone, Args)]
pub struct DiskCmd {
    #[command(subcommand)]
    pub command: DiskSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DiskSub {
    Usage {
        #[arg(long)]
        json: bool,
    },
}

/// Read-only audit log queries (`docs/architecture.md` §7.1/§7.7).
///
/// 审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。
/// 只读命令不修改、不轮转、不修复审计数据，也不创建 `notes/`/`secrets/` 用户骨架。
#[derive(Debug, Clone, Args)]
pub struct AuditCmd {
    #[command(subcommand)]
    pub command: AuditSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AuditSub {
    /// Most recent audit records in chronological order (default limit 100, max 1000).
    Tail {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Aggregate the retained audit trail.
    ///
    /// 审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。
    Summary {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct VaultCmd {
    #[command(subcommand)]
    pub command: VaultSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum VaultSub {
    /// Read-only vault status (exit 0 even when no vault exists).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// List plaintext entry metadata (`path/title/created/updated`); no unlock.
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Create the vault; password is read from stdin (never argv).
    Init {
        /// Read the initial password from stdin.
        #[arg(long = "password-stdin", required = true)]
        password_stdin: bool,
        /// Generate (when missing) or read (when present) a 48 B keyfile.
        #[arg(long, value_name = "PATH")]
        keyfile: Option<PathBuf>,
    },
    /// Unlock with exactly one credential; secrets are read from stdin.
    #[command(group(
        ArgGroup::new("credential")
            .required(true)
            .multiple(false)
            .args(["password_stdin", "recovery_code_stdin", "keyfile"])
    ))]
    Unlock {
        /// Read the master password from stdin.
        #[arg(long = "password-stdin")]
        password_stdin: bool,
        /// Read the recovery code from stdin (hyphens/whitespace/case ignored).
        #[arg(long = "recovery-code-stdin")]
        recovery_code_stdin: bool,
        /// Read a 48 B keyfile from this path (only the path is on argv).
        #[arg(long, value_name = "PATH")]
        keyfile: Option<PathBuf>,
    },
    /// Lock the vault and clear the in-memory DEK.
    Lock,
    /// Read one entry; plaintext is written to stdout only (same read surface
    /// as `secret get`, audit channel `cli`).
    Get {
        title: String,
        #[arg(long)]
        field: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change the master password; the new password is read from stdin.
    Passwd {
        /// Read the new password from stdin.
        #[arg(long = "new-password-stdin", required = true)]
        new_password_stdin: bool,
    },
    /// Agent credentials (list is read-only/no unlock; create/revoke are writes).
    Agent(VaultAgentCmd),
}

#[derive(Debug, Clone, Args)]
pub struct VaultAgentCmd {
    #[command(subcommand)]
    pub command: VaultAgentSub,
}

/// `grain secret ...` (`docs/architecture.md` §7.1/§7.7).
///
/// `secret get`/`vault get` and `secret list`/`vault list` are two names for the
/// same documented read surfaces; the mutations never accept field values on
/// argv (`secret set` reads the payload v1 JSON from stdin only).
#[derive(Debug, Clone, Args)]
pub struct SecretCmd {
    #[command(subcommand)]
    pub command: SecretSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SecretSub {
    /// List plaintext entry metadata (`path/title/created/updated`); no unlock.
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Read one entry; plaintext only on stdout, with a terminal-history warning
    /// on stderr.
    Get {
        title: String,
        #[arg(long)]
        field: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Replace an entry; the payload v1 JSON (`{"v":1,"fields":[...]}`) is read
    /// from stdin only (field values never enter argv).
    Set {
        title: String,
        /// Read the payload v1 JSON from stdin (`{"v":1,"fields":[...]}`).
        #[arg(long = "fields-stdin", required = true)]
        fields_stdin: bool,
    },
    /// Delete an entry (moved to the trash, recoverable).
    Delete { title: String },
}

#[derive(Debug, Clone, Subcommand)]
pub enum VaultAgentSub {
    /// List agent label/fingerprint/createdAt (no unlock needed).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Create an agent credential; the authorization code is printed once.
    Create {
        #[arg(long)]
        label: String,
    },
    /// Revoke an agent credential immediately.
    Revoke {
        #[arg(long)]
        label: String,
    },
}

/// `grain sync ...`: optional git synchronization backend (`docs/architecture.md`
/// §7.1). Only `status` and `doctor` accept `--json`; passing `--json` to a
/// state-changing sync command is an unknown option (exit 2).
#[derive(Debug, Clone, Args)]
pub struct SyncCmd {
    #[command(subcommand)]
    pub command: SyncSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SyncSub {
    /// Make the data directory the main repository (idempotent).
    Init {
        /// Remote URL (`git@host:repo`, `ssh://…`, `https://…`); required when no
        /// remote is configured yet.
        #[arg(long, value_name = "URL")]
        remote: Option<String>,
    },
    /// Update any subset of the `sync.*` settings (appendix A ranges).
    Config {
        /// `sync.backend` (`none|git`; `none` stops the scheduler and never
        /// spawns git).
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        /// `sync.auto`: enable/disable the periodic sync.
        #[arg(long, value_name = "BOOL", value_parser = clap::builder::BoolishValueParser::new())]
        auto: Option<bool>,
        /// `sync.intervalMinutes` (1–10080).
        #[arg(long, value_name = "MINUTES")]
        interval: Option<i64>,
        /// `sync.quietSeconds` (1–3600).
        #[arg(long, value_name = "SECONDS")]
        quiet: Option<i64>,
        /// `sync.pullOnStart`.
        #[arg(long = "pull-on-start", value_name = "BOOL", value_parser = clap::builder::BoolishValueParser::new())]
        pull_on_start: Option<bool>,
        /// `sync.opTimeoutSeconds` (1–3600).
        #[arg(long = "op-timeout", value_name = "SECONDS")]
        op_timeout: Option<i64>,
    },
    /// Pull from the configured remote (long task; never force).
    Pull,
    /// Push to the configured remote (non-fast-forward is `E_CONFLICT`).
    Push,
    /// Read-only sync status; never contacts the network.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Read-only sync diagnostics; findings exit 3.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show the remote host key fingerprint and (with `--yes`) trust it.
    #[command(name = "trust-host")]
    TrustHost {
        /// Write `.grain/known_hosts` after showing the fingerprint.
        #[arg(long)]
        yes: bool,
        /// Replace an existing host key entry.
        #[arg(long)]
        force: bool,
    },
}

/// `grain backup ...`: backup package commands (`docs/architecture.md` §6.8).
///
/// Export and import are write commands, so `--json` is not registered
/// (passing it is an unknown option, exit 2). Import is a long task: the default
/// path goes through `backup.import` IPC (daemon writer lock + maintenance
/// gate), `--offline` runs in this process under the exclusive data-directory
/// lock.
#[derive(Debug, Clone, Args)]
pub struct BackupCmd {
    #[command(subcommand)]
    pub command: BackupSub,
}

#[derive(Debug, Clone, Subcommand)]
pub enum BackupSub {
    /// Export a backup package (single `.zip` or split directory).
    ///
    /// Long task: no global request timeout. Existing targets require `--yes`
    /// (otherwise `E_CONFLICT`, exit 3).
    Export {
        /// `.zip` path for a single package, or a directory for a split package.
        #[arg(long, value_name = "ZIP|DIR")]
        out: PathBuf,
        /// Split volume limit override (1 MiB–64 GiB); a small value forces parts.
        #[arg(long = "part-max-bytes", value_name = "BYTES")]
        part_max_bytes: Option<u64>,
        /// Replace an existing target and remove stale old `part-NNNN.zip` volumes.
        #[arg(long)]
        yes: bool,
    },
    /// Import/restore a backup package (`--from <zip|dir>` or `--resume <restoreId>`).
    ///
    /// Default: daemon-side `backup.import` IPC (writer lock + maintenance gate).
    /// `--offline` runs in this process under the exclusive data-directory lock.
    /// `--curate` creates a pending curation scene; `--resume <restoreId>`
    /// applies the `curation.json` written into that scene.
    Import {
        /// `.zip` file or split-package directory (omit with `--resume`).
        #[arg(long, value_name = "ZIP|DIR")]
        from: Option<PathBuf>,
        /// Restore id of a pending `--curate` scene (phase 2 of the two-phase
        /// curation import).
        #[arg(long, value_name = "RESTOREID")]
        resume: Option<String>,
        /// `merge` (default) or `replace` (`replace` also needs `--yes`).
        #[arg(long, value_name = "MODE")]
        mode: Option<String>,
        /// `ours` / `theirs` / `keep-both` (merge conflicts only).
        #[arg(long = "on-conflict", value_name = "POLICY")]
        on_conflict: Option<String>,
        /// Only validate the package and create a pending curation scene.
        #[arg(long)]
        curate: bool,
        /// Run without a daemon over an exclusive data-directory lock.
        #[arg(long)]
        offline: bool,
        /// Explicit confirmation for `--mode replace` (moves the old data aside).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct BenchCmd {
    /// 生成确定性语料的文档数（`--corpus` 只读模式忽略此项）。
    #[arg(long, default_value_t = 2000)]
    pub docs: usize,
    /// 只读的真实语料目录（数据目录 `<dir>/notes/**/*.md` 或普通 Markdown 目录）：
    /// 不复制/不修改语料、不记录正文与绝对路径；缺失/不可读/非目录在测量前返回 E_INVALID。
    #[arg(long, value_name = "DIR")]
    pub corpus: Option<PathBuf>,
    /// 语料来源类别（bench JSON 只增 provenance 字段）：synthetic|public|operator。
    /// public/operator 需要配合 --corpus；public 还必须提供 --corpus-source-label 与
    /// --corpus-license-note。
    #[arg(long, value_name = "KIND")]
    pub corpus_source_kind: Option<String>,
    /// 语料来源说明（<=200 字符，不得含绝对路径/正文），仅在 --corpus 模式有效。
    #[arg(long, value_name = "TEXT")]
    pub corpus_source_label: Option<String>,
    /// 语料许可/使用说明（<=200 字符），仅在 --corpus 模式有效。
    #[arg(long, value_name = "TEXT")]
    pub corpus_license_note: Option<String>,
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[arg(long)]
    pub baseline: Option<PathBuf>,
    /// 基线比较容差倍率，默认 1.20：当前指标 > 基线 × 倍率 记为 regression。
    #[arg(
        long,
        default_value_t = grain_core::bench::DEFAULT_TOLERANCE,
        value_name = "FACTOR"
    )]
    pub tolerance: f64,
    #[arg(long)]
    pub json: bool,
}

/// How the binary should dispatch the parsed command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Ordinary CLI command executed through the daemon IPC surface.
    Run,
    /// `daemon start --foreground`: run the daemon in this process.
    DaemonForeground,
    /// `mcp stdio`: run the stdio proxy in this process.
    StdioProxy,
    /// `bench`: run the built-in benchmark in this process.
    Bench,
}

/// Parsed command + dispatch mode.
#[derive(Debug, Clone)]
pub struct Entry {
    pub cli: Cli,
    pub mode: Mode,
}

impl Entry {
    pub fn data_dir(&self) -> Option<PathBuf> {
        self.cli.data_dir.clone()
    }

    pub fn bench_options(&self) -> Option<grain_core::bench::BenchOptions> {
        match &self.cli.command {
            Command::Bench(bench) => Some(grain_core::bench::BenchOptions {
                docs: bench.docs,
                seed: 0x6772_6169_6e00_0001,
                out: bench.out.clone(),
                baseline: bench.baseline.clone(),
                corpus: bench.corpus.clone(),
                tolerance: bench.tolerance,
                source_kind: bench.corpus_source_kind.clone(),
                source_label: bench.corpus_source_label.clone(),
                license_note: bench.corpus_license_note.clone(),
            }),
            _ => None,
        }
    }
}

/// Parse process args and decide whether the command needs a daemon runtime.
pub fn parse_entry() -> Entry {
    match parse_entry_from(std::env::args_os()) {
        Ok(entry) => entry,
        Err(error) => exit_clap_error(error),
    }
}

/// Parse an explicit argument iterator (embedding/tests).
///
/// Help and version requests are returned as `Err` with clap's
/// `DisplayHelp`/`DisplayVersion` kinds; ordinary parse failures carry clap's
/// usage exit code 2.
pub fn parse_entry_from<I, T>(args: I) -> std::result::Result<Entry, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    let mode = dispatch_mode(&cli.command);
    Ok(Entry { cli, mode })
}

fn dispatch_mode(command: &Command) -> Mode {
    match command {
        Command::Daemon(DaemonCmd {
            command: DaemonSub::Start { foreground: true },
        }) => Mode::DaemonForeground,
        Command::Mcp(McpCmd {
            command: McpSub::Stdio,
        }) => Mode::StdioProxy,
        Command::Bench(_) => Mode::Bench,
        _ => Mode::Run,
    }
}

/// Print clap's message and exit with the documented status.
///
/// `--help`/`--version` go to stdout with exit 0; usage errors go to stderr
/// with exit 2 after listing the available commands (§7.1: unknown commands
/// print the available commands).
fn exit_clap_error(error: clap::Error) -> ! {
    use clap::error::ErrorKind;
    match error.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => error.exit(),
        _ => {
            let _ = error.print();
            eprintln!();
            eprintln!(
                "可用命令：notes, index, doctor, settings, daemon, mcp, drift, trash, disk, audit, vault, secret, sync, backup, skill, bench"
            );
            eprintln!("查看子命令选项：grain <命令> --help");
            std::process::exit(2);
        }
    }
}

/// Execute an ordinary command and return the documented exit code.
///
/// Only `Mode::Run` commands reach this function; `bench`, the foreground
/// daemon and the stdio proxy are dispatched by the `grain` binary before an
/// IPC call is ever attempted.
pub fn execute(cli: Cli) -> i32 {
    commands::execute(cli)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_tolerance_defaults_to_120_multiplier() {
        // `§9.3`: default tolerance is the multiplier 1.20 (not 0.20).
        let entry = parse_entry_from(["grain", "bench"]).expect("parse bench");
        assert_eq!(entry.mode, Mode::Bench);
        let options = entry.bench_options().expect("bench options");
        assert_eq!(options.tolerance, 1.20);
        assert_eq!(options.docs, 2000);
        assert!(options.baseline.is_none());

        // An explicit factor is passed through verbatim; contract validation
        // belongs to the core (invalid values become E_INVALID instead of
        // being silently replaced here).
        let entry =
            parse_entry_from(["grain", "bench", "--tolerance", "1.5"]).expect("parse bench 1.5");
        assert_eq!(entry.bench_options().expect("bench options").tolerance, 1.5);
        let entry =
            parse_entry_from(["grain", "bench", "--tolerance", "0.9"]).expect("parse bench 0.9");
        assert_eq!(entry.bench_options().expect("bench options").tolerance, 0.9);
    }

    #[test]
    fn bench_help_names_multiplier_and_default_120() {
        let error = parse_entry_from(["grain", "bench", "--help"])
            .expect_err("--help is surfaced as a clap DisplayHelp error");
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = error.to_string();
        assert!(
            help.contains("倍率") && help.contains("1.20"),
            "bench --help 应说明倍率与默认 1.20：{help}"
        );
        assert!(
            help.contains("--tolerance"),
            "bench --help 应列出 --tolerance：{help}"
        );
    }

    #[test]
    fn bench_corpus_provenance_flags_are_forwarded_and_documented() {
        // Design D5: only-add provenance flags are forwarded verbatim; the core
        // validates kinds/requirements (E_INVALID) before measuring.
        let entry = parse_entry_from([
            "grain",
            "bench",
            "--corpus",
            "C:/tmp/corpus",
            "--corpus-source-kind",
            "public",
            "--corpus-source-label",
            "public docs set A",
            "--corpus-license-note",
            "CC-BY-4.0",
        ])
        .expect("parse provenance flags");
        let options = entry.bench_options().expect("bench options");
        assert_eq!(options.corpus, Some(PathBuf::from("C:/tmp/corpus")));
        assert_eq!(options.source_kind.as_deref(), Some("public"));
        assert_eq!(options.source_label.as_deref(), Some("public docs set A"));
        assert_eq!(options.license_note.as_deref(), Some("CC-BY-4.0"));

        // Defaults stay untouched when the flags are absent.
        let entry = parse_entry_from(["grain", "bench"]).expect("parse bench");
        let options = entry.bench_options().expect("bench options");
        assert!(options.source_kind.is_none());
        assert!(options.source_label.is_none());
        assert!(options.license_note.is_none());

        let help = parse_entry_from(["grain", "bench", "--help"])
            .expect_err("--help is surfaced as a clap DisplayHelp error")
            .to_string();
        for flag in [
            "--corpus-source-kind",
            "--corpus-source-label",
            "--corpus-license-note",
        ] {
            assert!(help.contains(flag), "bench --help 应列出 {flag}：{help}");
        }
        assert!(
            help.contains("synthetic|public|operator"),
            "bench --help 应说明来源类别：{help}"
        );
    }

    #[test]
    fn bench_corpus_option_is_forwarded_and_documented() {
        // §7.1: `grain bench --corpus <dir>` is a registered CLI contract and is
        // forwarded verbatim; the core validates the path (E_INVALID) so this
        // layer must not pre-open or copy the corpus.
        let entry = parse_entry_from(["grain", "bench", "--corpus", "C:/tmp/corpus"])
            .expect("parse bench --corpus");
        assert_eq!(entry.mode, Mode::Bench);
        let options = entry.bench_options().expect("bench options");
        assert_eq!(options.corpus, Some(PathBuf::from("C:/tmp/corpus")));

        let help = parse_entry_from(["grain", "bench", "--help"])
            .expect_err("--help is surfaced as a clap DisplayHelp error")
            .to_string();
        assert!(
            help.contains("--corpus"),
            "bench --help 应列出 --corpus：{help}"
        );
        assert!(
            help.contains("E_INVALID") && help.contains("只读"),
            "bench --help 应说明只读与 E_INVALID 语义：{help}"
        );
    }

    // -----------------------------------------------------------------------
    // `grain vault` command group (tasks 5.1-5.3)
    // -----------------------------------------------------------------------

    fn parse_vault(args: &[&str]) -> Result<Entry, clap::Error> {
        parse_entry_from(std::iter::once("grain").chain(args.iter().copied()))
    }

    fn json_flag(args: &[&str]) -> bool {
        let entry = parse_vault(args).expect("parse");
        crate::human::json_mode(&entry.cli.command)
    }

    #[test]
    fn vault_read_only_commands_accept_json() {
        for args in [
            vec!["vault", "status", "--json"],
            vec!["vault", "list", "--json"],
            vec!["vault", "list", "--limit", "5", "--offset", "2", "--json"],
            vec!["vault", "agent", "list", "--json"],
        ] {
            let entry = parse_vault(&args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert_eq!(entry.mode, Mode::Run);
            assert!(json_flag(&args), "--json should be enabled for {args:?}");
        }
    }

    #[test]
    fn vault_write_commands_do_not_accept_json() {
        for args in [
            vec!["vault", "init", "--password-stdin", "--json"],
            vec!["vault", "unlock", "--password-stdin", "--json"],
            vec!["vault", "lock", "--json"],
            vec!["vault", "passwd", "--new-password-stdin", "--json"],
            vec!["vault", "agent", "create", "--label", "ci", "--json"],
            vec!["vault", "agent", "revoke", "--label", "ci", "--json"],
        ] {
            let error = parse_vault(&args).expect_err("write command with --json must fail");
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{args:?}"
            );
            // clap usage errors exit 2 (§7.6).
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn vault_write_commands_require_stdin_flags_and_valid_credentials_for_parse() {
        // init/passwd require their stdin flag.
        for args in [vec!["vault", "init"], vec!["vault", "passwd"]] {
            assert!(parse_vault(&args).is_err(), "{args:?}");
        }
        // unlock requires exactly one credential source.
        assert!(parse_vault(&["vault", "unlock"]).is_err());
        assert!(parse_vault(&[
            "vault",
            "unlock",
            "--password-stdin",
            "--recovery-code-stdin"
        ])
        .is_err());
        assert!(parse_vault(&["vault", "unlock", "--password-stdin"]).is_ok());
        assert!(parse_vault(&["vault", "unlock", "--recovery-code-stdin"]).is_ok());
        assert!(parse_vault(&["vault", "unlock", "--keyfile", "grain.key"]).is_ok());
        // Secrets are never accepted on argv.
        let help = parse_vault(&["vault", "init", "--help"])
            .expect_err("help")
            .to_string();
        for forbidden in ["--password ", "--password=", "--new-password "] {
            assert!(!help.contains(forbidden), "secret flag leaked: {forbidden}");
        }
        assert!(help.contains("--password-stdin"));
    }

    #[test]
    fn vault_agent_subcommands_parse() {
        let entry = parse_vault(&["vault", "agent", "create", "--label", "ci"]).expect("create");
        assert_eq!(entry.mode, Mode::Run);
        assert!(!json_flag(&["vault", "agent", "create", "--label", "ci"]));
        let entry = parse_vault(&["vault", "agent", "revoke", "--label", "ci"]).expect("revoke");
        assert_eq!(entry.mode, Mode::Run);
        assert!(!json_flag(&["vault", "agent", "revoke", "--label", "ci"]));
    }

    // -----------------------------------------------------------------------
    // `grain audit` command group (tasks 5.3)
    // -----------------------------------------------------------------------

    fn parse_audit(args: &[&str]) -> Result<Entry, clap::Error> {
        parse_entry_from(std::iter::once("grain").chain(args.iter().copied()))
    }

    #[test]
    fn audit_read_only_commands_accept_json_and_limit() {
        for (args, expected_json) in [
            (vec!["audit", "tail"], false),
            (vec!["audit", "tail", "--json"], true),
            (vec!["audit", "tail", "--limit", "5", "--json"], true),
            (vec!["audit", "summary"], false),
            (vec!["audit", "summary", "--json"], true),
        ] {
            let entry = parse_audit(&args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert_eq!(entry.mode, Mode::Run, "{args:?}");
            assert_eq!(
                crate::human::json_mode(&entry.cli.command),
                expected_json,
                "{args:?}"
            );
        }
        // Read-only command group: there is no append/repair/rotate command.
        for unsupported in ["append", "repair", "rotate", "purge"] {
            assert!(
                parse_audit(&["audit", unsupported]).is_err(),
                "audit {unsupported} must not exist"
            );
        }
    }

    #[test]
    fn audit_help_states_the_audit_is_not_tamper_proof() {
        let help = parse_audit(&["audit", "summary", "--help"])
            .expect_err("--help is a clap DisplayHelp error")
            .to_string();
        assert!(
            help.contains("不是防篡改日志") && help.contains("截断"),
            "audit summary --help 应声明非防篡改限制：{help}"
        );
        let group_help = parse_audit(&["audit", "--help"])
            .expect_err("--help is a clap DisplayHelp error")
            .to_string();
        assert!(
            group_help.contains("不是防篡改日志"),
            "audit --help 应声明非防篡改限制：{group_help}"
        );
    }

    // -----------------------------------------------------------------------
    // `grain sync` command group (`docs/architecture.md` §7.1, task 6.2)
    // -----------------------------------------------------------------------

    fn parse_sync(args: &[&str]) -> Result<Entry, clap::Error> {
        parse_entry_from(std::iter::once("grain").chain(args.iter().copied()))
    }

    #[test]
    fn sync_read_only_commands_accept_json() {
        for args in [
            vec!["sync", "status", "--json"],
            vec!["sync", "doctor", "--json"],
        ] {
            let entry = parse_sync(&args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert_eq!(entry.mode, Mode::Run, "{args:?}");
            assert!(crate::human::json_mode(&entry.cli.command), "{args:?}");
        }
        for args in [vec!["sync", "status"], vec!["sync", "doctor"]] {
            let entry = parse_sync(&args).expect("parse");
            assert!(!crate::human::json_mode(&entry.cli.command), "{args:?}");
        }
    }

    #[test]
    fn sync_write_commands_reject_json_mode() {
        // `--json` is an unknown option on state-changing sync commands (exit 2).
        for args in [
            vec!["sync", "pull", "--json"],
            vec!["sync", "push", "--json"],
            vec![
                "sync",
                "init",
                "--remote",
                "git@example.test:repo.git",
                "--json",
            ],
            vec!["sync", "config", "--auto", "false", "--json"],
            vec!["sync", "trust-host", "--yes", "--json"],
        ] {
            let error = parse_sync(&args).expect_err("write command with --json must fail");
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{args:?}"
            );
            assert_eq!(error.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn sync_config_accepts_any_subset_and_rejects_bad_values() {
        let entry = parse_sync(&[
            "sync",
            "config",
            "--backend",
            "git",
            "--auto",
            "true",
            "--interval",
            "30",
            "--quiet",
            "5",
            "--pull-on-start",
            "false",
            "--op-timeout",
            "120",
        ])
        .expect("parse full config");
        assert_eq!(entry.mode, Mode::Run);
        match &entry.cli.command {
            Command::Sync(SyncCmd {
                command:
                    SyncSub::Config {
                        backend,
                        auto,
                        interval,
                        quiet,
                        pull_on_start,
                        op_timeout,
                    },
            }) => {
                assert_eq!(backend.as_deref(), Some("git"));
                assert_eq!(*auto, Some(true));
                assert_eq!(*interval, Some(30));
                assert_eq!(*quiet, Some(5));
                assert_eq!(*pull_on_start, Some(false));
                assert_eq!(*op_timeout, Some(120));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        // Any subset is allowed (validation/ranges belong to the core, E_INVALID).
        assert!(parse_sync(&["sync", "config", "--backend", "none"]).is_ok());
        assert!(parse_sync(&["sync", "config", "--auto", "false"]).is_ok());
        // A non-boolean value is a usage error (exit 2).
        let error = parse_sync(&["sync", "config", "--auto", "maybe"]).unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn sync_init_and_trust_host_flags_parse() {
        let entry = parse_sync(&["sync", "init", "--remote", "ssh://git@example.test/r.git"])
            .expect("init parse");
        match &entry.cli.command {
            Command::Sync(SyncCmd {
                command: SyncSub::Init { remote },
            }) => assert_eq!(remote.as_deref(), Some("ssh://git@example.test/r.git")),
            other => panic!("unexpected command: {other:?}"),
        }
        // `--remote` is optional at the CLI layer; the handler decides whether it
        // is required (E_INVALID when the backend is not configured).
        assert!(parse_sync(&["sync", "init"]).is_ok());

        let entry = parse_sync(&["sync", "trust-host", "--yes", "--force"]).expect("trust parse");
        match &entry.cli.command {
            Command::Sync(SyncCmd {
                command: SyncSub::TrustHost { yes, force },
            }) => {
                assert!(*yes);
                assert!(*force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let entry = parse_sync(&["sync", "trust-host"]).expect("trust parse");
        match &entry.cli.command {
            Command::Sync(SyncCmd {
                command: SyncSub::TrustHost { yes, force },
            }) => {
                assert!(!*yes);
                assert!(!*force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn sync_help_lists_the_documented_subcommands() {
        let help = parse_sync(&["sync", "--help"])
            .expect_err("--help is a clap DisplayHelp error")
            .to_string();
        for command in [
            "init",
            "config",
            "pull",
            "push",
            "status",
            "doctor",
            "trust-host",
        ] {
            assert!(
                help.contains(command),
                "sync --help 应列出 {command}：{help}"
            );
        }
        // No undocumented subcommands (e.g. `sync state`, `sync commit`).
        for unsupported in ["state", "commit", "fetch", "log"] {
            assert!(
                parse_sync(&["sync", unsupported]).is_err(),
                "sync {unsupported} must not exist"
            );
        }
    }

    /// Every `context.reason` literal produced by the CLI sync surface must come
    /// from the documented sync reason table in `grain-core::sync::reasons`
    /// (`docs/architecture.md` §7.5). This extends the core-side parity test to
    /// the `grain-cli` literals (W2: `sync_busy` used to be an unregistered
    /// server-only reason, so every surface now proves its literals).
    #[test]
    fn sync_cli_reason_literals_are_registered() {
        let source = include_str!("commands/sync.rs");
        let mut found = Vec::new();
        for line in source.lines() {
            for needle in ["io_reason(\"", "with_reason(\""] {
                let mut rest = line;
                while let Some(index) = rest.find(needle) {
                    let after = &rest[index + needle.len()..];
                    let Some(end) = after.find('"') else { break };
                    let reason = &after[..end];
                    rest = &after[end + 1..];
                    assert!(
                        grain_core::sync::reasons::is_registered(reason),
                        "grain-cli 同步表面使用了未登记的 reason `{reason}`；\
                         请登记到 sync/reasons.rs 与 docs/architecture.md §7.5"
                    );
                    found.push(reason.to_string());
                }
            }
        }
        assert!(
            found.iter().any(|reason| reason == "confirmation_required"),
            "扫描应覆盖 trust-host 的 reason 字面量：{found:?}"
        );
    }
}
