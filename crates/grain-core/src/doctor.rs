//! `doctor check [--deep] [--perf] [--fix-acl]` backend (`§7.1`).
//! Read-only unless `--fix-acl`; never reports a degraded system as healthy.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::audit::AuditHoleKind;
use crate::authority::intent_state;
use crate::backup::{
    read_curation_pending, read_journal, restore_site_dirs, JournalPhase, AUTHORITY_CORRUPT_PREFIX,
    CURATION_PENDING_FILE_NAME,
};
use crate::engine::Engine;
use crate::error::{GrainError, Result};
use crate::index::BuiltWith;
use crate::layout::now_rfc3339;
use crate::platform;
use crate::storage::quota::{
    check_write_space, CategoryQuota, WriteSpace, DOCTOR_DRIFT_OVER_LIMIT, DOCTOR_FREE_SPACE_LOW,
    DOCTOR_TRASH_OVER_LIMIT,
};
use crate::types::{DoctorIssue, DoctorReport, IndexHealthState};
use crate::vault::{format as vault_format, VaultAgentInspection};
use crate::watch;

/// `doctor` reports intent failures seen in `daemon.log` during this window.
const INTENT_FAILURE_LOOKBACK: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Deep object-integrity sampling bound (deterministic stride sampling).
const OBJECT_SAMPLE_MAX: usize = 64;
/// Path lists included in issue details are capped so reports stay small.
const DETAIL_SAMPLE_MAX: usize = 20;

/// Stable `doctor check` finding codes for backup restore sites
/// (`p2-backup-restore`; `§7.7`/`§10.3`, task 9.4). Append-only: the parser in
/// `tests::backup_restore_doctor_codes_match_architecture` requires the exact
/// same set to be documented in `§7.7`.
pub const DOCTOR_BACKUP_RESTORE_INCOMPLETE: &str = "backup.restore_incomplete";
pub const DOCTOR_BACKUP_CURATION_PENDING: &str = "backup.curation_pending";
pub const DOCTOR_BACKUP_ROLLBACK_FAILED: &str = "backup.rollback_failed";
pub const DOCTOR_BACKUP_RESTORE_UNRECOGNIZED: &str = "backup.restore_unrecognized";
pub const DOCTOR_BACKUP_AUTHORITY_QUARANTINED: &str = "backup.authority_quarantined";

/// Every backup-restore `doctor check` finding code (`§7.7`, task 9.4).
pub const BACKUP_RESTORE_DOCTOR_CODES: [&str; 5] = [
    DOCTOR_BACKUP_RESTORE_INCOMPLETE,
    DOCTOR_BACKUP_CURATION_PENDING,
    DOCTOR_BACKUP_ROLLBACK_FAILED,
    DOCTOR_BACKUP_RESTORE_UNRECOGNIZED,
    DOCTOR_BACKUP_AUTHORITY_QUARANTINED,
];

/// `engine.degraded_reasons()` entries that mean "backup restore site did not
/// converge" (S4, verify): exactly what `backup.rollback_failed` reports. Other
/// `backup.*` strings (scripts/tests, future additions) must not be guessed as
/// failures.
pub const BACKUP_MAINTENANCE_REASONS: [&str; 4] = [
    "backup.site_rollback_failed",
    "backup.site_forward_failed",
    "backup.site_unrecoverable",
    "backup.site_cleanup_failed",
];

/// Repair hints must name commands that actually exist in the P0 CLI (`§7.1`).
/// There is no `grain recovery` command: recovery runs inside daemon startup.
const REPAIR_RESTART_HINT: &str = "重启 daemon（grain daemon restart，启动时自动执行 recovery）";
const REPAIR_INDEX_REBUILD_HINT: &str = "执行 grain index rebuild";
#[cfg(test)]
const REPAIR_RESTART: &str = "grain daemon restart";
#[cfg(test)]
const REPAIR_INDEX_REBUILD: &str = "grain index rebuild";

