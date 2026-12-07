//! `grain sync` command group (`docs/architecture.md` §7.1/§7.4/§7.7).
//!
//! All sync work happens in the daemon: this module only translates CLI
//! arguments to IPC calls and renders results. `--json` is registered on
//! `status`/`doctor` only; a write command carrying `--json` is an unknown option
//! (clap exits 2). Finding `sync doctor` reports still print to stdout and exit 3.

use grain_core::config::Settings;
use grain_core::error::{GrainError, Result};
use grain_core::layout::DataDir;
use grain_core::protocol::SyncInitParams;
use grain_core::sync::{
    SyncConfigParams, SyncInitResult, SyncOpOutcome, SyncStatus, SyncTrustParams, SyncTrustResult,
};
use grain_core::types::DoctorReport;
use serde_json::Value;

use crate::output;
use crate::SyncSub;

use super::{
    call, call_raw, to_params, M_SYNC_CONFIG, M_SYNC_DOCTOR, M_SYNC_INIT, M_SYNC_PULL, M_SYNC_PUSH,
    M_SYNC_STATUS, M_SYNC_TRUST,
};

pub(crate) fn run(data_dir: &DataDir, sub: &SyncSub) -> Result<i32> {
    match sub {
        SyncSub::Init { remote } => {
            let result: SyncInitResult = call(
                data_dir,
                M_SYNC_INIT,
                to_params(&SyncInitParams {
                    remote: remote.clone(),
                })?,
            )?;
            output::print_line(&format!(
                "同步仓库已初始化（backend={}，远端已配置；.gitattributes 已补齐 `* text eol=lf`）",
                result.backend
            ));
            Ok(0)
        }
        SyncSub::Config {
            backend,
            auto,
            interval,
            quiet,
            pull_on_start,
            op_timeout,
        } => {
            let params = SyncConfigParams {
                backend: backend.clone(),
                auto: *auto,
                interval_minutes: *interval,
                quiet_seconds: *quiet,
                pull_on_start: *pull_on_start,
                op_timeout_seconds: *op_timeout,
            };
            if params.is_empty() {
                return Err(GrainError::invalid_field(
                    "params",
                    "至少提供一个选项：--backend/--auto/--interval/--quiet/--pull-on-start/--op-timeout",
                ));
            }
            // Validate locally first so an illegal value is always E_INVALID/exit 2
            // naming the appendix-A field (same contract as `settings set`).
            for (key, value) in params.entries() {
                grain_core::config::validate_value(key, &value)?;
            }
            let raw: Value = call_raw(data_dir, M_SYNC_CONFIG, to_params(&params)?)?;
            let settings = raw.get("settings").cloned().unwrap_or(Value::Null);
            output::print_line("同步设置已更新：");
            output::print_line(&format!(
                "  backend={} auto={} intervalMinutes={} quietSeconds={} pullOnStart={} opTimeoutSeconds={}",
                settings
                    .get("backend")
                    .and_then(Value::as_str)
                    .unwrap_or("-"),
                settings
                    .get("auto")
                    .and_then(Value::as_bool)
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                settings
                    .get("intervalMinutes")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "-".to_string()),
                settings
                    .get("quietSeconds")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "-".to_string()),
                settings
                    .get("pullOnStart")
                    .and_then(Value::as_bool)
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                settings
                    .get("opTimeoutSeconds")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "-".to_string()),
            ));
            Ok(0)
        }
        SyncSub::Pull => {
            let outcome = call_sync_op(data_dir, M_SYNC_PULL)?;
            print_op_outcome(&outcome);
            Ok(0)
        }
        SyncSub::Push => {
            let outcome = call_sync_op(data_dir, M_SYNC_PUSH)?;
            print_op_outcome(&outcome);
            Ok(0)
        }
        SyncSub::Status { json } => {
            let status: SyncStatus = call(data_dir, M_SYNC_STATUS, None)?;
            if *json {
                output::print_json(&status)?;
            } else {
                print_status_human(&status);
            }
            Ok(0)
        }
        SyncSub::Doctor { json } => {
            let report: DoctorReport = call(data_dir, M_SYNC_DOCTOR, None)?;
            if *json {
                output::print_json(&report)?;
            } else {
                output::print_line(&format!("ok: {}", report.ok));
                output::print_line(&format!("checkedAt: {}", report.checked_at));
                output::print_line(&format!("durationMs: {}", report.duration_ms));
                output::print_line(&format!("summary: {}", report.summary));
                for issue in &report.issues {
                    output::print_line(&format!("- {}: {}", issue.code, issue.message));
                }
            }
            // Findings exit 3 while still printing the report (§7.7 exception).
            Ok(if report.ok { 0 } else { 3 })
        }
        SyncSub::TrustHost { yes, force } => {
            // §6.7/§7.4: display the fingerprint **first**, then only on `--yes`
            // write. The unconfirmed IPC call is documented as `E_INVALID`
            // (`confirmation_required`) and its message carries the sampled host
            // key fingerprint; the CLI prints that before the confirmed call.
            let unconfirmed = SyncTrustParams {
                host: None,
                force: *force,
                confirm: false,
            };
            match call::<SyncTrustResult>(data_dir, M_SYNC_TRUST, to_params(&unconfirmed)?) {
                Ok(display) => {
                    output::print_line(&format!("主机: {}", display.host));
                    output::print_line(&format!("指纹: {}", display.fingerprint));
                }
                Err(error) if error.reason() == Some("confirmation_required") => {
                    output::print_line(&format!("指纹: {}", error.message));
                }
                Err(error) => return Err(error),
            }
            if !*yes {
                // Display only, exit 2 E_INVALID (no write happened).
                return Err(GrainError::invalid(
                    "信任主机需要确认：请核对上方指纹后加 --yes 重新运行（已存在不同密钥时加 --force）",
                )
                .with_reason("confirmation_required"));
            }
            let result: SyncTrustResult = call(
                data_dir,
                M_SYNC_TRUST,
                to_params(&SyncTrustParams {
                    host: None,
                    force: *force,
                    confirm: true,
                })?,
            )?;
            output::print_line(&format!("主机: {}", result.host));
            output::print_line(&format!("指纹: {}", result.fingerprint));
            if result.written {
                output::print_line("已写入 .grain/known_hosts（SSH 严格校验仍然开启）");
            } else {
                output::print_line("该主机密钥已信任（未重复写入）");
            }
            Ok(0)
        }
    }
}

