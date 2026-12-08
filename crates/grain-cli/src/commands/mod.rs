//! Command dispatch (`docs/architecture.md` §7.1/§7.4/§D9).
//!
//! Every ordinary command is executed here. Read/write/management operations
//! are delegated to the single daemon over `grain-core::ipc_client`; the CLI
//! never opens the authority database. Only documented control commands
//! (`daemon status/logs/set-port`, `skill`) run without the daemon, and
//! `bench`/`daemon start --foreground`/`mcp stdio` are handled by the binary.

use std::collections::BTreeMap;

use grain_core::config::Settings;
use grain_core::error::{search_zero_hit, ErrorCode, GrainError, Result, SearchReason};
use grain_core::ipc_client::IpcClient;
use grain_core::layout::{self, DataDir};
use grain_core::protocol::{
    DoctorParams, DriftRestoreParams, PageParams, PathParams, PurgeParams, RebuildParams,
    SettingsGetParams, SettingsSetParams, TrashRestoreParams, TsParams,
};
use grain_core::types::{
    DiskUsage, DoctorReport, DriftList, DriftShow, IndexStatus, ListQuery, ListResult, McpInfo,
    Note, PurgeResult, RebuildResult, SearchQuery, SearchResult, TrashList,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::human;
use crate::output;
use crate::{
    Cli, Command, DiskSub, DoctorSub, DriftSub, IndexSub, McpSub, NotesSub, SettingsSub, TrashSub,
};

mod audit;
mod backup;
mod daemon;
mod secret;
mod sync;
mod vault;

// IPC method names used by the CLI. Kept as constants so a contract test can
// assert they are all registered in `grain_core::protocol::IPC_METHODS`.
const M_NOTES_LIST: &str = "notes.list";
const M_NOTES_GET: &str = "notes.get";
const M_NOTES_SEARCH: &str = "notes.search";
const M_INDEX_STATUS: &str = "index.status";
const M_INDEX_REBUILD: &str = "index.rebuild";
const M_DOCTOR_CHECK: &str = "doctor.check";
const M_SETTINGS_GET: &str = "settings.get";
const M_SETTINGS_SET: &str = "settings.set";
const M_MCP_INFO: &str = "mcp.info";
const M_MCP_ROTATE_TOKEN: &str = "mcp.rotateToken";
const M_DRIFT_LIST: &str = "drift.list";
const M_DRIFT_SHOW: &str = "drift.show";
const M_DRIFT_RESTORE: &str = "drift.restore";
const M_DRIFT_PURGE: &str = "drift.purge";
const M_TRASH_LIST: &str = "trash.list";
const M_TRASH_RESTORE: &str = "trash.restore";
const M_TRASH_PURGE: &str = "trash.purge";
const M_DISK_USAGE: &str = "disk.usage";
const M_AUDIT_TAIL: &str = "audit.tail";
const M_AUDIT_SUMMARY: &str = "audit.summary";
const M_VAULT_STATUS: &str = "vault.status";
const M_VAULT_GET: &str = "vault.get";
const M_VAULT_SET: &str = "vault.set";
const M_VAULT_DELETE: &str = "vault.delete";
const M_VAULT_LIST: &str = "vault.list";
const M_VAULT_CREATE: &str = "vault.create";
const M_VAULT_UNLOCK: &str = "vault.unlock";
const M_VAULT_LOCK: &str = "vault.lock";
const M_VAULT_PASSWD: &str = "vault.passwd";
const M_VAULT_AGENT_CREATE: &str = "vault.agent.create";
const M_VAULT_AGENT_LIST: &str = "vault.agent.list";
const M_VAULT_AGENT_REVOKE: &str = "vault.agent.revoke";
const M_SYNC_STATUS: &str = "sync.status";
const M_SYNC_INIT: &str = "sync.init";
const M_SYNC_CONFIG: &str = "sync.config";
const M_SYNC_PULL: &str = "sync.pull";
const M_SYNC_PUSH: &str = "sync.push";
const M_SYNC_DOCTOR: &str = "sync.doctor";
const M_SYNC_TRUST: &str = "sync.trust";
const M_BACKUP_EXPORT: &str = "backup.export";
const M_BACKUP_IMPORT: &str = "backup.import";

#[cfg(test)]
const ALL_METHODS: [&str; 41] = [
    M_NOTES_LIST,
    M_NOTES_GET,
    M_NOTES_SEARCH,
    M_INDEX_STATUS,
    M_INDEX_REBUILD,
    M_DOCTOR_CHECK,
    M_SETTINGS_GET,
    M_SETTINGS_SET,
    M_MCP_INFO,
    M_MCP_ROTATE_TOKEN,
    M_DRIFT_LIST,
    M_DRIFT_SHOW,
    M_DRIFT_RESTORE,
    M_DRIFT_PURGE,
    M_TRASH_LIST,
    M_TRASH_RESTORE,
    M_TRASH_PURGE,
    M_DISK_USAGE,
    M_AUDIT_TAIL,
    M_AUDIT_SUMMARY,
    M_VAULT_STATUS,
    M_VAULT_LIST,
    M_VAULT_GET,
    M_VAULT_SET,
    M_VAULT_DELETE,
    M_VAULT_CREATE,
    M_VAULT_UNLOCK,
    M_VAULT_LOCK,
    M_VAULT_PASSWD,
    M_VAULT_AGENT_CREATE,
    M_VAULT_AGENT_LIST,
    M_VAULT_AGENT_REVOKE,
    M_SYNC_STATUS,
    M_SYNC_INIT,
    M_SYNC_CONFIG,
    M_SYNC_PULL,
    M_SYNC_PUSH,
    M_SYNC_DOCTOR,
    M_SYNC_TRUST,
    M_BACKUP_EXPORT,
    M_BACKUP_IMPORT,
];

/// Execute an ordinary command and return the documented exit code.
pub(crate) fn execute(cli: Cli) -> i32 {
    let json = human::json_mode(&cli.command);
    let search = human::is_search(&cli.command);
    match dispatch(&cli) {
        Ok(code) => code,
        Err(error) => {
            let error = normalize_error(error, search);
            output::fail(&error, json, search)
        }
    }
}

/// Never claim the knowledge base is empty when the completeness reason is
/// unknown or contradicts the message (§6.4/§7.7: only `reason="no_results"`
/// may claim absence).
fn normalize_error(error: GrainError, search: bool) -> GrainError {
    if !search || error.code != ErrorCode::NotFound {
        return error;
    }
    let Some(reason_text) = error.reason().map(str::to_string) else {
        // No documented reason: never claim the knowledge base is empty.
        return GrainError::new(
            ErrorCode::NotFound,
            "检索无结果，但未报告完整性原因，可能不完整或漏检；可先运行 `grain index status` 或 `grain doctor check`",
        );
    };
    let known = SearchReason::all()
        .into_iter()
        .find(|reason| reason.as_str() == reason_text);
    match known {
        // The daemon already reported a known reason; trust its wording unless
        // it wrongly claims absence for an incomplete search.
        Some(SearchReason::NoResults) => error,
        Some(reason) => {
            if error.message.contains("知识库没有") {
                GrainError::new(ErrorCode::NotFound, reason.message()).with_reason(reason.as_str())
            } else {
                error
            }
        }
        None => error,
    }
}

fn dispatch(cli: &Cli) -> Result<i32> {
    match &cli.command {
        Command::Skill => {
            output::print_stdout(grain_core::manual::SKILL_TEXT);
            Ok(0)
        }
        Command::Bench(_) => Err(GrainError::unsupported(
            "bench 由 grain 二进制直接执行（`grain bench`）；CLI 分发层不处理",
        )),
        Command::Daemon(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            daemon::run(&data_dir, &cmd.command)
        }
        Command::Notes(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_notes(&data_dir, &cmd.command)
        }
        Command::Index(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_index(&data_dir, &cmd.command)
        }
        Command::Doctor(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_doctor(&data_dir, &cmd.command)
        }
        Command::Settings(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_settings(&data_dir, &cmd.command)
        }
        Command::Mcp(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_mcp(&data_dir, &cmd.command)
        }
        Command::Drift(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_drift(&data_dir, &cmd.command)
        }
        Command::Trash(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_trash(&data_dir, &cmd.command)
        }
        Command::Disk(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            run_disk(&data_dir, &cmd.command)
        }
        Command::Audit(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            audit::run(&data_dir, &cmd.command)
        }
        Command::Vault(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            vault::run(&data_dir, &cmd.command)
        }
        Command::Secret(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            secret::run(&data_dir, &cmd.command)
        }
        Command::Sync(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            sync::run(&data_dir, &cmd.command)
        }
        Command::Backup(cmd) => {
            let data_dir = resolve_data_dir(cli)?;
            backup::run(&data_dir, &cmd.command)
        }
    }
}

fn resolve_data_dir(cli: &Cli) -> Result<DataDir> {
    DataDir::resolve(cli.data_dir.as_deref())
}

// ---------------------------------------------------------------------------
// IPC plumbing

/// Connect to the daemon, starting it first when it is not running.
///
/// Read-only commands may start the daemon and create `.grain/` runtime
/// directories, but never the `notes/`/`secrets/` user skeleton (§4.6).
pub(crate) fn connect(data_dir: &DataDir) -> Result<IpcClient> {
    match IpcClient::connect(data_dir) {
        Ok(client) => Ok(client),
        Err(first) => {
            daemon::stage_daemon(data_dir)?;
            IpcClient::connect(data_dir).map_err(|second| {
                GrainError::io_reason(
                    "ipc_connect",
                    format!(
                        "无法连接 Grain daemon：{}（自动启动后仍失败：{}）",
                        first.message, second.message
                    ),
                )
            })
        }
    }
}

fn call<T: DeserializeOwned>(data_dir: &DataDir, method: &str, params: Option<Value>) -> Result<T> {
    let mut client = connect(data_dir)?;
    client.call(method, params)
}

fn call_raw(data_dir: &DataDir, method: &str, params: Option<Value>) -> Result<Value> {
    let mut client = connect(data_dir)?;
    client.call_raw(method, params)
}

fn to_params<T: Serialize>(value: &T) -> Result<Option<Value>> {
    Ok(Some(serde_json::to_value(value).map_err(|error| {
        GrainError::io_reason("json_encode", error.to_string())
    })?))
}

// ---------------------------------------------------------------------------
// notes list/get/search

fn run_notes(data_dir: &DataDir, sub: &NotesSub) -> Result<i32> {
    match sub {
        NotesSub::List {
            project,
            tags,
            limit,
            offset,
            json,
        } => {
            let query = ListQuery {
                project: project.clone(),
                tags: tags.clone(),
                limit: *limit,
                offset: *offset,
            };
            let result: ListResult = call(data_dir, M_NOTES_LIST, to_params(&query)?)?;
            if *json {
                output::print_json(&result)?;
            } else {
                for note in &result.notes {
                    output::print_line(&format!("{}\t{}\t{}", note.path, note.project, note.title));
                }
                output::print_line(&format!(
                    "共 {} 条，本页 {} 条（limit={} offset={}）",
                    result.total,
                    result.notes.len(),
                    result.limit,
                    result.offset
                ));
                if result.index_stale {
                    eprintln!(
                        "警告：索引不完整（indexStale=true），列表可能不完整；可运行 `grain index rebuild`"
                    );
                }
            }
            Ok(0)
        }
        NotesSub::Get { path, json } => {
            let path = layout::normalize_relative(path)?;
            let note: Note = call(data_dir, M_NOTES_GET, to_params(&PathParams { path })?)?;
            if *json {
                output::print_json(&note)?;
            } else {
                let mut markdown = human::render_note_markdown(&note);
                if !markdown.ends_with('\n') {
                    markdown.push('\n');
                }
                output::print_stdout(&markdown);
            }
            Ok(0)
        }
        NotesSub::Search {
            query,
            project,
            tags,
            limit,
            json,
        } => {
            let query = SearchQuery {
                query: query.clone(),
                project: project.clone(),
                tags: tags.clone(),
                limit: *limit,
            };
            let result: SearchResult = call(data_dir, M_NOTES_SEARCH, to_params(&query)?)?;
            if result.hits.is_empty() {
                let reason = human::search_zero_reason(&result);
                return Err(search_zero_hit(reason));
            }
            if *json {
                output::print_json(&result)?;
            } else {
                for hit in &result.hits {
                    output::print_line(&format!(
                        "{}\t{}\t{}",
                        hit.path,
                        hit.title,
                        human::one_line(&hit.snippet)
                    ));
                }
                output::print_line(&format!(
                    "共 {} 条命中（limit={}）；substringScan={}",
                    result.total_hits,
                    query.page_limit(),
                    result.substring_scan.as_str()
                ));
                if result.index_stale {
                    eprintln!("警告：索引不完整（indexStale=true），检索可能漏检");
                }
            }
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------------------
// index status/rebuild

fn run_index(data_dir: &DataDir, sub: &IndexSub) -> Result<i32> {
    match sub {
        IndexSub::Status { json } => {
            let status: IndexStatus = call(data_dir, M_INDEX_STATUS, None)?;
            if *json {
                output::print_json(&status)?;
            } else {
                output::print_stdout(&human::format_index_status(&status));
            }
            Ok(0)
        }
        IndexSub::Rebuild { accept_external } => {
            eprintln!(
                "正在重建索引（不阻塞读；未确认的外部修改会返回 E_CONFLICT，需要 --accept-external）…"
            );
            let result: RebuildResult = call(
                data_dir,
                M_INDEX_REBUILD,
                to_params(&RebuildParams {
                    accept_external: *accept_external,
                })?,
            )?;
            output::print_line(&format!(
                "索引重建完成：rows={} secrets={} durationMs={}",
                result.rows, result.secrets, result.duration_ms
            ));
            if !result.accepted.is_empty() {
                output::print_line(&format!("已接受外部修改 {} 项：", result.accepted.len()));
                for path in &result.accepted {
                    output::print_line(&format!("  {path}"));
                }
            }
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------------------
// doctor check

fn run_doctor(data_dir: &DataDir, sub: &DoctorSub) -> Result<i32> {
    match sub {
        DoctorSub::Check {
            deep,
            perf,
            fix_acl,
            json,
        } => {
            let params = DoctorParams {
                deep: *deep,
                perf: *perf,
                fix_acl: *fix_acl,
            };
            let report: DoctorReport = match call(data_dir, M_DOCTOR_CHECK, to_params(&params)?) {
                Ok(report) => report,
                Err(error) if *fix_acl && error.code == ErrorCode::Io => {
                    // Bootstrap case: the daemon refuses to start because the
                    // existing `.grain/` DACL is too wide (fail-closed, R1), so
                    // the daemon-side `doctor --fix-acl` cannot run yet. Repair
                    // the sensitive runtime paths locally, then retry the IPC
                    // call (which may now start the daemon).
                    let repaired = local_acl_repair(data_dir)?;
                    let mut report: DoctorReport =
                        call(data_dir, M_DOCTOR_CHECK, to_params(&params)?)?;
                    if !repaired.is_empty() {
                        let fixed = report.fixed.get_or_insert_with(Vec::new);
                        fixed.extend(repaired);
                    }
                    report
                }
                Err(error) => return Err(error),
            };
            if *json {
                output::print_json(&report)?;
            } else {
                print_doctor_human(&report);
            }
            // Findings exit 3 while still printing the report (§7.7 exception).
            Ok(if report.ok { 0 } else { 3 })
        }
    }
}

/// Locally repair the permissions of `.grain/` runtime paths so that the daemon
/// can start and run the authoritative `doctor.check --fix-acl` (bootstrap for
/// a data directory whose ACL was widened outside Grain). Returns the repaired
/// paths for the report's `fixed` list.
fn local_acl_repair(data_dir: &DataDir) -> Result<Vec<String>> {
    let mut repaired = Vec::new();
    let dirs = [
        data_dir.grain_dir(),
        data_dir.authority_dir(),
        data_dir.objects_dir(),
        data_dir.index_dir(),
        data_dir.drift_dir(),
        data_dir.shares_dir(),
        data_dir.backup_dir(),
    ];
    // Replace the DACL (do not just add grants): explicit Everyone/foreign ACEs
    // added outside Grain must be removed, otherwise the fail-closed daemon keeps
    // refusing to start and the bootstrap repair cannot converge (verify CR-1).
    for dir in dirs {
        grain_core::platform::reset_private_dacl(&dir, true)?;
        grain_core::platform::verify_private(&dir, true).map_err(|error| {
            GrainError::io_reason(
                "acl_repair_failed",
                format!(
                    "本地修复后复核仍不满足私有权限：{}（{}）；请确认当前用户是路径所有者",
                    dir.display(),
                    error.code.as_str()
                ),
            )
        })?;
        repaired.push(dir.display().to_string());
    }
    for file in [
        data_dir.token_path(),
        data_dir.daemon_lock_path(),
        data_dir.settings_path(),
        data_dir.daemon_json_path(),
        data_dir.grain_dir().join(daemon::DAEMON_STDIO_LOG_NAME),
        grain_core::ipc_client::ipc_record_path(data_dir),
    ] {
        if file.is_file() {
            grain_core::platform::reset_private_dacl(&file, false)?;
            grain_core::platform::verify_private(&file, false).map_err(|error| {
                GrainError::io_reason(
                    "acl_repair_failed",
                    format!(
                        "本地修复后复核仍不满足私有权限：{}（{}）；请确认当前用户是路径所有者",
                        file.display(),
                        error.code.as_str()
                    ),
                )
            })?;
            repaired.push(file.display().to_string());
        }
    }
    Ok(repaired)
}

fn print_doctor_human(report: &DoctorReport) {
    output::print_line(&format!("ok: {}", report.ok));
    output::print_line(&format!("checkedAt: {}", report.checked_at));
    output::print_line(&format!("durationMs: {}", report.duration_ms));
    output::print_line(&format!("summary: {}", report.summary));
    if let Some(fixed) = &report.fixed {
        if !fixed.is_empty() {
            output::print_line(&format!("已修复 {} 项：", fixed.len()));
            for path in fixed {
                output::print_line(&format!("  {path}"));
            }
        }
    }
    for issue in &report.issues {
        output::print_line(&format!("- [{}] {}", issue.code, issue.message));
        if let Some(details) = &issue.details {
            output::print_line(&format!("  {}", human::format_value(details)));
        }
    }
}

// ---------------------------------------------------------------------------
// settings get/set

fn run_settings(data_dir: &DataDir, sub: &SettingsSub) -> Result<i32> {
    match sub {
        SettingsSub::Get { key, json } => {
            let raw = call_raw(
                data_dir,
                M_SETTINGS_GET,
                to_params(&SettingsGetParams { key: key.clone() })?,
            )?;
            match key {
                Some(key) => {
                    let value = extract_setting_value(&raw, key)?;
                    if *json {
                        output::print_json(&value)?;
                    } else {
                        output::print_line(&human::format_value(&value));
                    }
                }
                None => {
                    let values = extract_settings_map(&raw)?;
                    if *json {
                        output::print_json(&serde_json::json!({ "values": values }))?;
                    } else {
                        for (name, value) in &values {
                            output::print_line(&format!(
                                "{} = {}",
                                name,
                                human::format_value(value)
                            ));
                        }
                    }
                }
            }
            Ok(0)
        }
        SettingsSub::Set { key, value } => {
            if key.trim().is_empty() {
                return Err(GrainError::invalid_field("key", "设置项名称不能为空"));
            }
            let parsed = parse_setting_value(value);
            // Known keys are validated before touching the daemon so an illegal
            // value is always E_INVALID/exit 2 (§7.5/§7.6).
            grain_core::config::validate_value(key, &parsed)?;
            let _ = call_raw(
                data_dir,
                M_SETTINGS_SET,
                to_params(&SettingsSetParams {
                    key: key.clone(),
                    value: parsed.clone(),
                })?,
            )?;
            output::print_line(&format!("已设置 {key} = {}", human::format_value(&parsed)));
            Ok(0)
        }
    }
}

/// Tolerantly extract the `{values:{...}}` map from `settings.get`.
fn extract_settings_map(raw: &Value) -> Result<BTreeMap<String, Value>> {
    if let Some(values) = raw.get("values") {
        if let Some(map) = values.as_object() {
            return Ok(map
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect());
        }
    }
    if let Some(map) = raw.as_object() {
        return Ok(map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect());
    }
    Err(GrainError::io_reason(
        "settings_decode",
        "settings.get 响应不是设置对象",
    ))
}

/// Tolerantly extract a single setting value from `settings.get`.
fn extract_setting_value(raw: &Value, key: &str) -> Result<Value> {
    if !raw.is_object() {
        // Daemon returned the value itself (`settings get <key>` JSON contract).
        return Ok(raw.clone());
    }
    if let Some(values) = raw.get("values") {
        if let Some(value) = values.get(key) {
            return Ok(value.clone());
        }
    }
    if let Some(value) = raw.get(key) {
        return Ok(value.clone());
    }
    if let Some(value) = raw.get("value") {
        return Ok(value.clone());
    }
    if let Some(map) = raw.as_object() {
        if map.len() == 1 {
            if let Some(value) = map.values().next() {
                return Ok(value.clone());
            }
        }
    }
    Err(GrainError::io_reason(
        "settings_decode",
        format!("settings.get 响应缺少设置项 {key}"),
    ))
}

/// Parse a `settings set` value: JSON when it parses, otherwise a plain string
/// (`git`, `auto`, non-ASCII text, Windows paths, ...).
fn parse_setting_value(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        // A bare `null` token is far more likely meant as the literal text.
        Ok(Value::Null) => Value::String(raw.to_string()),
        Ok(value) => value,
        Err(_) => Value::String(raw.to_string()),
    }
}

// ---------------------------------------------------------------------------
// mcp info / rotate-token

fn run_mcp(data_dir: &DataDir, sub: &McpSub) -> Result<i32> {
    match sub {
        McpSub::Info { json } => {
            let info: McpInfo = call(data_dir, M_MCP_INFO, None)?;
            if *json {
                output::print_json(&info)?;
            } else {
                output::print_line(&format!("url: {}", info.url));
                output::print_line(&format!("tokenPath: {}", info.token_path));
                output::print_line(&format!("pid: {}", info.pid));
                output::print_line(&format!("host: {}", info.host));
                output::print_line(&format!("protocolVersion: {}", info.protocol_version));
                output::print_line(&format!(
                    "tools ({}): {}",
                    info.tools.len(),
                    info.tools.join(", ")
                ));
            }
            Ok(0)
        }
        McpSub::RotateToken => {
            let raw = call_raw(data_dir, M_MCP_ROTATE_TOKEN, None)?;
            let rotated_at = raw
                .get("rotatedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if rotated_at.is_empty() {
                output::print_line("token 已轮换；旧 token 立即失效");
            } else {
                output::print_line(&format!("token 已轮换（{rotated_at}）；旧 token 立即失效"));
            }
            Ok(0)
        }
        McpSub::Stdio => Err(GrainError::unsupported(
            "mcp stdio 由 grain 二进制直接执行；CLI 分发层不处理",
        )),
    }
}

// ---------------------------------------------------------------------------
// drift list/show/restore/purge

fn run_drift(data_dir: &DataDir, sub: &DriftSub) -> Result<i32> {
    match sub {
        DriftSub::List {
            limit,
            offset,
            json,
        } => {
            let page = PageParams {
                limit: *limit,
                offset: *offset,
            };
            let result: DriftList = call(data_dir, M_DRIFT_LIST, to_params(&page)?)?;
            if *json {
                output::print_json(&result)?;
            } else {
                for item in &result.items {
                    output::print_line(&format!(
                        "{}\tcount={}\tbytes={}",
                        item.ts,
                        item.count,
                        human::format_bytes(item.bytes)
                    ));
                }
                output::print_line(&format!(
                    "共 {} 条，本页 {} 条（limit={} offset={}）",
                    result.total,
                    result.items.len(),
                    result.limit,
                    result.offset
                ));
            }
            Ok(0)
        }
        DriftSub::Show { ts, json } => {
            let result: DriftShow = call(
                data_dir,
                M_DRIFT_SHOW,
                to_params(&TsParams { ts: ts.clone() })?,
            )?;
            if *json {
                output::print_json(&result)?;
            } else {
                output::print_line(&format!("ts: {}", result.ts));
                for item in &result.items {
                    output::print_line(&format!(
                        "{}\t{}",
                        item.path,
                        human::format_bytes(item.bytes)
                    ));
                }
            }
            Ok(0)
        }
        DriftSub::Restore { ts, path } => {
            let path = layout::normalize_relative(path)?;
            let _ = call_raw(
                data_dir,
                M_DRIFT_RESTORE,
                to_params(&DriftRestoreParams {
                    ts: ts.clone(),
                    path: path.clone(),
                })?,
            )?;
            output::print_line(&format!("已从漂移留证 {ts} 恢复 {path}"));
            Ok(0)
        }
        DriftSub::Purge { older_than } => {
            let result: PurgeResult = call(
                data_dir,
                M_DRIFT_PURGE,
                to_params(&PurgeParams {
                    older_than_days: *older_than,
                })?,
            )?;
            output::print_line(&format!("已清理 {} 项漂移留证", result.removed));
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------------------
// trash list/restore/purge

fn run_trash(data_dir: &DataDir, sub: &TrashSub) -> Result<i32> {
    match sub {
        TrashSub::List {
            limit,
            offset,
            json,
        } => {
            let page = PageParams {
                limit: *limit,
                offset: *offset,
            };
            let result: TrashList = call(data_dir, M_TRASH_LIST, to_params(&page)?)?;
            if *json {
                output::print_json(&result)?;
            } else {
                for item in &result.items {
                    output::print_line(&format!(
                        "{}\t{}\t{}\t{}\t{}",
                        item.id,
                        item.domain.as_str(),
                        item.path,
                        human::format_bytes(item.size),
                        item.deleted_at
                    ));
                }
                output::print_line(&format!(
                    "共 {} 条，本页 {} 条（limit={} offset={}）",
                    result.total,
                    result.items.len(),
                    result.limit,
                    result.offset
                ));
            }
            Ok(0)
        }
        TrashSub::Restore { id } => {
            let _ = call_raw(
                data_dir,
                M_TRASH_RESTORE,
                to_params(&TrashRestoreParams { id: id.clone() })?,
            )?;
            output::print_line(&format!("已从回收站恢复 {id}"));
            Ok(0)
        }
        TrashSub::Purge { older_than } => {
            let result: PurgeResult = call(
                data_dir,
                M_TRASH_PURGE,
                to_params(&PurgeParams {
                    older_than_days: *older_than,
                })?,
            )?;
            output::print_line(&format!("已清理 {} 项回收站条目", result.removed));
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------------------
// disk usage

fn run_disk(data_dir: &DataDir, sub: &DiskSub) -> Result<i32> {
    match sub {
        DiskSub::Usage { json } => {
            let usage: DiskUsage = call(data_dir, M_DISK_USAGE, None)?;
            if *json {
                output::print_json(&usage)?;
            } else {
                output::print_stdout(&human::format_disk_usage(&usage));
            }
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------------------
// local settings resolution used by daemon management

/// Effective daemon port (`.grain/settings.json`, default `47821`).
pub(crate) fn configured_port(data_dir: &DataDir) -> u16 {
    Settings::load(&data_dir.settings_path())
        .map(|settings| settings.daemon_port())
        .unwrap_or(grain_core::constants::DEFAULT_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("grain").chain(args.iter().copied()))
            .unwrap_or_else(|error| panic!("parse {args:?}: {error}"))
    }

    #[test]
    fn every_cli_ipc_method_is_registered_by_the_daemon() {
        for method in ALL_METHODS {
            assert!(
                grain_core::protocol::IPC_METHODS.contains(&method),
                "CLI uses unregistered IPC method {method}"
            );
        }
    }

    #[test]
    fn setting_values_parse_as_json_when_possible() {
        assert_eq!(parse_setting_value("true"), Value::Bool(true));
        assert_eq!(parse_setting_value("false"), Value::Bool(false));
        assert_eq!(parse_setting_value("47821"), serde_json::json!(47821));
        assert_eq!(parse_setting_value("0.5"), serde_json::json!(0.5));
        assert_eq!(parse_setting_value("git"), Value::String("git".into()));
        assert_eq!(parse_setting_value("自动"), Value::String("自动".into()));
        assert_eq!(
            parse_setting_value("C:\\data\\grain"),
            Value::String("C:\\data\\grain".into())
        );
        // A bare `null` token is kept as literal text, not a null value.
        assert_eq!(parse_setting_value("null"), Value::String("null".into()));
    }

    #[test]
    fn settings_responses_are_parsed_tolerantly() {
        let wrapped = serde_json::json!({"values": {"daemon.port": 47900, "sync.backend": "git"}});
        let map = extract_settings_map(&wrapped).unwrap();
        assert_eq!(map.get("daemon.port"), Some(&serde_json::json!(47900)));
        assert_eq!(map.get("sync.backend"), Some(&serde_json::json!("git")));
        assert_eq!(
            extract_setting_value(&wrapped, "daemon.port").unwrap(),
            serde_json::json!(47900)
        );

        let bare = serde_json::json!({"daemon.port": 47900});
        assert_eq!(
            extract_setting_value(&bare, "daemon.port").unwrap(),
            serde_json::json!(47900)
        );
        assert_eq!(
            extract_setting_value(&serde_json::json!(true), "sync.auto").unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            extract_setting_value(&serde_json::json!({"value": "auto"}), "ipc.mode").unwrap(),
            Value::String("auto".into())
        );
        assert!(extract_settings_map(&serde_json::json!("nope")).is_err());
    }

    #[test]
    fn unknown_search_reason_never_claims_absence() {
        let error = GrainError::not_found("知识库没有相关内容");
        let normalized = normalize_error(error, true);
        assert!(!normalized.message.starts_with("知识库没有"));
        assert!(normalized.message.contains("不完整") || normalized.message.contains("漏检"));
    }

    #[test]
    fn known_search_reasons_pass_through() {
        for reason in grain_core::error::SearchReason::all() {
            let error = search_zero_hit(reason);
            let normalized = normalize_error(error.clone(), true);
            assert_eq!(normalized.reason(), Some(reason.as_str()));
            assert_eq!(normalized.message, error.message);
        }
        // Non-search commands keep plain E_NOT_FOUND.
        let plain = GrainError::not_found("笔记不存在");
        assert_eq!(normalize_error(plain.clone(), false).message, plain.message);
    }

    #[test]
    fn known_incomplete_reason_never_claims_absence() {
        let wrong = GrainError::not_found("知识库没有相关内容")
            .with_reason(grain_core::error::SearchReason::IndexStale.as_str());
        let normalized = normalize_error(wrong, true);
        assert_eq!(normalized.reason(), Some("index_stale"));
        assert!(normalized.message.contains("不完整") || normalized.message.contains("漏检"));
    }

    #[test]
    fn bench_foreground_and_stdio_are_not_handled_by_execute() {
        let bench = parse(&["bench", "--docs", "10"]);
        assert_eq!(execute(bench), 3);

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let foreground = parse(&["daemon", "start", "--foreground", "--data-dir", data_dir]);
        assert_eq!(execute(foreground), 3);

        let stdio = parse(&["mcp", "stdio", "--data-dir", data_dir]);
        assert_eq!(execute(stdio), 3);
    }

    #[test]
    fn skill_is_printed_locally_without_a_daemon() {
        let code = execute(parse(&["skill"]));
        assert_eq!(code, 0);
    }

    #[test]
    fn invalid_write_inputs_exit_two_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();

        let bad_setting = parse(&[
            "settings",
            "set",
            "daemon.port",
            "0",
            "--data-dir",
            data_dir,
        ]);
        assert_eq!(execute(bad_setting), 2);

        let bad_note_path = parse(&["notes", "get", "../etc/passwd", "--data-dir", data_dir]);
        assert_eq!(execute(bad_note_path), 2);
    }

    #[test]
    fn configured_port_defaults_to_47821() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        assert_eq!(configured_port(&data), 47821);
    }
}