pub fn check(engine: &Engine, deep: bool, perf: bool, fix_acl: bool) -> Result<DoctorReport> {
    let started = Instant::now();
    let mut issues: Vec<DoctorIssue> = Vec::new();
    let mut fixed: Vec<String> = Vec::new();
    let mut timings: Vec<String> = Vec::new();

    // --- Authority integrity -------------------------------------------------
    if let Err(error) = engine.authority().integrity_check() {
        issues.push(issue(
            "authority_integrity",
            format!("权威库完整性检查失败：{}", error.message),
            json!({ "reason": error.reason() }),
        ));
    }

    let files = match engine.authority().files() {
        Ok(files) => Some(files),
        Err(error) => {
            issues.push(issue(
                "authority_unreadable",
                format!("权威库读取失败：{}", error.message),
                json!({ "reason": error.reason() }),
            ));
            None
        }
    };

    // --- Index health --------------------------------------------------------
    let index_health_started = Instant::now();
    let health = engine.index().health();
    timings.push(format!(
        "indexHealth={}ms",
        index_health_started.elapsed().as_millis()
    ));
    match health.state {
        IndexHealthState::Ok => {}
        IndexHealthState::Pending => issues.push(issue(
            "index_pending",
            format!("索引未就绪（pending）：检索结果可能不完整；{REPAIR_INDEX_REBUILD_HINT}"),
            json!({ "pendingCount": health.pending_count }),
        )),
        IndexHealthState::Degraded => issues.push(issue(
            "index_degraded",
            format!("索引处于降级状态：检索结果可能不完整；{REPAIR_INDEX_REBUILD_HINT}"),
            json!({ "reason": health.reason }),
        )),
        IndexHealthState::Corrupt => issues.push(issue(
            "index_corrupt",
            format!("索引损坏：检索不可用；{REPAIR_INDEX_REBUILD_HINT} 从权威重建"),
            json!({ "reason": health.reason }),
        )),
    }
    if health.pending_count > 0 {
        issues.push(issue(
            "index_pending_docs",
            format!(
                "{} 条权威记录尚未补进索引；{REPAIR_RESTART_HINT} 或{REPAIR_INDEX_REBUILD_HINT}",
                health.pending_count
            ),
            json!({
                "count": health.pending_count,
                "sample": health.pending.iter().take(DETAIL_SAMPLE_MAX).cloned().collect::<Vec<_>>(),
            }),
        ));
    }
    let built_with = BuiltWith::from_settings(engine.settings());
    if health.built_with != built_with {
        issues.push(issue(
            "index_built_with_mismatch",
            "分词/归一化设置与当前索引不一致，需重建索引后检索才一致",
            json!({
                "builtWith": {
                    "nfkc": health.built_with.nfkc,
                    "asciiIdentifierSplit": health.built_with.ascii_identifier_split,
                },
                "current": {
                    "nfkc": built_with.nfkc,
                    "asciiIdentifierSplit": built_with.ascii_identifier_split,
                },
            }),
        ));
    }

    // --- Unindexed / unregistered working-tree files -------------------------
    if let Some(files) = &files {
        let registered: HashSet<&str> = files.iter().map(|record| record.path.as_str()).collect();
        let scan_started = Instant::now();
        match watch::scan_managed_files(engine.data_dir()) {
            Ok(present) => {
                timings.push(format!("treeScan={}ms", scan_started.elapsed().as_millis()));
                let mut unindexed: Vec<String> = present
                    .into_iter()
                    .filter(|path| !registered.contains(path.as_str()))
                    .collect();
                unindexed.sort();
                if !unindexed.is_empty() {
                    issues.push(issue(
                        "unindexed_files",
                        format!(
                            "{} 个未登记文件不会进入知识库/索引；确认后用 grain index rebuild --accept-external 收编或移走",
                            unindexed.len()
                        ),
                        json!({
                            "count": unindexed.len(),
                            "sample": unindexed.iter().take(DETAIL_SAMPLE_MAX).cloned().collect::<Vec<_>>(),
                        }),
                    ));
                }
            }
            Err(error) => issues.push(issue(
                "working_tree_scan_incomplete",
                "工作区扫描不完整，无法确认未登记文件",
                json!({ "reason": watch::short_reason(&error) }),
            )),
        }
    }

    // --- Drift evidence ------------------------------------------------------
    // Effective settings (persisted file preferred) so a `settings set` is
    // reflected without a daemon restart.
    let storage_settings = engine.effective_settings();
    let drift_scan = watch::drift::scan_evidence(engine.data_dir());
    if !drift_scan.complete {
        issues.push(issue(
            "drift_scan_incomplete",
            "漂移留证目录扫描不完整；保留策略已跳过删除，请人工检查 .grain/drift",
            json!({ "batches": drift_scan.items.len() }),
        ));
    }
    match watch::drift::pending_restores(engine.authority()) {
        Ok(pending) if !pending.is_empty() => issues.push(issue(
            "drift_restore_pending",
            format!(
                "{} 个漂移还原失败仍在重试；确认目标文件未被占用后{REPAIR_RESTART_HINT}",
                pending.len()
            ),
            json!({
                "count": pending.len(),
                "sample": pending.iter().take(DETAIL_SAMPLE_MAX).map(|item| json!({
                    "path": item.path,
                    "reason": item.reason,
                })).collect::<Vec<_>>(),
            }),
        )),
        Ok(_) => {}
        Err(error) => issues.push(issue(
            "drift_meta_corrupt",
            "漂移待还原记录损坏，恢复流程无法重试该现场",
            json!({ "reason": watch::short_reason(&error) }),
        )),
    }

    // --- Drift quota (`§10.2`: drift_over_limit) -----------------------------
    // Same `CategoryQuota::measure(...).over` judgement as `disk usage`, so the
    // single-source rule applies to doctor findings as well.
    let drift_quota = CategoryQuota::measure(
        drift_scan.total_bytes(),
        storage_settings.drift_max_bytes(),
        storage_settings.drift_keep_days(),
    );
    if drift_quota.over {
        issues.push(issue(
            DOCTOR_DRIFT_OVER_LIMIT,
            format!(
                "漂移留证占用 {} 字节超过 drift.maxBytes={} 字节；运行 grain drift purge",
                drift_quota.used_bytes, drift_quota.max_bytes
            ),
            json!({
                "bytes": drift_quota.used_bytes,
                "maxBytes": drift_quota.max_bytes,
                "keepDays": drift_quota.keep_days,
            }),
        ));
    }

    // --- Trash ---------------------------------------------------------------
    match trash_stats(engine) {
        Ok((count, bytes)) => {
            let trash_quota = CategoryQuota::measure(
                bytes,
                storage_settings.trash_max_bytes(),
                storage_settings.trash_keep_days(),
            );
            if trash_quota.over {
                issues.push(issue(
                    DOCTOR_TRASH_OVER_LIMIT,
                    format!(
                        "回收站占用 {} 字节超过 trash.maxBytes={} 字节；运行 grain trash purge",
                        trash_quota.used_bytes, trash_quota.max_bytes
                    ),
                    json!({
                        "entries": count,
                        "bytes": trash_quota.used_bytes,
                        "maxBytes": trash_quota.max_bytes,
                    }),
                ));
            }
        }
        Err(error) => issues.push(issue(
            "trash_unreadable",
            format!("回收站记录读取失败：{}", error.message),
            json!({ "reason": error.reason() }),
        )),
    }

    // --- Free space (`§10.2`: free_space_low) --------------------------------
    let min_free = storage_settings.storage_min_free_bytes();
    if min_free != 0 {
        match check_write_space(fs2::available_space(engine.data_dir().root()), min_free) {
            WriteSpace::Short { free, min_free } => issues.push(issue(
                DOCTOR_FREE_SPACE_LOW,
                format!(
                    "磁盘剩余空间 {} 字节低于 storage.minFreeBytes={} 字节；请释放磁盘空间或调低 storage.minFreeBytes",
                    free, min_free
                ),
                json!({ "freeBytes": free, "minFreeBytes": min_free }),
            )),
            WriteSpace::Unknown => engine.log_disk_space_unknown("doctor"),
            WriteSpace::Enough => {}
        }
    }

    // --- Intents -------------------------------------------------------------
    match engine.authority().intents() {
        Ok(intents) => {
            let unfinished: Vec<_> = intents
                .iter()
                .filter(|intent| intent.state != intent_state::FAILED)
                .collect();
            if !unfinished.is_empty() {
                issues.push(issue(
                    "unfinished_intents",
                    format!(
                        "{} 个未完成事务（intent）未收敛；{REPAIR_RESTART_HINT} 并查看 daemon.log",
                        unfinished.len()
                    ),
                    json!({
                        "count": unfinished.len(),
                        "sample": unfinished.iter().take(DETAIL_SAMPLE_MAX).map(|intent| json!({
                            "kind": intent.kind,
                            "path": intent.path,
                            "state": intent.state,
                        })).collect::<Vec<_>>(),
                    }),
                ));
            }
            let failed: Vec<_> = intents
                .iter()
                .filter(|intent| intent.state == intent_state::FAILED)
                .collect();
            if !failed.is_empty() {
                issues.push(issue(
                    "stale_failed_intents",
                    format!(
                        "{} 个 failed 事务未被清理（应在写日志后清理）",
                        failed.len()
                    ),
                    json!({
                        "count": failed.len(),
                        "sample": failed.iter().take(DETAIL_SAMPLE_MAX).map(|intent| json!({
                            "kind": intent.kind,
                            "path": intent.path,
                            "reason": intent.reason,
                        })).collect::<Vec<_>>(),
                    }),
                ));
            }
        }
        Err(error) => issues.push(issue(
            "authority_intents_unreadable",
            format!("事务表读取失败：{}", error.message),
            json!({ "reason": error.reason() }),
        )),
    }

    let failures = watch::recent_intent_failures(engine, INTENT_FAILURE_LOOKBACK);
    if !failures.is_empty() {
        issues.push(issue(
            "recent_intent_failures",
            format!(
                "最近 {} 天有 {} 条事务失败记录；按 daemon.log 的 reason 修复后{REPAIR_RESTART_HINT}",
                INTENT_FAILURE_LOOKBACK.as_secs() / 86_400,
                failures.len()
            ),
            json!({
                "count": failures.len(),
                "sample": failures.iter().take(DETAIL_SAMPLE_MAX).map(|failure| json!({
                    "kind": failure.kind,
                    "path": failure.path,
                    "reason": failure.reason,
                    "ts": failure.ts,
                })).collect::<Vec<_>>(),
            }),
        ));
    }

    // --- Backup restore sites / authority quarantine (task 9.4) -------------
    check_backup_restore(engine, &mut issues);

    // --- Reported degraded state --------------------------------------------
    if engine.is_degraded() {
        issues.push(issue(
            "degraded",
            format!(
                "daemon 处于降级状态；按上述问题修复后{REPAIR_RESTART_HINT}，索引类问题{REPAIR_INDEX_REBUILD_HINT}"
            ),
            json!({ "reasons": engine.degraded_reasons() }),
        ));
    }

    // --- Permissions / ACL ---------------------------------------------------
    let agent_inspection = engine.vault().inspect_agents();
    let mut directories = private_directories(engine);
    if let Some(dir) = &agent_inspection.dir {
        let path = std::path::PathBuf::from(dir);
        if path.is_dir() && !directories.contains(&path) {
            directories.push(path);
        }
    }
    let vault_files = vault_file_paths(engine);
    if fix_acl {
        for directory in &directories {
            if !directory.exists() {
                continue;
            }
            // D6: replace the whole DACL (explicit broad ACEs, inherited grants
            // and NULL DACLs included) instead of only tightening the current
            // user's own grants, then re-verify the result.
            repair_private_path(directory, true, &mut fixed, &mut issues);
        }
        // Sensitive files shared with the daemon: `daemon.lock` is excluded from
        // private-dir scanning, so handle the three documented ones explicitly.
        let mut sensitive_files = vec![
            engine.data_dir().token_path(),
            engine.data_dir().daemon_lock_path(),
            engine.data_dir().settings_path(),
        ];
        sensitive_files.extend(vault_files.iter().cloned());
        for path in &sensitive_files {
            if !path.is_file() {
                continue;
            }
            repair_private_path(path, false, &mut fixed, &mut issues);
        }
    }
    for directory in &directories {
        if !directory.exists() {
            continue;
        }
        if let Err(error) = platform::verify_private(directory, true) {
            issues.push(issue(
                "acl_not_private",
                format!(
                    "目录权限不是仅当前用户可访问：{}（可用 doctor --fix-acl）",
                    directory.display()
                ),
                json!({
                    "path": directory.display().to_string(),
                    "reason": watch::short_reason(&error),
                }),
            ));
        }
    }
    // Vault control files are sensitive (`§8.3`): report wider-than-private
    // permissions read-only; `--fix-acl` repairs them above.
    for path in &vault_files {
        if let Err(error) = platform::verify_private(path, false) {
            issues.push(issue(
                "acl_not_private",
                format!(
                    "文件权限不是仅当前用户可访问：{}（可用 doctor --fix-acl）",
                    path.display()
                ),
                json!({
                    "path": path.display().to_string(),
                    "reason": watch::short_reason(&error),
                }),
            ));
        }
    }

    // --- Password vault (read-only; never probes the keyring) ----------------
    check_vault(engine, &agent_inspection, &mut issues);

    // --- Audit log (read-only; fail-closed never changes global health) ------
    check_audit(engine, &mut issues);
    if deep {
        check_audit_deep(engine, &mut issues);
    }

    // --- Sync backend (read-only, §6.7/§7.7) ---------------------------------
    // Only real defects of an *enabled* backend are findings: `sync.backend=none`
    // is the default install and must keep `doctor check` healthy (`sync doctor`
    // reports the not-configured state instead).
    issues.extend(crate::sync::ops::doctor_check_findings(engine));

    // --- Deep object sampling ------------------------------------------------
    if deep {
        let sample_started = Instant::now();
        match sample_object_integrity(engine) {
            Ok((checked, mismatches)) => {
                timings.push(format!(
                    "objectSample={}ms",
                    sample_started.elapsed().as_millis()
                ));
                if !mismatches.is_empty() {
                    issues.push(issue(
                        "object_integrity",
                        format!(
                            "对象抽样校验失败：{} / {} 个对象缺失或哈希不符；读取会返回 E_IO，需从备份/回收站恢复或重建",
                            mismatches.len(),
                            checked + mismatches.len()
                        ),
                        json!({
                            "checked": checked,
                            "mismatched": mismatches.len(),
                            "sample": mismatches.iter().take(DETAIL_SAMPLE_MAX).cloned().collect::<Vec<_>>(),
                        }),
                    ));
                }
            }
            Err(error) => issues.push(issue(
                "object_sample_failed",
                format!("对象抽样校验无法完成：{}", error.message),
                json!({ "reason": error.reason() }),
            )),
        }
    }

    // --- Report --------------------------------------------------------------
    let duration_ms = started.elapsed().as_millis() as u64;
    let mut summary = if issues.is_empty() {
        "健康：权威库、索引、漂移留证、回收站与权限检查均通过".to_string()
    } else {
        let codes: Vec<&str> = issues.iter().map(|issue| issue.code.as_str()).collect();
        format!("发现 {} 个问题：{}", issues.len(), codes.join(", "))
    };
    if perf {
        summary.push_str(&format!(
            "（perf: total={duration_ms}ms, {}）",
            timings.join(", ")
        ));
    }
    Ok(DoctorReport {
        ok: issues.is_empty(),
        issues,
        checked_at: now_rfc3339(),
        duration_ms,
        summary,
        fixed: if fix_acl { Some(fixed) } else { None },
    })
}