/// `sync.pull`/`sync.push` return `{ok:true,result:{...}}` (§7.4).
fn call_sync_op(data_dir: &DataDir, method: &str) -> Result<SyncOpOutcome> {
    let raw: Value = call_raw(data_dir, method, None)?;
    let result = raw.get("result").cloned().unwrap_or(raw);
    serde_json::from_value(result).map_err(|error| {
        GrainError::io_reason("sync_result_decode", format!("同步结果格式非法：{error}"))
    })
}

fn print_op_outcome(outcome: &SyncOpOutcome) {
    output::print_line(&format!(
        "{} 完成（{}，{}）",
        outcome.op, outcome.result, outcome.at
    ));
    if let Some(affected) = outcome.paths_affected {
        output::print_line(&format!("受影响路径: {affected}"));
    }
    if let Some(paths) = &outcome.paths {
        for path in paths {
            output::print_line(&format!("  - {path}"));
        }
    }
}

fn print_status_human(status: &SyncStatus) {
    output::print_line(&format!("backend: {}", status.backend));
    output::print_line(&format!(
        "repo: configured={} remote={} branch={} head={} dirty={} pendingCommits={}",
        status.repo.configured,
        status.repo.remote,
        status.repo.branch.as_deref().unwrap_or("-"),
        status
            .repo
            .head
            .as_deref()
            .map(|head| head.chars().take(12).collect::<String>())
            .unwrap_or_else(|| "-".to_string()),
        status.repo.dirty,
        status.repo.pending_commits
    ));
    output::print_line(&format!(
        "settings: auto={} intervalMinutes={} quietSeconds={} pullOnStart={} opTimeoutSeconds={}",
        status.settings.auto,
        status.settings.interval_minutes,
        status.settings.quiet_seconds,
        status.settings.pull_on_start,
        status.settings.op_timeout_seconds
    ));
    output::print_line(&format!(
        "scheduler: enabled={} running={} nextRunAt={} lastRunAt={} lastResult={}",
        status.scheduler.enabled,
        status.scheduler.running,
        status.scheduler.next_run_at.as_deref().unwrap_or("-"),
        status.scheduler.last_run_at.as_deref().unwrap_or("-"),
        status.scheduler.last_result.as_deref().unwrap_or("-")
    ));
    match &status.pending.window {
        None => output::print_line(&format!("pending: stuck={} window=-", status.pending.stuck)),
        Some(window) => {
            output::print_line(&format!(
                "pending: stuck={} window: startedAt={} preHead={} pathCount={}",
                status.pending.stuck,
                window.started_at,
                window.pre_head.as_deref().unwrap_or("-"),
                window.path_count
            ));
            for path in &window.paths {
                output::print_line(&format!("  - {path}"));
            }
        }
    }
    match &status.last {
        None => output::print_line("last: -"),
        Some(last) => output::print_line(&format!(
            "last: {} {} at={} reason={}",
            last.op,
            last.result,
            last.at,
            last.reason.as_deref().unwrap_or("-")
        )),
    }
    output::print_line(&format!(
        "git: available={} version={}",
        status.git.available,
        status.git.version.as_deref().unwrap_or("-")
    ));
}

/// Reserve: keep the settings type in scope for the CLI contract test that the
/// `sync config` option names map to appendix A keys.
#[allow(dead_code)]
fn _settings_type() -> Settings {
    Settings::new()
}
