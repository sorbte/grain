//! CLI contract tests (`docs/architecture.md` §7.1/§7.5/§7.6/§7.7).
//!
//! Parsing, exit codes, JSON/`--json` registration and dispatch mode are tested
//! through the library API so they do not need a daemon. Process-level checks
//! run the real `grain` binary when it has been built (`cargo build -p grain`);
//! they are skipped (not failed) otherwise. Daemon-dependent end-to-end checks
//! are `#[ignore]`d until the grain-server/IPC workstream lands.

use std::path::{Path, PathBuf};
use std::process::Output;

use clap::Parser;

use grain_cli::{parse_entry_from, Cli, Command, DaemonSub, Mode, NotesSub};

fn cli(args: &[&str]) -> Cli {
    Cli::try_parse_from(std::iter::once("grain").chain(args.iter().copied()))
        .unwrap_or_else(|error| panic!("expected {args:?} to parse: {error}"))
}

fn parse_error(args: &[&str]) -> clap::Error {
    parse_entry_from(std::iter::once("grain").chain(args.iter().copied()))
        .err()
        .unwrap_or_else(|| panic!("expected {args:?} to fail parsing"))
}

/// Locate the built `grain` binary.
///
/// The integration-test executable may live in `target/<profile>/deps/` or in
/// a cargo build output directory, so walk up from the current executable and
/// fall back to the workspace `target/<profile>` directory.
fn grain_binary() -> Option<PathBuf> {
    let name = if cfg!(windows) { "grain.exe" } else { "grain" };
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?;
    for _ in 0..8 {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    for profile in ["debug", "release"] {
        let candidate = workspace.join("target").join(profile).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run(args: &[&str]) -> Output {
    let binary = grain_binary().expect("grain binary is built");
    let mut command = std::process::Command::new(binary);
    command.args(args);
    // Make the default data-dir resolution deterministic.
    command.env_remove("GRAIN_HOME");
    command.output().expect("spawn grain")
}

macro_rules! require_binary {
    () => {
        match grain_binary() {
            Some(binary) => binary,
            None => {
                eprintln!(
                    "skipping process-level CLI test: target/<profile>/grain was not built \
                     (run `cargo build -p grain` first)"
                );
                return;
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Parsing: global options, help, version, errors

#[test]
fn version_flag_is_top_level_and_exits_zero_through_clap() {
    let error = parse_error(&["--version"]);
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
    assert_eq!(error.exit_code(), 0);
    assert!(error.to_string().contains("0.1.0"));
}

#[test]
fn help_is_hierarchical() {
    for args in [
        &["--help"][..],
        &["notes", "--help"][..],
        &["notes", "list", "--help"][..],
        &["daemon", "--help"][..],
    ] {
        let error = parse_error(args);
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::DisplayHelp,
            "args {args:?}"
        );
        assert_eq!(error.exit_code(), 0, "args {args:?}");
    }
    let top = parse_error(&["--help"]).to_string();
    for command in [
        "notes", "index", "doctor", "settings", "daemon", "mcp", "drift", "trash", "disk", "skill",
        "bench",
    ] {
        assert!(top.contains(command), "top-level help misses {command}");
    }
    let notes_help = parse_error(&["notes", "--help"]).to_string();
    for sub in ["list", "get", "search"] {
        assert!(notes_help.contains(sub), "notes help misses {sub}");
    }
    let list_help = parse_error(&["notes", "list", "--help"]).to_string();
    for option in ["--project", "--tags", "--limit", "--offset", "--json"] {
        assert!(
            list_help.contains(option),
            "notes list help misses {option}"
        );
    }
}

#[test]
fn unknown_command_and_option_exit_two() {
    for args in [
        &["bogus-command"][..],
        &["notes", "bogus-subcommand"][..],
        &["notes", "list", "--bogus-option"][..],
        &["--bogus-global"][..],
        &[][..],
    ] {
        assert_eq!(parse_error(args).exit_code(), 2, "args {args:?}");
    }
}

#[test]
fn json_is_rejected_on_write_commands() {
    for args in [
        &["settings", "set", "daemon.port", "47821", "--json"][..],
        &["daemon", "stop", "--json"][..],
        &["daemon", "start", "--json"][..],
        &["index", "rebuild", "--json"][..],
        &["mcp", "rotate-token", "--json"][..],
        &["drift", "restore", "ts", "notes/grain/a.md", "--json"][..],
        &["trash", "restore", "trash-1", "--json"][..],
        &["trash", "purge", "--json"][..],
        &["drift", "purge", "--json"][..],
        &["backup", "export", "--out", "backup.zip", "--json"][..],
        &["backup", "import", "--from", "backup.zip", "--json"][..],
        &["backup", "import", "--resume", "aabb", "--json"][..],
    ] {
        let error = parse_error(args);
        assert_eq!(error.exit_code(), 2, "args {args:?} must be a usage error");
    }
    // Bench is the documented `--json` exception that only prints a report.
    assert!(matches!(
        cli(&["bench", "--json"]).command,
        Command::Bench(_)
    ));
}

#[test]
fn backup_export_options_and_help_follow_the_contract() {
    // `§7.1`/`§6.8`: `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]`.
    let parsed = cli(&[
        "backup",
        "export",
        "--out",
        "backup.zip",
        "--part-max-bytes",
        "1048576",
        "--yes",
    ]);
    match &parsed.command {
        Command::Backup(cmd) => match &cmd.command {
            grain_cli::BackupSub::Export {
                out,
                part_max_bytes,
                yes,
            } => {
                assert_eq!(out, &PathBuf::from("backup.zip"));
                assert_eq!(*part_max_bytes, Some(1_048_576));
                assert!(*yes);
            }
            other => panic!("expected backup export, got {other:?}"),
        },
        _ => panic!("expected backup export, got {:?}", parsed.command),
    }

    // Defaults: no override, no confirmation.
    let parsed = cli(&["backup", "export", "--out", "parts"]);
    match &parsed.command {
        Command::Backup(cmd) => match &cmd.command {
            grain_cli::BackupSub::Export {
                out,
                part_max_bytes,
                yes,
            } => {
                assert_eq!(out, &PathBuf::from("parts"));
                assert_eq!(*part_max_bytes, None);
                assert!(!*yes);
            }
            other => panic!("expected backup export, got {other:?}"),
        },
        _ => panic!("expected backup export"),
    }

    // `--out` is required (usage error, exit 2) and unknown options are rejected.
    for args in [
        &["backup", "export"][..],
        &["backup", "export", "--out", "b.zip", "--bogus"][..],
    ] {
        assert_eq!(parse_error(args).exit_code(), 2, "args {args:?}");
    }

    // Help lists the documented options and the top-level help lists `backup`.
    let help = parse_error(&["backup", "export", "--help"]).to_string();
    for option in ["--out", "--part-max-bytes", "--yes"] {
        assert!(
            help.contains(option),
            "backup export --help misses {option}"
        );
    }
    let top = parse_error(&["--help"]).to_string();
    assert!(top.contains("backup"), "top-level help misses backup");

    // Export is a write command: no `--json` registration (`human::json_mode`
    // reports false for every backup command).
    assert!(matches!(
        cli(&["backup", "export", "--out", "b.zip"]).command,
        Command::Backup(_)
    ));
}

#[test]
fn backup_import_options_and_help_follow_the_contract() {
    // `§6.8`/`§7.4` (task 9.3):
    // `grain backup import (--from <zip|dir> | --resume <restoreId>)
    //  [--mode merge|replace] [--on-conflict ours|theirs|keep-both]
    //  [--curate] [--offline] [--yes]`.
    let parsed = cli(&[
        "backup",
        "import",
        "--from",
        "backup.zip",
        "--mode",
        "replace",
        "--on-conflict",
        "theirs",
        "--curate",
        "--offline",
        "--yes",
    ]);
    match &parsed.command {
        Command::Backup(cmd) => match &cmd.command {
            grain_cli::BackupSub::Import {
                from,
                resume,
                mode,
                on_conflict,
                curate,
                offline,
                yes,
            } => {
                assert_eq!(from, &Some(PathBuf::from("backup.zip")));
                assert!(resume.is_none());
                assert_eq!(mode.as_deref(), Some("replace"));
                assert_eq!(on_conflict.as_deref(), Some("theirs"));
                assert!(*curate);
                assert!(*offline);
                assert!(*yes);
            }
            other => panic!("expected backup import, got {other:?}"),
        },
        _ => panic!("expected backup import, got {:?}", parsed.command),
    }

    // `--resume` alone is valid: `--from` may be omitted (the site holds the
    // package); all other options default off/None.
    let parsed = cli(&["backup", "import", "--resume", "a".repeat(32).as_str()]);
    match &parsed.command {
        Command::Backup(cmd) => match &cmd.command {
            grain_cli::BackupSub::Import {
                from,
                resume,
                mode,
                on_conflict,
                curate,
                offline,
                yes,
            } => {
                assert!(from.is_none());
                assert_eq!(resume.as_deref(), Some("a".repeat(32).as_str()));
                assert!(mode.is_none() && on_conflict.is_none());
                assert!(!*curate && !*offline && !*yes);
            }
            other => panic!("expected backup import, got {other:?}"),
        },
        _ => panic!("expected backup import"),
    }

    // Unknown options are rejected (usage error, exit 2); `--from`/`--resume`
    // are mutually optional at the parser layer (the engine answers the
    // documented `E_INVALID` when neither is given, so a bare
    // `--mode replace --yes` parses and is validated by `backup.import`).
    for args in [
        &["backup", "import", "--from", "b.zip", "--bogus"][..],
        &["backup", "import", "--from"][..],
    ] {
        assert_eq!(parse_error(args).exit_code(), 2, "args {args:?}");
    }

    // Help lists the documented options; import is a write command (no
    // `--json` registration under any subcommand).
    let help = parse_error(&["backup", "import", "--help"]).to_string();
    for option in [
        "--from",
        "--resume",
        "--mode",
        "--on-conflict",
        "--curate",
        "--offline",
        "--yes",
    ] {
        assert!(
            help.contains(option),
            "backup import --help misses {option}"
        );
    }
    assert!(
        !help.contains("--json"),
        "backup import must not register --json: {help}"
    );
}

#[test]
fn global_data_dir_is_accepted_at_any_depth() {
    let expected = PathBuf::from("C:\\数据\\grain");
    for args in [
        &["--data-dir", "C:\\数据\\grain", "notes", "list"][..],
        &["notes", "--data-dir", "C:\\数据\\grain", "list"][..],
        &["notes", "list", "--data-dir", "C:\\数据\\grain"][..],
        &["daemon", "logs", "--data-dir", "C:\\数据\\grain"][..],
        &[
            "settings",
            "set",
            "daemon.port",
            "47821",
            "--data-dir",
            "C:\\数据\\grain",
        ][..],
    ] {
        let parsed = cli(args);
        assert_eq!(
            parsed.data_dir.as_deref(),
            Some(expected.as_path()),
            "args {args:?}"
        );
    }
    // Without the global option the daemon/GRAIN_HOME/default path applies.
    assert!(cli(&["notes", "list"]).data_dir.is_none());
}

#[test]
fn notes_filters_and_pagination_parse() {
    let parsed = cli(&[
        "notes",
        "list",
        "--project",
        "grain",
        "--tags",
        "rust,cli",
        "--limit",
        "5",
        "--offset",
        "10",
    ]);
    match parsed.command {
        Command::Notes(cmd) => match cmd.command {
            NotesSub::List {
                project,
                tags,
                limit,
                offset,
                json,
            } => {
                assert_eq!(project.as_deref(), Some("grain"));
                assert_eq!(tags, vec!["rust".to_string(), "cli".to_string()]);
                assert_eq!(limit, Some(5));
                assert_eq!(offset, Some(10));
                assert!(!json);
            }
            other => panic!("expected notes list, got {other:?}"),
        },
        other => panic!("expected notes command, got {other:?}"),
    }

    let parsed = cli(&[
        "notes",
        "search",
        "连接池",
        "--tags",
        "a",
        "--tags",
        "b",
        "--json",
    ]);
    match parsed.command {
        Command::Notes(cmd) => match cmd.command {
            NotesSub::Search {
                query, tags, json, ..
            } => {
                assert_eq!(query, "连接池");
                assert_eq!(tags, vec!["a".to_string(), "b".to_string()]);
                assert!(json);
            }
            other => panic!("expected notes search, got {other:?}"),
        },
        other => panic!("expected notes command, got {other:?}"),
    }

    assert_eq!(
        parse_error(&["notes", "list", "--limit", "abc"]).exit_code(),
        2
    );
}

#[test]
fn non_ascii_paths_parse() {
    let parsed = cli(&["notes", "get", "notes/项目/笔记.md"]);
    match parsed.command {
        Command::Notes(cmd) => match cmd.command {
            NotesSub::Get { path, json } => {
                assert_eq!(path, "notes/项目/笔记.md");
                assert!(!json);
            }
            other => panic!("expected notes get, got {other:?}"),
        },
        other => panic!("expected notes command, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Dispatch mode (the binary uses this to avoid the CLI for local commands)

#[test]
fn dispatch_mode_separates_foreground_stdio_and_bench() {
    let entry = parse_entry_from(["grain", "daemon", "start", "--foreground"]).unwrap();
    assert_eq!(entry.mode, Mode::DaemonForeground);
    assert!(matches!(
        entry.cli.command,
        Command::Daemon(grain_cli::DaemonCmd {
            command: DaemonSub::Start { foreground: true }
        })
    ));

    let entry = parse_entry_from(["grain", "mcp", "stdio"]).unwrap();
    assert_eq!(entry.mode, Mode::StdioProxy);

    let entry = parse_entry_from([
        "grain",
        "bench",
        "--docs",
        "10000",
        "--tolerance",
        "0.1",
        "--json",
    ])
    .unwrap();
    assert_eq!(entry.mode, Mode::Bench);
    let options = entry.bench_options().expect("bench options");
    assert_eq!(options.docs, 10000);
    assert_eq!(options.tolerance, 0.1);
    assert_eq!(options.seed, 0x6772_6169_6e00_0001);
    assert!(matches!(
        entry.cli.command,
        Command::Bench(grain_cli::BenchCmd { json: true, .. })
    ));

    for args in [
        &["notes", "list"][..],
        &["daemon", "start"][..],
        &["daemon", "status"][..],
        &["skill"][..],
        &["index", "rebuild"][..],
    ] {
        let entry = parse_entry_from(std::iter::once("grain").chain(args.iter().copied())).unwrap();
        assert_eq!(entry.mode, Mode::Run, "args {args:?}");
        assert!(entry.bench_options().is_none(), "args {args:?}");
    }
}

// ---------------------------------------------------------------------------
// Process-level contract (real binary; skipped when not built)

#[test]
fn process_version_flag() {
    let _ = require_binary!();
    let output = run(&["--version"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("grain") && stdout.contains("0.1.0"),
        "stdout={stdout}"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn process_unknown_command_prints_commands_and_exits_two() {
    let _ = require_binary!();
    let output = run(&["definitely-not-a-command"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "stdout must stay empty");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("可用命令"), "stderr={stderr}");
    assert!(stderr.contains("notes"), "stderr={stderr}");
}

#[test]
fn process_unknown_option_exits_two() {
    let _ = require_binary!();
    let output = run(&["notes", "list", "--nope"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn process_write_command_json_is_rejected() {
    let _ = require_binary!();
    let output = run(&["settings", "set", "daemon.port", "47821", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn process_skill_prints_the_shared_manual_verbatim() {
    let _ = require_binary!();
    let output = run(&["skill"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("manual is UTF-8");
    assert_eq!(stdout, grain_core::manual::SKILL_TEXT);
    assert!(output.stderr.is_empty());
}

#[test]
fn process_invalid_setting_value_exits_two_without_a_daemon() {
    let _ = require_binary!();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_str().unwrap();
    let output = run(&[
        "settings",
        "set",
        "daemon.port",
        "0",
        "--data-dir",
        data_dir,
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "stdout must stay empty for errors"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("E_INVALID"), "stderr={stderr}");
}

#[test]
fn process_invalid_note_path_exits_two_without_a_daemon() {
    let _ = require_binary!();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_str().unwrap();
    let output = run(&["notes", "get", "../etc/passwd", "--data-dir", data_dir]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("E_INVALID"), "stderr={stderr}");
}

#[test]
fn process_non_ascii_and_long_data_dir_arguments_do_not_panic() {
    let _ = require_binary!();
    let dir = tempfile::tempdir().unwrap();
    let non_ascii = dir.path().join("知识库数据");
    let output = run(&[
        "settings",
        "set",
        "daemon.port",
        "0",
        "--data-dir",
        non_ascii.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));

    let long_name = "x".repeat(300);
    let long_dir = dir.path().join(&long_name);
    let output = run(&[
        "settings",
        "set",
        "daemon.port",
        "0",
        "--data-dir",
        long_dir.to_str().unwrap(),
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "long path must fail with a usage error, not a panic"
    );
}

// ---------------------------------------------------------------------------
// End-to-end (requires the daemon workstream: grain-server + ipc_client)

/// Temporary data directory pinned to a free loopback port.
///
/// The machine default port may be occupied by an unrelated service, and the
/// daemon correctly refuses to start then (a behavior the CLI must surface), so
/// tests always pin `daemon.port` in `.grain/settings.json`.
struct TestData {
    _dir: tempfile::TempDir,
    data_dir: String,
    port: u16,
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

impl TestData {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let grain_dir = dir.path().join(".grain");
        std::fs::create_dir_all(&grain_dir).unwrap();
        std::fs::write(
            grain_dir.join("settings.json"),
            format!(
                r#"{{"v":1,"values":{{"daemon.port":{port},"daemon.startTimeoutSeconds":90}}}}"#
            ),
        )
        .unwrap();
        Self {
            data_dir: dir.path().to_str().unwrap().to_string(),
            port,
            _dir: dir,
        }
    }
}

fn run_bin(binary: &Path, args: &[&str]) -> Output {
    let mut command = std::process::Command::new(binary);
    command.args(args).env_remove("GRAIN_HOME");
    command.output().expect("spawn grain")
}

fn stdout_json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout must be exactly one JSON object ({error}); stdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn assert_success(output: &Output, what: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{what} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires grain-server/ipc_client (daemon workstream); run `cargo test -p grain-cli -- --ignored` afterwards"]
fn e2e_read_commands_against_real_daemon() {
    let binary = require_binary!();
    let data = TestData::new();
    let data_dir = data.data_dir.as_str();
    let run = |args: &[&str]| {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--data-dir");
        full.push(data_dir);
        run_bin(&binary, &full)
    };

    assert_success(&run(&["daemon", "start"]), "daemon start");

    // notes list --json: stdout is exactly one JSON object with contract fields.
    let list = run(&["notes", "list", "--json"]);
    assert_success(&list, "notes list");
    let json = stdout_json(&list);
    for field in ["notes", "total", "limit", "offset", "indexStale"] {
        assert!(json.get(field).is_some(), "missing field {field}");
    }
    assert_eq!(json["notes"], serde_json::json!([]));

    // notes get on a missing note: E_NOT_FOUND is a runtime error (exit 3).
    let get = run(&["notes", "get", "notes/grain/missing.md", "--json"]);
    assert_eq!(
        get.status.code(),
        Some(3),
        "stderr={}",
        String::from_utf8_lossy(&get.stderr)
    );
    assert!(
        get.stdout.is_empty(),
        "stdout must be empty on a JSON error"
    );
    let error: serde_json::Value =
        serde_json::from_slice(&get.stderr).expect("error JSON on stderr");
    assert_eq!(error["code"], "E_NOT_FOUND");

    // notes search zero-hit: exit 1, stdout empty, honest reason on stderr.
    let search = run(&["notes", "search", "不存在的词", "--json"]);
    assert_eq!(
        search.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );
    assert!(
        search.stdout.is_empty(),
        "stdout must be empty on a JSON error"
    );
    let error: serde_json::Value =
        serde_json::from_slice(&search.stderr).expect("zero-hit error JSON on stderr");
    assert_eq!(error["code"], "E_NOT_FOUND");
    let reason = error["data"]["context"]["reason"]
        .as_str()
        .unwrap_or_default();
    assert!(
        [
            "no_results",
            "index_stale",
            "fallback_skipped",
            "fallback_truncated"
        ]
        .contains(&reason),
        "unexpected zero-hit reason: {reason}"
    );

    // index status / rebuild.
    let status = run(&["index", "status", "--json"]);
    assert_success(&status, "index status");
    let json = stdout_json(&status);
    assert!(json.get("suggestedAction").is_some());
    assert!(json.get("rowCount").is_some());
    let rebuild = run(&["index", "rebuild"]);
    assert_success(&rebuild, "index rebuild");
    let stdout = String::from_utf8_lossy(&rebuild.stdout);
    assert!(stdout.contains("rows="), "stdout={stdout}");

    // doctor check prints a report and exits 0 (healthy) or 3 (findings).
    let doctor = run(&["doctor", "check", "--json"]);
    assert!(matches!(doctor.status.code(), Some(0) | Some(3)));
    let report = stdout_json(&doctor);
    for field in ["ok", "issues", "checkedAt", "summary"] {
        assert!(report.get(field).is_some(), "doctor report missing {field}");
    }

    // mcp info --json: documented fields, never the token value.
    let info = run(&["mcp", "info", "--json"]);
    assert_success(&info, "mcp info");
    let info_json = stdout_json(&info);
    for field in [
        "url",
        "tokenPath",
        "pid",
        "host",
        "protocolVersion",
        "tools",
    ] {
        assert!(info_json.get(field).is_some(), "mcp info missing {field}");
    }
    assert_eq!(info_json["tools"].as_array().map(Vec::len), Some(8));
    let url = info_json["url"].as_str().unwrap();
    assert!(url.contains(&data.port.to_string()), "url={url}");
    let token_path = info_json["tokenPath"].as_str().unwrap();
    let token = std::fs::read_to_string(token_path).expect("token file is readable");
    let token = token.trim();
    assert!(!token.is_empty());
    assert!(
        !String::from_utf8_lossy(&info.stdout).contains(token),
        "mcp info must not print the token value"
    );

    // rotate-token succeeds and the (new) token keeps IPC working.
    let rotate = run(&["mcp", "rotate-token"]);
    assert_success(&rotate, "mcp rotate-token");
    let stdout = String::from_utf8_lossy(&rotate.stdout);
    assert!(stdout.contains("已轮换"), "stdout={stdout}");
    assert_success(
        &run(&["notes", "list", "--json"]),
        "notes list after rotate",
    );

    // settings get --json: {values:{...}}; a single key returns the value itself.
    let settings = run(&["settings", "get", "--json"]);
    assert_success(&settings, "settings get");
    let settings_json = stdout_json(&settings);
    assert_eq!(
        settings_json["values"]["daemon.port"],
        serde_json::json!(data.port)
    );
    let port = run(&["settings", "get", "daemon.port", "--json"]);
    assert_success(&port, "settings get daemon.port");
    assert_eq!(stdout_json(&port), serde_json::json!(data.port));

    // settings set round-trips through the daemon.
    assert_success(
        &run(&["settings", "set", "daemon.logKeepFiles", "3"]),
        "settings set",
    );
    let keep = run(&["settings", "get", "daemon.logKeepFiles", "--json"]);
    assert_success(&keep, "settings get daemon.logKeepFiles");
    assert_eq!(stdout_json(&keep), serde_json::json!(3));

    // drift / trash / disk JSON shapes.
    let drift = run(&["drift", "list", "--json"]);
    assert_success(&drift, "drift list");
    let json = stdout_json(&drift);
    for field in ["items", "total", "limit", "offset"] {
        assert!(json.get(field).is_some(), "drift list missing {field}");
    }
    let trash = run(&["trash", "list", "--json"]);
    assert_success(&trash, "trash list");
    let json = stdout_json(&trash);
    for field in ["items", "total", "limit", "offset"] {
        assert!(json.get(field).is_some(), "trash list missing {field}");
    }
    let disk = run(&["disk", "usage", "--json"]);
    assert_success(&disk, "disk usage");
    let json = stdout_json(&disk);
    assert!(json.get("dataDir").is_some());
    assert!(json.get("freeBytes").is_some());
    // `p2-disk-quota`: additive `quota` object, existing fields unchanged.
    for field in ["trash", "drift", "storage", "backup"] {
        assert!(
            json["quota"].get(field).is_some(),
            "disk usage quota missing {field}: {json}"
        );
    }
    for field in ["usedBytes", "maxBytes", "keepDays", "over"] {
        assert!(json["quota"]["trash"].get(field).is_some());
        assert!(json["quota"]["drift"].get(field).is_some());
    }
    for field in ["freeBytes", "minFreeBytes", "below", "objectGcDays"] {
        assert!(json["quota"]["storage"].get(field).is_some());
    }
    for field in ["maxBytes", "partMaxBytes", "maxParts"] {
        assert!(json["quota"]["backup"].get(field).is_some());
    }

    // daemon ensure is idempotent; logs are readable.
    assert_success(&run(&["daemon", "ensure"]), "daemon ensure");
    let logs = run(&["daemon", "logs"]);
    assert_success(&logs, "daemon logs");
    assert!(
        !logs.stdout.is_empty(),
        "daemon logs must show the log tail"
    );

    // set-port is refused while the daemon runs (actionable E_BUSY -> exit 3).
    let set_port = run(&["daemon", "set-port", "47001"]);
    assert_eq!(set_port.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&set_port.stderr);
    assert!(stderr.contains("E_BUSY"), "stderr={stderr}");

    // status while running, then idempotent stop and stopped status.
    // `daemon start` on a running daemon is a no-op success; `restart` stops and
    // starts within the readiness budget.
    assert_success(&run(&["daemon", "start"]), "daemon start (already running)");
    assert_success(&run(&["daemon", "restart"]), "daemon restart");

    let status_cmd = run(&["daemon", "status"]);
    assert_success(&status_cmd, "daemon status");
    let stdout = String::from_utf8_lossy(&status_cmd.stdout);
    assert!(stdout.contains("运行中"), "stdout={stdout}");

    assert_success(&run(&["daemon", "stop"]), "daemon stop");
    assert_success(&run(&["daemon", "stop"]), "daemon stop (idempotent)");
    let stopped = run(&["daemon", "status"]);
    assert_success(&stopped, "daemon status after stop");
    let stdout = String::from_utf8_lossy(&stopped.stdout);
    assert!(stdout.contains("未运行"), "stdout={stdout}");

    // set-port while stopped persists `daemon.port` in settings.json.
    let new_port = free_port().to_string();
    assert_success(&run(&["daemon", "set-port", &new_port]), "daemon set-port");
    let settings_path = data._dir.path().join(".grain").join("settings.json");
    let settings_text = std::fs::read_to_string(&settings_path).expect("settings.json exists");
    let settings_json: serde_json::Value =
        serde_json::from_str(&settings_text).expect("settings.json is JSON");
    assert_eq!(
        settings_json["values"]["daemon.port"],
        serde_json::json!(new_port.parse::<u16>().unwrap())
    );
}

#[test]
#[ignore = "requires grain-server/ipc_client (daemon workstream)"]
fn e2e_daemon_port_conflict_reports_actionable_error() {
    let binary = require_binary!();
    let dir = tempfile::tempdir().unwrap();
    // Occupy a port, then point the daemon at it: startup must fail with an
    // actionable error (E_IO/exit 3) and the log tail must name the reason.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupied port");
    let port = listener.local_addr().unwrap().port();
    let grain_dir = dir.path().join(".grain");
    std::fs::create_dir_all(&grain_dir).unwrap();
    std::fs::write(
        grain_dir.join("settings.json"),
        format!(r#"{{"v":1,"values":{{"daemon.port":{port},"daemon.startTimeoutSeconds":5}}}}"#),
    )
    .unwrap();
    let data_dir = dir.path().to_str().unwrap().to_string();

    let start = run_bin(&binary, &["daemon", "start", "--data-dir", &data_dir]);
    assert_eq!(
        start.status.code(),
        Some(3),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(start.stdout.is_empty(), "stdout must stay empty on failure");
    let stderr = String::from_utf8_lossy(&start.stderr);
    assert!(stderr.contains("E_IO"), "stderr={stderr}");
    assert!(
        stderr.contains("端口") || stderr.contains("占用") || stderr.contains("无法监听"),
        "stderr must explain the port conflict: {stderr}"
    );

    // The failed daemon must not leave a live instance behind.
    let status = run_bin(&binary, &["daemon", "status", "--data-dir", &data_dir]);
    assert_success(&status, "daemon status after failed start");
    assert!(String::from_utf8_lossy(&status.stdout).contains("未运行"));
    drop(listener);
}

#[test]
#[ignore = "requires grain-server/ipc_client (daemon workstream)"]
fn e2e_read_command_autostarts_daemon() {
    let binary = require_binary!();
    let data = TestData::new();

    // No explicit `daemon start`: a read command ensures the daemon itself, and
    // stdout stays exactly one JSON object while progress goes to stderr.
    let list = run_bin(
        &binary,
        &["notes", "list", "--json", "--data-dir", &data.data_dir],
    );
    assert_success(&list, "notes list (auto-ensure)");
    let json = stdout_json(&list);
    assert!(json.get("notes").is_some());
    let stderr = String::from_utf8_lossy(&list.stderr);
    assert!(stderr.contains("正在启动"), "stderr={stderr}");

    let status = run_bin(&binary, &["daemon", "status", "--data-dir", &data.data_dir]);
    assert_success(&status, "daemon status");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("运行中"), "stdout={stdout}");

    assert_success(
        &run_bin(&binary, &["daemon", "stop", "--data-dir", &data.data_dir]),
        "daemon stop",
    );
}

#[test]
#[ignore = "requires grain-server/ipc_client (daemon workstream)"]
fn e2e_daemon_status_is_zero_when_stopped() {
    let _ = require_binary!();
    let dir = tempfile::tempdir().unwrap();
    let output = run(&[
        "daemon",
        "status",
        "--data-dir",
        dir.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("未运行"), "stdout={stdout}");
}