fn issue(code: &str, message: impl Into<String>, details: serde_json::Value) -> DoctorIssue {
    DoctorIssue {
        code: code.to_string(),
        message: message.into(),
        details: Some(details),
    }
}

/// Report backup-restore residue read-only (`§7.7`/§10.3, task 9.4): pending
/// curation scenes, unterminated replace journals, failed rollbacks (degraded
/// `backup.*` reasons) and preserved `authority-corrupt-<ts>/` evidence.
///
/// The findings are actionable but never repair anything themselves
/// (`--fix-acl` does not change them): a pending curation is a legitimate
/// two-phase scene, a non-terminal journal asks for a daemon restart so startup
/// recovery converges it, and a rollback failure asks for the `daemon.log`
/// `recovery.backup_site_*` events. Any finding makes `doctor check` exit 3.
fn check_backup_restore(engine: &Engine, issues: &mut Vec<DoctorIssue>) {
    match restore_site_dirs(engine.data_dir()) {
        Ok(sites) => {
            for site in sites {
                let site_name = site
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "backup-restore".to_string());
                // A `curation-pending.json` site is a valid two-phase scene, not
                // an unfinished import (`§5.13`/§6.13 step 4).
                if site.join(CURATION_PENDING_FILE_NAME).is_file() {
                    let mut details = json!({ "site": site_name });
                    if let Ok(pending) = read_curation_pending(&site) {
                        details["fileCount"] = json!(pending.file_count);
                        details["bytes"] = json!(pending.bytes);
                    }
                    issues.push(issue(
                        DOCTOR_BACKUP_CURATION_PENDING,
                        format!(
                            "存在待梳理的备份导入现场 .grain/backup-restore/{site_name}：写入 curation.json 后执行 \
                             grain backup import --resume <restoreId> 完成导入，或确认后人工删除该现场"
                        ),
                        details,
                    ));
                    continue;
                }
                match read_journal(&site) {
                    Ok(Some(journal)) => {
                        let phase = journal.phase.as_str();
                        if journal.phase == JournalPhase::RollingBack {
                            issues.push(issue(
                                DOCTOR_BACKUP_ROLLBACK_FAILED,
                                format!(
                                    "备份 replace 回滚未完成（现场 .grain/backup-restore/{site_name}，相位 \
                                     {phase}）：旧数据可能仍在 .grain/backup-<ts>/，请按 daemon.log 的 \
                                     recovery.backup_site_* 事件人工检查，不要手动删除旧数据"
                                ),
                                json!({
                                    "site": site_name,
                                    "phase": phase,
                                    "reasons": engine
                                        .degraded_reasons()
                                        .into_iter()
                                        .filter(|reason| reason.starts_with("backup."))
                                        .collect::<Vec<_>>(),
                                }),
                            ));
                        } else if journal.phase.is_terminal() {
                            issues.push(issue(
                                DOCTOR_BACKUP_RESTORE_INCOMPLETE,
                                format!(
                                    "备份导入现场 .grain/backup-restore/{site_name} 已完成（相位 {phase}）但未清理：\
                                     {REPAIR_RESTART_HINT} 让启动恢复清理残留现场"
                                ),
                                json!({ "site": site_name, "phase": phase }),
                            ));
                        } else {
                            issues.push(issue(
                                DOCTOR_BACKUP_RESTORE_INCOMPLETE,
                                format!(
                                    "备份 replace 现场 .grain/backup-restore/{site_name} 尚未收敛（相位 {phase}）：\
                                     {REPAIR_RESTART_HINT} 会按 journal 相位回滚/前滚；未确认前不要手工移动 notes/ 或 secrets/"
                                ),
                                json!({ "site": site_name, "phase": phase }),
                            ));
                        }
                    }
                    // The journal is written immediately after the site; a site
                    // without one is a pre-staging residue (package content at
                    // most, never user data) and startup recovery removes it.
                    Ok(None) => issues.push(issue(
                        DOCTOR_BACKUP_RESTORE_INCOMPLETE,
                        format!(
                            "备份导入现场 .grain/backup-restore/{site_name} 缺少 journal.json（残留现场）：\
                             {REPAIR_RESTART_HINT} 让启动恢复清理"
                        ),
                        json!({ "site": site_name }),
                    )),
                    // Corrupt journal / unknown phase / future version: recovery
                    // never guesses, so doctor must surface it (`§6.13` step 4).
                    Err(error) => issues.push(issue(
                        DOCTOR_BACKUP_RESTORE_UNRECOGNIZED,
                        format!(
                            "备份导入现场 .grain/backup-restore/{site_name} 的 journal.json 损坏或相位未知：\
                             恢复不会改动数据；请人工检查现场与 .grain/backup-<ts>/ 后再处理"
                        ),
                        json!({
                            "site": site_name,
                            "reason": watch::short_reason(&error),
                        }),
                    )),
                }
            }
        }
        Err(error) => issues.push(issue(
            DOCTOR_BACKUP_RESTORE_UNRECOGNIZED,
            "无法扫描 .grain/backup-restore/，无法确认是否有未完成的备份导入现场".to_string(),
            json!({ "reason": watch::short_reason(&error) }),
        )),
    }

    // A failed in-process/startup rollback or forward roll is recorded as a
    // degraded reason by recovery; the site should also exist above, but the
    // reason must never be silently hidden just because the site was moved away.
    // S4 (verify): only the documented recovery-maintenance degraded reasons map
    // to this finding; do not blanket-match every `backup.*` string (that could
    // surface script/test-injected reasons as if they were real failures).
    let backup_reasons: Vec<String> = engine
        .degraded_reasons()
        .into_iter()
        .filter(|reason| BACKUP_MAINTENANCE_REASONS.contains(&reason.as_str()))
        .collect();
    if !backup_reasons.is_empty() {
        issues.push(issue(
            DOCTOR_BACKUP_ROLLBACK_FAILED,
            format!(
                "备份 replace 现场收敛曾失败并保留现场；按 daemon.log 的 recovery.backup_site_* 事件人工处理，\
                 确认旧数据在 .grain/backup-<ts>/ 后{REPAIR_RESTART_HINT}"
            ),
            json!({ "reasons": backup_reasons }),
        ));
    }

    // `.grain/authority-corrupt-<ts>/`: `--offline` import quarantined a corrupt
    // authority database and preserves the evidence forever (`§6.8`).
    let mut quarantines: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(engine.data_dir().grain_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(AUTHORITY_CORRUPT_PREFIX)
                && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            {
                quarantines.push(name);
            }
        }
    }
    quarantines.sort();
    if !quarantines.is_empty() {
        issues.push(issue(
            DOCTOR_BACKUP_AUTHORITY_QUARANTINED,
            format!(
                "离线备份导入曾隔离损坏的权威库（{} 个目录）：隔离目录是证据、不会自动删除；\
                 确认当前权威库已恢复后可人工删除 .grain/authority-corrupt-<ts>/",
                quarantines.len()
            ),
            json!({
                "count": quarantines.len(),
                "sample": quarantines.iter().take(DETAIL_SAMPLE_MAX).cloned().collect::<Vec<_>>(),
            }),
        ));
    }
}

/// D6 repair: replace the path's DACL with the private one and verify it.
///
/// A path is only listed in `fixed` after [`platform::verify_private`] confirms
/// the result; a failed replacement/verification becomes an `acl_fix_failed`
/// finding, which makes the CLI exit 3 — the repair is never reported as
/// successful when it did not take effect.
fn repair_private_path(
    path: &std::path::Path,
    is_dir: bool,
    fixed: &mut Vec<String>,
    issues: &mut Vec<DoctorIssue>,
) {
    match platform::reset_private_dacl(path, is_dir)
        .and_then(|()| platform::verify_private(path, is_dir))
    {
        Ok(()) => fixed.push(path.display().to_string()),
        Err(error) => issues.push(issue(
            "acl_fix_failed",
            format!(
                "收紧 ACL 失败：{}；请确认当前用户是路径所有者（Windows 上可用管理员运行）",
                path.display()
            ),
            json!({
                "path": path.display().to_string(),
                "reason": watch::short_reason(&error),
            }),
        )),
    }
}

fn private_directories(engine: &Engine) -> Vec<std::path::PathBuf> {
    let data_dir = engine.data_dir();
    let mut directories = vec![
        data_dir.grain_dir(),
        data_dir.authority_dir(),
        data_dir.objects_dir(),
        data_dir.index_dir(),
        data_dir.drift_dir(),
        data_dir.shares_dir(),
        data_dir.backup_dir(),
    ];
    // Vault sensitive paths (`§8.3`/D11): `secrets/`, `secrets/.vault/` and
    // `secrets/.vault/wraps/`; only report/repair the ones that exist.
    for directory in [
        data_dir.secrets_dir(),
        vault_format::vault_dir(data_dir),
        vault_format::wraps_dir(data_dir),
    ] {
        if directory.is_dir() {
            directories.push(directory);
        }
    }
    directories
}

/// Existing vault control files (`meta.json`, `vault-state.json`, every wrap)
/// for permission checks and `doctor --fix-acl` (`§8.3`).
fn vault_file_paths(engine: &Engine) -> Vec<std::path::PathBuf> {
    let data_dir = engine.data_dir();
    let mut files = vec![
        vault_format::meta_path(data_dir),
        vault_format::vault_state_path(data_dir),
    ];
    if let Ok(entries) = std::fs::read_dir(vault_format::wraps_dir(data_dir)) {
        let mut wraps: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .map(|extension| extension == "json")
                        .unwrap_or(false)
            })
            .collect();
        wraps.sort();
        files.extend(wraps);
    }
    files.into_iter().filter(|path| path.is_file()).collect()
}

/// Read-only vault findings (`§10.3`, tasks 4.4): metadata/wrap readability and
/// version, residual wraps, credential wrap presence, KDF limits, `lockPending`
/// and agent material health. Must never unlock, probe the keyring or write.
fn check_vault(engine: &Engine, agent: &VaultAgentInspection, issues: &mut Vec<DoctorIssue>) {
    let inspection = engine.vault().inspect();
    if let Some(problem) = &inspection.metadata_issue {
        let hint = if problem.code == "E_UNSUPPORTED" {
            "密码库元数据版本高于当前 Grain：请升级 Grain，不得覆盖原文件"
        } else {
            "密码库元数据损坏或不可读：vault 操作会返回错误。不得覆盖原文件，请从 secrets/.vault 的备份恢复"
        };
        issues.push(issue(
            "vault_metadata_invalid",
            format!("{hint}（{}）", problem.code),
            json!({ "code": problem.code, "reason": problem.reason }),
        ));
    }
    if let Some(problem) = &inspection.state_issue {
        issues.push(issue(
            "vault_state_unreadable",
            format!(
                "vault 运行时状态损坏（{}）：按 fail-closed 视为 lockPending=true，重启后不会从钥匙串恢复会话；确认后运行 grain vault unlock 或修正 vault-state.json",
                problem.code
            ),
            json!({ "code": problem.code, "reason": problem.reason }),
        ));
    }
    if let Some(problem) = &inspection.wraps_issue {
        issues.push(issue(
            "vault_wraps_unreadable",
            format!(
                "密码库 wrap 文件损坏或不可读（{}）：vault 将无法解锁；不得手工改写，请从 secrets/.vault 备份恢复",
                problem.code
            ),
            json!({ "code": problem.code, "reason": problem.reason }),
        ));
    }
    if !inspection.exists {
        let residual = inspection.wraps.password
            + inspection.wraps.recovery
            + inspection.wraps.keyfile
            + inspection.wraps.agent;
        if residual > 0 {
            issues.push(issue(
                "vault_incomplete",
                "存在 wrap 残留但缺少 meta.json（视为未创建）：可重新 grain vault init（会覆盖残留 wrap）或手工清理 secrets/.vault/wraps",
                json!({
                    "wraps": {
                        "password": inspection.wraps.password,
                        "recovery": inspection.wraps.recovery,
                        "keyfile": inspection.wraps.keyfile,
                        "agent": inspection.wraps.agent,
                    }
                }),
            ));
        }
    } else {
        if inspection.wraps.password == 0 {
            issues.push(issue(
                "vault_password_wrap_missing",
                "密码库缺少 password wrap，主密码将无法解锁；请用恢复码/keyfile 解锁后重建或从备份恢复",
                json!({}),
            ));
        }
        if inspection.wraps.recovery == 0 {
            issues.push(issue(
                "vault_recovery_wrap_missing",
                "密码库缺少 recovery wrap，恢复码将不可用（主密码解锁不受影响）",
                json!({}),
            ));
        }
        if !inspection.wraps.invalid_kdf.is_empty() {
            issues.push(issue(
                "vault_wrap_invalid_kdf",
                format!(
                    "{} 个 wrap 的 KDF 参数超出安全上限（读取端拒绝派生，防内存/CPU DoS）；对应凭据不可用",
                    inspection.wraps.invalid_kdf.len()
                ),
                json!({
                    "count": inspection.wraps.invalid_kdf.len(),
                    "sample": inspection.wraps.invalid_kdf.iter().take(DETAIL_SAMPLE_MAX).cloned().collect::<Vec<_>>(),
                }),
            ));
        }
        if inspection.lock_pending {
            issues.push(issue(
                "vault_lock_pending",
                "vault-state.json 记录 lockPending=true（可能上次 lock 失败）：不会从钥匙串隐式恢复会话；运行 grain vault unlock 或重试 grain vault lock",
                json!({}),
            ));
        }
    }
    if let Some(problem) = &agent.issue {
        issues.push(issue(
            "vault_agent_dir_unresolved",
            format!(
                "agent 材料目录不可用（{}）：vault agent 操作会失败；检查环境变量/机器级状态目录",
                problem.code
            ),
            json!({ "code": problem.code, "reason": problem.reason }),
        ));
    }
    if agent.corrupt_count > 0 {
        issues.push(issue(
            "vault_agent_material_corrupt",
            format!(
                "{} 个 agent 材料文件损坏或版本不支持（该 agent 按无效处理，不影响主 vault）；可 grain vault agent revoke 后重建",
                agent.corrupt_count
            ),
            json!({ "corruptCount": agent.corrupt_count }),
        ));
    }
}

fn trash_stats(engine: &Engine) -> Result<(usize, u64)> {
    let mut offset = 0usize;
    let mut bytes = 0u64;
    let mut count = 0usize;
    let mut total = 0usize;
    for _ in 0..100 {
        let (rows, page_total) = engine.authority().list_trash(1000, offset)?;
        total = page_total;
        offset += rows.len();
        count += rows.len();
        bytes = rows
            .iter()
            .fold(bytes, |acc, row| acc.saturating_add(row.size));
        if rows.is_empty() || offset >= total {
            break;
        }
    }
    Ok((total.max(count), bytes))
}

/// Sample object hashes for `files` and `trash` rows (deterministic stride).
fn sample_object_integrity(engine: &Engine) -> Result<(usize, Vec<String>)> {
    let files = engine.authority().files()?;
    let mut trash = Vec::new();
    let mut offset = 0usize;
    for _ in 0..100 {
        let (rows, total) = engine.authority().list_trash(1000, offset)?;
        offset += rows.len();
        trash.extend(rows);
        if offset >= total {
            break;
        }
    }

    let mut checked = 0usize;
    let mut mismatches = Vec::new();
    for index in sample_indices(files.len(), OBJECT_SAMPLE_MAX / 2) {
        let record = &files[index];
        match engine.objects().get(&record.sha256) {
            Ok(_) => checked += 1,
            Err(_) => mismatches.push(format!("files:{}", record.path)),
        }
    }
    for index in sample_indices(trash.len(), OBJECT_SAMPLE_MAX / 2) {
        let record = &trash[index];
        match engine.objects().get(&record.sha256) {
            Ok(_) => checked += 1,
            Err(_) => mismatches.push(format!("trash:{}", record.path)),
        }
    }
    Ok((checked, mismatches))
}

fn sample_indices(length: usize, max: usize) -> Vec<usize> {
    if length == 0 || max == 0 {
        return Vec::new();
    }
    if length <= max {
        return (0..length).collect();
    }
    (0..max).map(|index| index * length / max).collect()
}

/// Helper kept for future callers that need the stable ACL failure code.
#[allow(dead_code)]
pub(crate) fn acl_error(message: impl Into<String>) -> GrainError {
    GrainError::io_reason("permissions_not_private", message)
}

/// Report the cached/live audit state (`§5.7`/§10.3).
///
/// Audit damage or an unreadable/write-failing audit trail never changes the
/// daemon's global `ready`/`degraded` state in this change; it is surfaced here
/// with an actionable manual-archive instruction. `doctor` is read-only.
fn check_audit(engine: &Engine, issues: &mut Vec<DoctorIssue>) {
    let status = engine.audit_status();
    let repair_hint = "归档 .grain/audit.jsonl* 中损坏段后重启 daemon（grain daemon restart）";
    if !status.healthy {
        let failure = status.failure.as_ref();
        issues.push(issue(
            "audit.damaged",
            format!(
                "审计日志不可用（fail-closed）：{}；明文读取会返回 E_IO；请{repair_hint}；doctor --deep 可查看逐行明细",
                failure
                    .map(|failure| failure.message.clone())
                    .unwrap_or_else(|| "原因未知".to_string())
            ),
            json!({
                "reason": failure.map(|failure| failure.reason.clone()),
                "damage": status.damage,
                "repair": repair_hint,
            }),
        ));
    }
    if let Some(anomaly) = &status.rotation_anomaly {
        if !issues
            .iter()
            .any(|existing| existing.code == "audit.rotation_anomaly")
        {
            issues.push(issue(
                "audit.rotation_anomaly",
                format!(
                    "审计轮转状态无法安全分类：{}；已保留全部文件，请人工归档后重启 daemon",
                    anomaly.message
                ),
                json!({
                    "presentOrdinals": anomaly.present_ordinals,
                    "reason": anomaly.reason,
                }),
            ));
        }
    }
}

/// `doctor check --deep`: report each chain hole with segment/line details and
/// never modify the audit files (`§5.7`).
///
/// Numbering holes and unverifiable chain starts are normal rotation history
/// (retention eviction/interrupted rotation) and MUST NOT become findings.
fn check_audit_deep(engine: &Engine, issues: &mut Vec<DoctorIssue>) {
    let report = match engine.audit_verify() {
        Ok(report) => report,
        Err(error) => {
            issues.push(issue(
                "audit.unreadable",
                format!(
                    "审计日志无法读取/校验：{}；请检查 .grain/audit.jsonl* 权限并运行 doctor 后重试",
                    error.message
                ),
                json!({ "reason": error.reason() }),
            ));
            return;
        }
    };
    for hole in &report.holes {
        let code = match hole.kind {
            AuditHoleKind::UnparseableLine | AuditHoleKind::UnknownVersion => "audit.corrupt_line",
            AuditHoleKind::PrevHashMismatch => "audit.chain_gap",
            AuditHoleKind::RotationAnomaly => "audit.rotation_anomaly",
            // Normal rotation history, not corruption (§5.7).
            AuditHoleKind::MissingOrdinal | AuditHoleKind::ChainStartUnverified => continue,
        };
        if issues.iter().any(|existing| existing.code == code) {
            continue;
        }
        issues.push(issue(
            code,
            format!(
                "审计段 {} 第 {} 行异常（{}）：未自动修复；请归档损坏段后重启 daemon",
                hole.segment,
                hole.line,
                hole.reason.as_deref().unwrap_or(hole.kind.as_str())
            ),
            json!({
                "segment": hole.segment,
                "line": hole.line,
                "kind": hole.kind.as_str(),
                "reason": hole.reason,
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{AuditChannel, AuditOp, AuditResult};
    use crate::authority::{intent_kind, intent_source, intent_state, FileRecord, IntentRecord};
    use crate::layout::DataDir;
    use crate::types::Domain;
    use crate::vault;
    use crate::vault::format as vault_format;
    use std::sync::{Mutex, OnceLock};
    use tempfile::tempdir;

    const NOTE_A: &str = "---\ntitle: A\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody a\n";
    const VAULT_PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";

    /// Test hooks: machine-level agent materials stay inside a process-lifetime
    /// temporary directory and keyring cache writes use the debug-only in-memory
    /// backend, so tests never touch real credentials or user machine state.
    fn install_vault_test_hooks() {
        static AGENT_DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
        let agent_dir = AGENT_DIR.get_or_init(|| tempdir().unwrap());
        std::env::set_var(vault::agent::AGENT_DIR_ENV, agent_dir.path());
        std::env::set_var(vault::keyring::KEYRING_TEST_ENV, "memory");
    }

    /// Serializes the vault doctor cases: the in-memory test keyring's probe
    /// counter is process-global, so probe-count assertions need exclusivity.
    fn vault_case_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn harness() -> (tempfile::TempDir, Engine) {
        // Hold the env-hook lock across hook installation and Engine::open so a
        // concurrent test restoring the hooks cannot make this engine resolve
        // the real machine-level agent directory.
        let env_guard = crate::vault::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        install_vault_test_hooks();
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        drop(env_guard);
        crate::recovery::repair_index(&engine).expect("build empty index generation");
        (dir, engine)
    }

    /// Same harness, but with a persisted `settings.json` so quota thresholds
    /// (which are read from the effective settings) can be injected.
    fn harness_with_settings(
        mutate: impl FnOnce(&mut crate::config::Settings),
    ) -> (tempfile::TempDir, Engine) {
        let env_guard = crate::vault::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        install_vault_test_hooks();
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let mut settings = crate::config::Settings::new();
        mutate(&mut settings);
        settings.save(&data.settings_path()).unwrap();
        let engine = Engine::open(data).unwrap();
        drop(env_guard);
        crate::recovery::repair_index(&engine).expect("build empty index generation");
        (dir, engine)
    }

    /// An Engine with a freshly initialized password vault.
    fn vault_harness() -> (tempfile::TempDir, Engine) {
        let (dir, engine) = harness();
        engine
            .vault()
            .init(VAULT_PASSWORD, None)
            .expect("init vault");
        (dir, engine)
    }

    /// Snapshot only the vault control files and `secrets/` (SQLite/authority
    /// files are held open by the engine and are irrelevant to this check).
    fn vault_tree_snapshot(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if !(relative.starts_with("secrets/") || relative == ".grain/vault-state.json") {
                    continue;
                }
                out.insert(relative, std::fs::read(&path).unwrap());
            }
        }
        out
    }

    fn register_note(engine: &Engine, relative: &str, bytes: &[u8]) -> String {
        let sha = engine.objects().put(bytes).unwrap();
        engine
            .authority()
            .upsert_file(&FileRecord {
                path: relative.to_string(),
                domain: Domain::Notes,
                sha256: sha.clone(),
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: crate::layout::now_rfc3339(),
            })
            .unwrap();
        let path = engine.data_dir().absolute(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
        sha
    }

    fn codes(report: &DoctorReport) -> Vec<&str> {
        report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect()
    }

    #[test]
    fn healthy_vault_reports_ok_and_is_read_only() {
        let (_dir, engine) = harness();
        register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        engine.run_recovery().unwrap();
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(report.ok, "unexpected issues: {:?}", report.issues);
        assert!(report.issues.is_empty());
        assert!(report.fixed.is_none());
        assert!(!report.checked_at.is_empty());
    }

    #[test]
    fn unfinished_intents_and_recent_failures_are_reported() {
        let (_dir, engine) = harness();
        let now = crate::layout::now_rfc3339();
        engine
            .authority()
            .insert_intent(&IntentRecord {
                id: "diag-1".to_string(),
                kind: intent_kind::WRITE.to_string(),
                source: intent_source::OBJECT.to_string(),
                path: "notes/grain/a.md".to_string(),
                target_path: None,
                new_sha256: Some("00".repeat(32)),
                old_sha256: None,
                written_by: "ai".to_string(),
                state: intent_state::PREPARED.to_string(),
                reason: None,
                created_at: now.clone(),
                updated_at: now,
            })
            .unwrap();
        crate::watch::log_event(
            &engine,
            "intent.failed",
            serde_json::json!({
                "kind": "write",
                "path": "notes/grain/b.md",
                "reason": "sharing_violation",
            }),
        );

        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(!report.ok);
        let codes = codes(&report);
        assert!(codes.contains(&"unfinished_intents"), "codes: {codes:?}");
        assert!(
            codes.contains(&"recent_intent_failures"),
            "codes: {codes:?}"
        );
        assert!(report.summary.contains("问题"));
    }

    #[test]
    fn deep_check_reports_corrupt_objects() {
        let (_dir, engine) = harness();
        let sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        std::fs::remove_file(engine.objects().root().join(&sha[..2]).join(&sha)).unwrap();

        let report = engine.doctor_check(true, false, false).unwrap();
        assert!(!report.ok);
        let codes = codes(&report);
        assert!(codes.contains(&"object_integrity"), "codes: {codes:?}");
        let issue = report
            .issues
            .iter()
            .find(|issue| issue.code == "object_integrity")
            .unwrap();
        // The report must never leak object bytes/content.
        assert!(!issue.message.contains("body a"));
    }

    #[cfg(unix)]
    #[test]
    fn fix_acl_repairs_loose_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, engine) = harness();
        let grain = engine.data_dir().grain_dir();
        std::fs::set_permissions(&grain, std::fs::Permissions::from_mode(0o777)).unwrap();
        let before = engine.doctor_check(false, false, false).unwrap();
        assert!(codes(&before).contains(&"acl_not_private"));

        let fixed = engine.doctor_check(false, false, true).unwrap();
        assert!(fixed.fixed.as_ref().is_some_and(|paths| !paths.is_empty()));
        assert!(!codes(&fixed).contains(&"acl_not_private"));
    }

    /// §7.1/D6: `--fix-acl` replaces an explicit broad DACL (the R1 repro) and
    /// re-verifies; the default `doctor check` stays read-only and leaves the
    /// broad DACL untouched.
    #[cfg(windows)]
    #[test]
    fn fix_acl_replaces_broad_dacl_and_verifies() {
        let (_dir, engine) = harness();
        let grain = engine.data_dir().grain_dir();
        platform::install_test_broad_dacl(&grain, false);
        assert!(platform::verify_private(&grain, true).is_err());

        // Default invocation is read-only: it reports the finding but must not
        // modify any DACL.
        let read_only = engine.doctor_check(false, false, false).unwrap();
        assert!(codes(&read_only).contains(&"acl_not_private"));
        assert!(read_only.fixed.is_none());
        assert!(
            platform::verify_private(&grain, true).is_err(),
            "default doctor check must not repair ACLs"
        );

        let repaired = engine.doctor_check(false, false, true).unwrap();
        let repaired_codes = codes(&repaired);
        assert!(
            !repaired_codes.contains(&"acl_fix_failed"),
            "codes: {repaired_codes:?}"
        );
        assert!(
            !repaired_codes.contains(&"acl_not_private"),
            "codes: {repaired_codes:?}"
        );
        let fixed = repaired
            .fixed
            .as_ref()
            .expect("--fix-acl reports repaired paths");
        assert!(
            fixed
                .iter()
                .any(|path| path == &grain.display().to_string()),
            "the repaired .grain path must be listed: {fixed:?}"
        );
        platform::verify_private(&grain, true).unwrap();
    }

    /// §7.1/D6: a repair that cannot be applied produces an `acl_fix_failed`
    /// finding (=> CLI exit 3), is not listed as fixed, and leaves the broad
    /// DACL in place — never a false success.
    #[cfg(windows)]
    #[test]
    fn fix_acl_failure_reports_finding_and_exit_3() {
        let (_dir, engine) = harness();
        let grain = engine.data_dir().grain_dir();
        platform::install_test_broad_dacl(&grain, false);
        // Test-only fault injection: the first replacement fails.
        platform::fail_next_dacl_reset();

        let report = engine.doctor_check(false, false, true).unwrap();
        // The CLI maps `!report.ok` to exit 3 (§7.6/§7.7).
        assert!(!report.ok, "a failed ACL repair must not report ok");
        let report_codes = codes(&report);
        assert!(
            report_codes.contains(&"acl_fix_failed"),
            "codes: {report_codes:?}"
        );
        let fixed = report.fixed.as_ref().expect("fixed list present");
        assert!(
            !fixed
                .iter()
                .any(|path| path == &grain.display().to_string()),
            "a failed repair must not be listed as fixed: {fixed:?}"
        );
        assert!(
            platform::verify_private(&grain, true).is_err(),
            "the failed repair must leave the broad DACL in place"
        );
    }

    #[test]
    fn doctor_repair_hints_name_executable_commands() {
        // WARNING: earlier hints told operators to run `recovery`, a command the
        // P0 CLI does not have. Every hint must name a real command (`§7.1`).
        let (_dir, engine) = harness();
        let now = crate::layout::now_rfc3339();
        engine
            .authority()
            .insert_intent(&IntentRecord {
                id: "hint-1".to_string(),
                kind: intent_kind::WRITE.to_string(),
                source: intent_source::OBJECT.to_string(),
                path: "notes/grain/hint.md".to_string(),
                target_path: None,
                new_sha256: Some("00".repeat(32)),
                old_sha256: None,
                written_by: "ai".to_string(),
                state: intent_state::PREPARED.to_string(),
                reason: None,
                created_at: now.clone(),
                updated_at: now,
            })
            .unwrap();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        crate::watch::drift::record_pending_restore(
            engine.authority(),
            "notes/grain/pending.md",
            &sha,
            None,
            "sharing_violation",
        )
        .unwrap();
        engine.mark_degraded("drift_restore_failed:notes/grain/pending.md");
        engine.set_lifecycle(crate::types::HealthState::Degraded);

        // Drive the index into a pending state so the rebuild hint is exercised.
        let mut health = engine.index().health();
        health.state = IndexHealthState::Pending;
        health.reason = Some("test_pending".to_string());
        engine.index().save_health(&health).unwrap();

        let report = engine.doctor_check(false, false, false).unwrap();
        let message = |code: &str| {
            report
                .issues
                .iter()
                .find(|issue| issue.code == code)
                .map(|issue| issue.message.as_str())
                .unwrap_or_else(|| panic!("missing issue {code}: {:?}", codes(&report)))
        };

        assert!(message("unfinished_intents").contains(REPAIR_RESTART));
        assert!(message("drift_restore_pending").contains(REPAIR_RESTART));
        assert!(message("degraded").contains(REPAIR_RESTART));
        assert!(message("degraded").contains(REPAIR_INDEX_REBUILD));
        assert!(message("index_pending").contains(REPAIR_INDEX_REBUILD));

        for issue in &report.issues {
            assert!(
                !issue.message.contains("grain recovery"),
                "hint names a non-existent command: {}",
                issue.message
            );
            assert!(
                !issue.message.contains("运行 recovery"),
                "hint names a non-existent command: {}",
                issue.message
            );
        }
    }

    // -----------------------------------------------------------------------
    // Password-vault checks (task 4.4): read-only, no keyring probe, --fix-acl.
    // -----------------------------------------------------------------------

    #[test]
    fn vault_doctor_healthy_vault_is_ok_and_read_only() {
        let _guard = vault_case_guard();
        let (dir, engine) = vault_harness();
        let before = vault_tree_snapshot(dir.path());
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(report.ok, "unexpected vault findings: {:?}", report.issues);
        assert!(report.fixed.is_none(), "read-only doctor must not repair");
        assert_eq!(
            vault_tree_snapshot(dir.path()),
            before,
            "doctor modified vault files"
        );
    }

    #[test]
    fn vault_doctor_reports_corrupt_metadata_without_overwriting() {
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        let meta = vault_format::meta_path(engine.data_dir());
        std::fs::write(&meta, b"{broken").unwrap();
        let bytes = std::fs::read(&meta).unwrap();
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(!report.ok);
        assert!(
            codes(&report).contains(&"vault_metadata_invalid"),
            "codes: {:?}",
            codes(&report)
        );
        assert_eq!(std::fs::read(&meta).unwrap(), bytes, "meta was overwritten");
    }

    #[test]
    fn vault_doctor_reports_lock_pending_and_missing_wraps() {
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        vault_format::write_vault_state(
            engine.data_dir(),
            &vault::format::VaultStateV1::new(true, crate::layout::now_rfc3339()),
        )
        .unwrap();
        let recovery = vault_format::read_wraps(engine.data_dir())
            .unwrap()
            .into_iter()
            .find(|wrap| wrap.wrap_type == vault::format::WrapType::Recovery)
            .expect("recovery wrap");
        vault_format::delete_wrap(engine.data_dir(), &recovery.id).unwrap();
        let report = engine.doctor_check(false, false, false).unwrap();
        let codes = codes(&report);
        assert!(codes.contains(&"vault_lock_pending"), "codes: {codes:?}");
        assert!(
            codes.contains(&"vault_recovery_wrap_missing"),
            "codes: {codes:?}"
        );
    }

    #[test]
    fn vault_doctor_reports_residual_wraps_without_meta() {
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        std::fs::remove_file(vault_format::meta_path(engine.data_dir())).unwrap();
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            codes(&report).contains(&"vault_incomplete"),
            "codes: {:?}",
            codes(&report)
        );
    }

    #[test]
    fn vault_doctor_reports_corrupt_agent_material_without_touching_it() {
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        engine
            .vault()
            .unlock(&vault::UnlockCredential::password(VAULT_PASSWORD))
            .unwrap();
        engine.vault().agent_create("ci").unwrap();
        let agent = engine.vault().inspect_agents();
        assert!(agent.dir_exists && agent.material_count == 1);
        let dir = std::path::PathBuf::from(agent.dir.expect("agent dir"));
        std::fs::write(dir.join("broken.json"), b"{").unwrap();
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            codes(&report).contains(&"vault_agent_material_corrupt"),
            "codes: {:?}",
            codes(&report)
        );
        // The corrupt material file itself is left untouched.
        assert_eq!(std::fs::read(dir.join("broken.json")).unwrap(), b"{");
    }

    #[test]
    fn vault_doctor_does_not_probe_the_keyring() {
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        let before = vault::keyring::test_memory_probe_calls();
        engine.doctor_check(false, false, false).unwrap();
        let after = vault::keyring::test_memory_probe_calls();
        assert_eq!(before, after, "doctor must not probe the keyring");
    }

    #[cfg(unix)]
    #[test]
    fn vault_doctor_fix_acl_repairs_vault_paths() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = vault_case_guard();
        let (_dir, engine) = vault_harness();
        let vault_dir = vault_format::vault_dir(engine.data_dir());
        let meta = vault_format::meta_path(engine.data_dir());
        std::fs::set_permissions(&vault_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o644)).unwrap();

        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            codes(&report).contains(&"acl_not_private"),
            "read-only doctor must report wide vault permissions: {:?}",
            codes(&report)
        );

        let fixed = engine.doctor_check(false, false, true).unwrap();
        assert!(
            fixed.ok,
            "unexpected issues after --fix-acl: {:?}",
            fixed.issues
        );
        let repaired = fixed.fixed.expect("fixed list");
        assert!(
            repaired.iter().any(|path| path.ends_with(".vault")),
            "vault dir not in fixed list: {repaired:?}"
        );
        assert!(
            repaired.iter().any(|path| path.ends_with("meta.json")),
            "meta.json not in fixed list: {repaired:?}"
        );
        assert!(platform::verify_private(&vault_dir, true).is_ok());
        assert!(platform::verify_private(&meta, false).is_ok());
    }

    // -----------------------------------------------------------------------
    // Audit findings (tasks 5.4): read-only, no auto-repair, numbering holes
    // and chain-start-unverified are normal rotation history.
    // -----------------------------------------------------------------------

    fn audit_data_dir() -> (tempfile::TempDir, DataDir) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        (dir, data)
    }

    fn append_audit(engine: &Engine, entry: &str) {
        engine
            .append_read_audit(AuditChannel::Cli, entry, AuditOp::Read, AuditResult::Ok)
            .unwrap();
    }

    #[test]
    fn audit_damage_is_reported_and_doctor_does_not_touch_it() {
        let (_dir, data) = audit_data_dir();
        {
            let engine = Engine::open(data.clone()).unwrap();
            append_audit(&engine, "secrets/a.md");
        }
        let mut bytes = std::fs::read(data.audit_path()).unwrap();
        bytes.extend_from_slice(b"garbage-line\n");
        std::fs::write(data.audit_path(), &bytes).unwrap();
        let before = std::fs::read(data.audit_path()).unwrap();

        let engine = Engine::open(data.clone()).unwrap();
        assert!(!engine.audit_status().healthy);
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            !report.ok,
            "fail-closed audit must make doctor report an issue"
        );
        assert!(
            codes(&report).contains(&"audit.damaged"),
            "codes: {:?}",
            codes(&report)
        );
        let deep = engine.doctor_check(true, false, false).unwrap();
        assert!(
            codes(&deep).contains(&"audit.corrupt_line"),
            "deep codes: {:?}",
            codes(&deep)
        );
        assert_eq!(
            std::fs::read(data.audit_path()).unwrap(),
            before,
            "doctor must not modify audit data"
        );
    }

    #[test]
    fn audit_numbering_hole_alone_is_not_a_finding() {
        let (_dir, data) = audit_data_dir();
        {
            let engine = Engine::open(data.clone()).unwrap();
            append_audit(&engine, "secrets/a.md");
            append_audit(&engine, "secrets/b.md");
        }
        // Simulate an interrupted rotation that left `.2` and no current: the
        // missing `.1` is a numbering hole, not corruption.
        std::fs::rename(data.audit_path(), data.grain_dir().join("audit.jsonl.2")).unwrap();

        let engine = Engine::open(data.clone()).unwrap();
        let report = engine.audit_verify().unwrap();
        assert!(
            !report.damage,
            "numbering hole must not be damage: {report:?}"
        );
        let deep = engine.doctor_check(true, false, false).unwrap();
        assert!(
            !codes(&deep).iter().any(|code| code.starts_with("audit.")),
            "numbering holes must not produce audit findings: {:?}",
            codes(&deep)
        );
    }

    #[test]
    fn audit_rotation_anomaly_is_a_deep_finding() {
        let (_dir, data) = audit_data_dir();
        {
            let engine = Engine::open(data.clone()).unwrap();
            append_audit(&engine, "secrets/a.md");
            append_audit(&engine, "secrets/b.md");
        }
        // Unclassifiable surviving set: `.2` and `.4` with two numbering holes.
        let current = std::fs::read(data.audit_path()).unwrap();
        std::fs::write(data.grain_dir().join("audit.jsonl.2"), &current).unwrap();
        std::fs::write(data.grain_dir().join("audit.jsonl.4"), &current).unwrap();

        let engine = Engine::open(data.clone()).unwrap();
        let report = engine.audit_verify().unwrap();
        assert!(
            !report.damage,
            "an unclassifiable rotation is not line damage"
        );
        let deep = engine.doctor_check(true, false, false).unwrap();
        assert!(
            codes(&deep).contains(&"audit.rotation_anomaly"),
            "deep codes: {:?}",
            codes(&deep)
        );
    }

    // -----------------------------------------------------------------------
    // p2-disk-quota: drift_over_limit / free_space_low findings
    // -----------------------------------------------------------------------

    /// Create one valid drift evidence batch (`<ts>/notes/a.md`, §5.9).
    fn write_drift_evidence(engine: &Engine, bytes: &[u8]) -> std::path::PathBuf {
        let path = engine
            .data_dir()
            .drift_dir()
            .join("20260101T000000Z")
            .join("notes")
            .join("a.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// Bytes of the user-data trees doctor must never modify.
    fn user_data_snapshot(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(current) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                out.insert(
                    relative.to_string_lossy().replace('\\', "/"),
                    std::fs::read(&path).unwrap_or_default(),
                );
            }
        }
        out
    }

    fn finding<'a>(report: &'a DoctorReport, code: &str) -> &'a DoctorIssue {
        report
            .issues
            .iter()
            .find(|issue| issue.code == code)
            .unwrap_or_else(|| panic!("缺少 finding {code}: {:?}", codes(report)))
    }

    #[test]
    fn drift_over_limit_is_reported_and_read_only() {
        let (_dir, engine) = harness_with_settings(|settings| {
            settings.set("drift.maxBytes", json!(8)).unwrap();
        });
        let evidence = write_drift_evidence(&engine, b"123456789");
        assert_eq!(std::fs::metadata(&evidence).unwrap().len(), 9);
        let evidence_before = std::fs::read(&evidence).unwrap();
        let notes_before = user_data_snapshot(&engine.data_dir().notes_dir());
        let secrets_before = user_data_snapshot(&engine.data_dir().secrets_dir());

        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(!report.ok);
        let issue = finding(&report, DOCTOR_DRIFT_OVER_LIMIT);
        let details = issue.details.as_ref().expect("details");
        assert_eq!(details["bytes"], json!(9));
        assert_eq!(details["maxBytes"], json!(8));
        assert_eq!(details["keepDays"], json!(30));
        assert!(
            issue.message.contains("grain drift purge"),
            "message must name the remediation command: {}",
            issue.message
        );

        // `--fix-acl` must not change these read-only findings or the data.
        let fixed = engine.doctor_check(false, false, true).unwrap();
        finding(&fixed, DOCTOR_DRIFT_OVER_LIMIT);
        assert_eq!(std::fs::read(&evidence).unwrap(), evidence_before);
        assert_eq!(
            user_data_snapshot(&engine.data_dir().notes_dir()),
            notes_before
        );
        assert_eq!(
            user_data_snapshot(&engine.data_dir().secrets_dir()),
            secrets_before
        );
    }

    #[test]
    fn drift_limit_zero_or_within_limit_reports_nothing() {
        // Zero limit: capacity is not enforced, usage is irrelevant.
        let (_dir, engine) = harness_with_settings(|settings| {
            settings.set("drift.maxBytes", json!(0)).unwrap();
            settings.set("storage.minFreeBytes", json!(0)).unwrap();
        });
        write_drift_evidence(&engine, b"123456789");
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            !codes(&report).contains(&DOCTOR_DRIFT_OVER_LIMIT),
            "zero drift.maxBytes must never report: {:?}",
            codes(&report)
        );

        // Positive limit but usage within it: also silent.
        let (_dir2, engine2) = harness_with_settings(|settings| {
            settings.set("drift.maxBytes", json!(1024)).unwrap();
            settings.set("storage.minFreeBytes", json!(0)).unwrap();
        });
        write_drift_evidence(&engine2, b"small");
        let report = engine2.doctor_check(false, false, false).unwrap();
        assert!(!codes(&report).contains(&DOCTOR_DRIFT_OVER_LIMIT));
    }

    #[test]
    fn free_space_low_is_reported_and_read_only() {
        const ONE_TIB: u64 = 1024 * 1024 * 1024 * 1024;
        let (_dir, engine) = harness_with_settings(|settings| {
            settings
                .set("storage.minFreeBytes", json!(ONE_TIB))
                .unwrap();
        });
        let notes_before = user_data_snapshot(&engine.data_dir().notes_dir());
        let secrets_before = user_data_snapshot(&engine.data_dir().secrets_dir());

        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(!report.ok);
        let issue = finding(&report, DOCTOR_FREE_SPACE_LOW);
        let details = issue.details.as_ref().expect("details");
        let free = details["freeBytes"].as_u64().expect("freeBytes");
        assert!(free < ONE_TIB, "temporary volume must be below 1 TiB");
        assert_eq!(details["minFreeBytes"], json!(ONE_TIB));
        assert!(issue.message.contains("storage.minFreeBytes"));

        // `--fix-acl` keeps the finding and does not modify user data.
        let fixed = engine.doctor_check(false, false, true).unwrap();
        finding(&fixed, DOCTOR_FREE_SPACE_LOW);
        assert_eq!(
            user_data_snapshot(&engine.data_dir().notes_dir()),
            notes_before
        );
        assert_eq!(
            user_data_snapshot(&engine.data_dir().secrets_dir()),
            secrets_before
        );
    }

    #[test]
    fn free_space_check_disabled_by_zero_reports_nothing() {
        let (_dir, engine) = harness_with_settings(|settings| {
            settings.set("storage.minFreeBytes", json!(0)).unwrap();
        });
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            !codes(&report).contains(&DOCTOR_FREE_SPACE_LOW),
            "minFreeBytes=0 must disable the finding: {:?}",
            codes(&report)
        );
    }

    // -------------------------------------------------------------------
    // p2-backup-restore (task 9.4): backup-restore doctor findings
    // -------------------------------------------------------------------

    /// All five stable backup-restore finding codes are reported read-only:
    /// pending curation, unterminated journal, stuck rollback (+ degraded
    /// reason), corrupt journal, and preserved `authority-corrupt-<ts>/`.
    #[test]
    fn backup_restore_sites_and_quarantine_are_reported() {
        use crate::backup::{
            advance_journal, create_restore_site, write_curation_pending, write_journal,
            CurationPending, JournalPhase, RestoreJournal, MODE_REPLACE,
        };

        let (_dir, engine) = harness();
        let data = engine.data_dir();

        // 1) Pending curation scene (legitimate two-phase state).
        let pending_id = "a".repeat(32);
        let pending_site = create_restore_site(data, &pending_id).unwrap();
        write_curation_pending(
            pending_site.path(),
            &CurationPending::new(
                &pending_id,
                "1".repeat(64),
                None,
                "2".repeat(64),
                "2026-12-08T00:00:00.000Z",
                2,
                42,
            ),
        )
        .unwrap();

        // 2) Unterminated replace journal (still `staging`).
        let staging_id = "b".repeat(32);
        let staging_site = create_restore_site(data, &staging_id).unwrap();
        write_journal(
            staging_site.path(),
            &RestoreJournal::new(&staging_id, MODE_REPLACE, Default::default()),
        )
        .unwrap();

        // 3) Rollback failed: journal stuck in `rolling-back`.
        let rollback_id = "c".repeat(32);
        let rollback_site = create_restore_site(data, &rollback_id).unwrap();
        let mut rollback_journal =
            RestoreJournal::new(&rollback_id, MODE_REPLACE, Default::default());
        for phase in [
            JournalPhase::Validated,
            JournalPhase::MovingAside,
            JournalPhase::Applying,
            JournalPhase::RollingBack,
        ] {
            advance_journal(rollback_site.path(), &mut rollback_journal, phase).unwrap();
        }
        engine.mark_degraded("backup.site_rollback_failed");

        // 4) Corrupt journal.
        let corrupt_site = data.backup_dir().join("d".repeat(32));
        std::fs::create_dir_all(&corrupt_site).unwrap();
        std::fs::write(corrupt_site.join("journal.json"), b"{not a journal").unwrap();

        // 5) Quarantined corrupt authority database (preserved evidence).
        let quarantine_name = format!("{}{}", AUTHORITY_CORRUPT_PREFIX, "20261208T000000Z");
        std::fs::create_dir_all(data.grain_dir().join(&quarantine_name)).unwrap();

        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(!report.ok);
        for code in BACKUP_RESTORE_DOCTOR_CODES {
            finding(&report, code);
        }
        let pending = finding(&report, DOCTOR_BACKUP_CURATION_PENDING);
        let details = pending.details.as_ref().expect("details");
        assert_eq!(details["fileCount"], json!(2));
        assert_eq!(details["bytes"], json!(42));
        assert!(
            pending.message.contains("--resume"),
            "pending curation must point at --resume: {}",
            pending.message
        );
        let rollback = finding(&report, DOCTOR_BACKUP_ROLLBACK_FAILED);
        assert!(
            rollback.message.contains("backup-<ts>"),
            "rollback failure must name the preserved old data: {}",
            rollback.message
        );
        // `--fix-acl` never changes these read-only findings.
        let fixed = engine.doctor_check(false, false, true).unwrap();
        for code in BACKUP_RESTORE_DOCTOR_CODES {
            finding(&fixed, code);
        }
    }

    /// S4 (verify): `backup.rollback_failed` only reflects the documented
    /// recovery-maintenance degraded reasons; arbitrary `backup.*` strings must
    /// not be guessed as failures.
    #[test]
    fn backup_rollback_failed_only_uses_documented_reasons() {
        let (_dir, engine) = harness();
        engine.mark_degraded("backup.custom_future_reason");
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(
            !codes(&report).contains(&DOCTOR_BACKUP_ROLLBACK_FAILED),
            "unknown backup.* reason must not produce rollback_failed: {:?}",
            codes(&report)
        );
        engine.mark_degraded("backup.site_rollback_failed");
        let report = engine.doctor_check(false, false, false).unwrap();
        assert!(codes(&report).contains(&DOCTOR_BACKUP_ROLLBACK_FAILED));
    }

    /// `§7.7` documents exactly the registered backup-restore doctor codes
    /// (append-only contract; a new code must be documented here too).
    #[test]
    fn backup_restore_doctor_codes_match_architecture() {
        const ARCHITECTURE: &str = include_str!("../../../docs/architecture.md");
        assert!(
            ARCHITECTURE.contains("### 7.7 输出规范"),
            "architecture.md §7.7"
        );
        let paragraph = ARCHITECTURE
            .lines()
            .find(|line| line.contains("备份恢复 finding code"))
            .unwrap_or_else(|| panic!("§7.7 必须登记备份恢复 finding code 集合"));
        let mut documented: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for span in paragraph.split('`').skip(1).step_by(2) {
            let name = span.trim();
            if name.starts_with("backup.") {
                documented.insert(name.to_string());
            }
        }
        let registered: std::collections::BTreeSet<String> = BACKUP_RESTORE_DOCTOR_CODES
            .iter()
            .map(|code| code.to_string())
            .collect();
        assert_eq!(
            documented, registered,
            "§7.7 的备份恢复 finding code 必须与 doctor.rs 常量一致（新增 code 先改文档）"
        );
    }
}
