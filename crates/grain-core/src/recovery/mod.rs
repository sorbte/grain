//! The single crash-recovery state machine (`docs/architecture.md` §6.13).
//!
//! Startup order: index generation sanity -> intents -> pending drift retries ->
//! sync window -> extension points (skipped in P0) -> index repair -> object
//! sampling. Every intent kind/state action is idempotent and hash-based.
//!
//! Recovery runs under the maintenance gate and must complete or explicitly
//! degrade before the daemon reports ready or starts watching. It never depends
//! on the watcher being active.

use std::fs;
use std::path::Path;

use serde_json::json;

use crate::authority::{
    intent_kind, intent_state, trash_reason, FileRecord, IntentRecord, TrashRecord,
};
use crate::engine::Engine;
use crate::error::{ErrorCode, GrainError, Result};
use crate::index::{BuiltWith, IndexHealth};
use crate::layout::{now_rfc3339, DataDir};
use crate::objects::sha256_hex;
use crate::platform;
use crate::types::{Domain, IndexHealthState, RecoveryReport};
use crate::{search, watch};

pub(crate) mod backup;

/// How many objects recovery samples per run (`§6.13` 校验对象: 抽查哈希).
const OBJECT_SAMPLE_MAX: usize = 64;

// ---------------------------------------------------------------------------
// Maintenance gate
// ---------------------------------------------------------------------------

/// Holds `set_maintenance(true)` for the whole recovery run and refuses a second
/// concurrent entry point (`§6.13`: Recovery SHALL NOT be triggered concurrently).
struct MaintenanceGate<'a> {
    engine: &'a Engine,
}

impl<'a> MaintenanceGate<'a> {
    fn acquire(engine: &'a Engine) -> Result<Self> {
        if engine.maintenance_active() {
            return Err(GrainError::busy(
                "维护/恢复正在进行，不会并发启动第二个恢复",
            ));
        }
        engine.set_maintenance(true);
        Ok(Self { engine })
    }
}

impl Drop for MaintenanceGate<'_> {
    fn drop(&mut self) {
        self.engine.set_maintenance(false);
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Run the full recovery sequence. The caller (daemon startup) must complete
/// recovery before reporting ready or starting the watcher.
pub fn run(engine: &Engine) -> Result<RecoveryReport> {
    let _gate = MaintenanceGate::acquire(engine)?;
    let reasons_before = engine.degraded_reasons();
    let mut reasons: Vec<String> = Vec::new();

    // 1. Index generation sanity: a missing/corrupt generation means the index
    //    must be (re)built in step 7.
    match engine.index().current_generation() {
        None => {
            reasons.push("index_generation_missing".to_string());
            engine.set_index_ready(false);
        }
        Some(_) => {
            if engine.index().health().state == IndexHealthState::Corrupt {
                reasons.push("index_corrupt".to_string());
                engine.set_index_ready(false);
            }
        }
    }

    // 2. Converge unfinished intents (created_at ascending, idempotent).
    let intents = engine.authority().intents()?;
    let mut report = RecoveryReport {
        intents_seen: intents.len(),
        ..RecoveryReport::default()
    };
    report.intents_converged = converge_intents(engine)?;
    report.intents_failed = report.intents_seen.saturating_sub(report.intents_converged);
    if report.intents_failed > 0 {
        reasons.push(format!("intents_unconverged:{}", report.intents_failed));
        engine.mark_degraded("recovery.intents_unconverged");
    }

    // 2b. Retry drift restorations that failed earlier (§6.3: retain the intent
    //     and converge on a later recovery run).
    match retry_pending_restores(engine) {
        Ok(resolved) => {
            if resolved > 0 {
                reasons.push(format!("drift_restored:{resolved}"));
            }
        }
        Err(error) => {
            reasons.push(format!(
                "drift_retry_failed:{}",
                watch::short_reason(&error)
            ));
            engine.mark_degraded("drift.restore_pending");
        }
    }

    // Ordering evidence (§6.13): pending intents are converged **before** the sync
    // window, so a pull convergence never re-registers bytes while an unfinished
    // write intent is still being rolled forward. Both markers are stable log
    // events used by the crash e2e assertion.
    engine.emit_log_line(
        &json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": "recovery.intents_done",
            "converged": report.intents_converged,
            "failed": report.intents_failed,
        })
        .to_string(),
    );

    // 3. Sync window convergence (§6.7/§6.13.1): an unfinished pull is converged
    //    per path from the workspace before the watcher starts. `preHead == HEAD`
    //    clears the window without touching any row; git unavailable keeps the
    //    window + `stuck` and degrades the daemon so writes return E_BUSY.
    match engine.sync_converge_window() {
        Ok(None) => {}
        Ok(Some(outcome)) => {
            if !outcome.index_ok {
                reasons.push("sync_window_index_pending".to_string());
            }
            if outcome.existing > 0 || outcome.removed > 0 {
                reasons.push(format!(
                    "sync_window_converged:{}",
                    outcome.existing + outcome.removed
                ));
            }
            if outcome.vault_reloaded {
                reasons.push("sync_window_vault_reloaded".to_string());
            }
            report.sync_window_converged = outcome.existing + outcome.removed;
        }
        Err(error) => {
            reasons.push(format!("sync_window_stuck:{}", watch::short_reason(&error)));
            engine.mark_degraded("sync.window_stuck");
        }
    }

    engine.emit_log_line(
        &json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": "recovery.sync_window_done",
            "converged": report.sync_window_converged,
        })
        .to_string(),
    );

    // 4. Backup restore sites (`§6.13` step 4 / `p2-backup-restore` task 3.2):
    //    clean staging/finished sites, roll back interrupted replaces and collect
    //    `rebuilding-index` sites for the step-7 forward roll. All actions are
    //    idempotent and never report an unfinished import as successful.
    let mut backup_forward: Vec<std::path::PathBuf> = Vec::new();
    let mut backup_converged = 0usize;
    match backup::converge_sites(engine) {
        Ok(outcome) => {
            report.backup_sites_seen = outcome.seen;
            report.backup_sites_kept = outcome.kept;
            backup_converged += outcome.converged;
            backup_forward = outcome.forward;
            reasons.extend(outcome.reasons);
        }
        Err(error) => {
            reasons.push(format!(
                "backup_sites_failed:{}",
                watch::short_reason(&error)
            ));
            engine.mark_degraded("backup.recovery_failed");
        }
    }

    // 5-6. Share outbound / merge (P3) sites: explicitly skipped, never reported
    //      as fabricated success.
    reasons.extend(p2_site_notes(engine.data_dir()));

    // 7. Roll-forward backup replace sites detected in step 4, then repair
    //    pending index rows or build the generation. A `rebuilding-index` journal
    //    is only completed after the index was rebuilt from the restored files
    //    (`§6.13` step 4: "第 7 步按恢复后的文件重建索引后标记 completed 并清理现场").
    if !backup_forward.is_empty() {
        let (completed, forward_reasons) = backup::complete_forward_sites(engine, &backup_forward);
        backup_converged += completed;
        reasons.extend(forward_reasons);
    }
    report.backup_sites_converged = backup_converged;
    let mut index_repair_failed = false;
    match repair_index(engine) {
        Ok(repaired) => report.index_repaired = repaired,
        Err(error) => {
            index_repair_failed = true;
            reasons.push(format!(
                "index_repair_failed:{}",
                watch::short_reason(&error)
            ));
            engine.mark_degraded("index.repair_failed");
        }
    }
    let health = engine.index().health();
    let index_ready = !index_repair_failed && health.state.is_ready();
    engine.set_index_ready(index_ready);
    if !index_ready {
        reasons.push(format!("index_state:{}", health.state.as_str()));
        if let Some(detail) = health.reason.as_deref() {
            if !detail.is_empty() {
                reasons.push(format!("index_reason:{detail}"));
            }
        }
    }

    // 8. Sample authoritative/object hashes; mismatches mark the daemon
    //    degraded and are never treated as healthy.
    match sample_objects(engine) {
        Ok(checked) => report.objects_checked = checked,
        Err(error) => {
            reasons.push(format!(
                "object_sample_failed:{}",
                watch::short_reason(&error)
            ));
            engine.mark_degraded("object.sample_failed");
        }
    }

    // A recovery pass that repaired the drift failure is an explicit repair:
    // drop the drift-only degraded state it just resolved (the daemon can be
    // ready again without a restart). Only when no pending record remains — a
    // still-failing site must keep the actionable degraded state.
    if engine.has_no_pending_drift_restores() {
        engine.heal_drift_health_if_clean();
    }

    report.degraded = engine.is_degraded();
    for reason in engine.degraded_reasons() {
        if !reasons_before.contains(&reason) && !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    report.reasons = reasons;

    watch::log_event(
        engine,
        "recovery.completed",
        json!({
            "intentsSeen": report.intents_seen,
            "intentsConverged": report.intents_converged,
            "intentsFailed": report.intents_failed,
            "indexRepaired": report.index_repaired,
            "objectsChecked": report.objects_checked,
            "degraded": report.degraded,
        }),
    );
    Ok(report)
}

/// Converge all unfinished intents, `created_at` ascending. Returns how many
/// intents were fully converged (and therefore cleared).
pub fn converge_intents(engine: &Engine) -> Result<usize> {
    let mut intents = engine.authority().intents()?;
    intents.sort_by(|left, right| left.created_at.cmp(&right.created_at));
    let mut converged = 0usize;
    for intent in intents {
        match converge_one(engine, &intent) {
            Ok(()) => converged += 1,
            Err(error) => {
                // Keep the site for a later run/doctor instead of pretending it
                // succeeded (`§6.13` failure handling).
                watch::log_event(
                    engine,
                    "intent.failed",
                    json!({
                        "id": intent.id,
                        "kind": intent.kind,
                        "path": intent.path,
                        "reason": watch::short_reason(&error),
                    }),
                );
                engine.mark_degraded(format!("intent_unconverged:{}:{}", intent.kind, intent.id));
            }
        }
    }
    Ok(converged)
}

/// Repair pending index / `notes_scan` rows from authoritative records, or build
/// a fresh generation when the current one is missing/corrupt.
pub fn repair_index(engine: &Engine) -> Result<usize> {
    let generation = engine.index().current_generation();
    let health = engine.index().health();
    if generation.is_none() || health.state == IndexHealthState::Corrupt {
        let files = engine.authority().files()?;
        return build_generation(engine, &files);
    }

    let built_with = BuiltWith::from_settings(engine.settings());
    let settings_changed = health.built_with != built_with;
    let pending: std::collections::HashSet<String> = health.pending.iter().cloned().collect();

    let mut repaired = 0usize;
    let mut docs = Vec::new();
    let mut stale_docs = Vec::new();

    // Fast path (design D3 startup candidate): with no pending rows the index is
    // consistent iff the note paths in the authority and the scan sidecar match
    // exactly. Reading only the paths avoids materializing the sidecar's
    // `norm_text` (tens of MiB for 50k notes) and the full `FileRecord` rows on
    // every warm start, which the completeness check never uses.
    let mut index_consistent = false;
    if pending.is_empty() {
        let note_paths = engine.authority().note_paths()?;
        let scan_paths = engine.index().scan_paths()?;
        // Both queries are `ORDER BY path` with SQLite's default BINARY
        // collation, so an exact vector comparison is a set comparison here.
        index_consistent = note_paths.len() == scan_paths.len() && note_paths == scan_paths;
    }

    if !index_consistent {
        let files = engine.authority().files()?;
        let scan_rows = engine.index().scan_rows()?;
        let scan_paths: std::collections::HashSet<String> =
            scan_rows.iter().map(|(path, _)| path.clone()).collect();
        let file_paths: std::collections::HashSet<String> =
            files.iter().map(|record| record.path.clone()).collect();

        for record in &files {
            // P0 only indexes notes; secrets stay out of the search index (§5.6).
            if record.domain != Domain::Notes {
                continue;
            }
            let needs_doc = !scan_paths.contains(&record.path) || pending.contains(&record.path);
            if !needs_doc {
                continue;
            }
            let bytes = engine.objects().get(&record.sha256)?;
            docs.push(search::index_doc_for(
                &record.path,
                &bytes,
                engine.settings(),
            )?);
            repaired += 1;
        }

        for (path, _) in &scan_rows {
            if !file_paths.contains(path) {
                stale_docs.push(path.clone());
                repaired += 1;
            }
        }

        if !docs.is_empty() || !stale_docs.is_empty() {
            for doc in &docs {
                engine.index().upsert_document(doc)?;
            }
            for path in &stale_docs {
                engine.index().delete_document(path)?;
            }
            engine.index().commit_and_reload()?;
        }
    }

    let mut health = engine.index().health();
    health.pending.clear();
    health.pending_count = 0;
    if settings_changed {
        // §5.6.1: changing tokenizer settings requires an explicit rebuild. The
        // index stays usable with `indexStale` semantics, so this is a pending
        // index (not a degraded daemon): doctor/status surface the rebuild hint.
        health.state = IndexHealthState::Pending;
        health.reason = Some("builtWithChanged".to_string());
    } else if health.state == IndexHealthState::Pending {
        health.state = IndexHealthState::Ok;
        health.reason = None;
    }
    health.built_with = built_with;
    health.doc_count = engine.index().doc_count();
    health.segments = engine.index().segments();
    health.updated_at = now_rfc3339();
    engine.index().save_health(&health)?;
    Ok(repaired)
}

/// Sample authoritative/object hashes and degrade health on mismatch.
pub fn sample_objects(engine: &Engine) -> Result<usize> {
    // Only the sampled rows are loaded (design D3): the old implementation read
    // every `FileRecord` row just to pick OBJECT_SAMPLE_MAX/2 of them, which is
    // measurable warm-start work for a 50k corpus.
    let file_count = engine.authority().file_count()?;
    let file_offsets = sample_indices(file_count, OBJECT_SAMPLE_MAX / 2);
    let file_samples = engine.authority().file_samples(&file_offsets)?;
    let mut trash_rows = Vec::new();
    if let Ok(count) = engine.authority().trash_count() {
        let mut offset = 0usize;
        while offset < count {
            let (rows, total) = engine.authority().list_trash(100, offset)?;
            offset += rows.len();
            trash_rows.extend(rows);
            if offset >= total || offset >= count {
                break;
            }
        }
    }

    let mut checked = 0usize;
    let mut mismatches = 0usize;
    for sample in file_samples.iter().flatten() {
        let (path, sha256) = sample;
        match engine.objects().get(sha256) {
            Ok(_) => checked += 1,
            Err(_) => {
                mismatches += 1;
                engine.mark_degraded(format!("object_integrity:{path}"));
            }
        }
    }
    for index in sample_indices(trash_rows.len(), OBJECT_SAMPLE_MAX / 2) {
        let record = &trash_rows[index];
        match engine.objects().get(&record.sha256) {
            Ok(_) => checked += 1,
            Err(_) => {
                mismatches += 1;
                engine.mark_degraded(format!("object_integrity:trash:{}", record.id));
            }
        }
    }
    if mismatches > 0 {
        watch::log_event(
            engine,
            "recovery.object_mismatch",
            json!({ "count": mismatches, "sampleMax": OBJECT_SAMPLE_MAX }),
        );
    }
    Ok(checked)
}

// ---------------------------------------------------------------------------
// Intent convergence (§6.13 kind × state table)
// ---------------------------------------------------------------------------

fn converge_one(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    // Any kind in `failed` state is logged (kind/path/reason, never content) and
    // then cleared (`§6.13` 任意 kind × failed).
    if intent.state == intent_state::FAILED {
        return log_failed_and_clear(engine, intent, "recorded_failure");
    }
    match intent.kind.as_str() {
        intent_kind::WRITE => converge_write(engine, intent),
        intent_kind::DELETE => converge_delete(engine, intent),
        intent_kind::RENAME => converge_rename(engine, intent),
        intent_kind::RESTORE => converge_restore(engine, intent),
        intent_kind::ACCEPT_EXTERNAL => converge_accept_external(engine, intent),
        other => Err(GrainError::invalid(format!("未知 intent kind: {other}"))
            .with_reason("unknown_intent_kind")),
    }
}

fn converge_write(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    let path = absolute_path(engine, &intent.path);
    let new_sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("write intent 缺少 new_sha256"))?;
    match intent.state.as_str() {
        intent_state::PREPARED | intent_state::FILE_WRITTEN => {
            match read_file_if_exists(&path)? {
                None => {
                    if intent.state == intent_state::PREPARED {
                        // No side effects were observed: clearing is safe.
                        engine.authority().delete_intent(&intent.id)?;
                        Ok(())
                    } else {
                        rollback_file(engine, intent, &path)?;
                        log_failed_and_clear(engine, intent, "file_missing_after_write")?;
                        Ok(())
                    }
                }
                Some(bytes) => {
                    if sha256_hex(&bytes) == new_sha {
                        forward_write(engine, intent, &bytes)
                    } else if intent.state == intent_state::PREPARED {
                        // The file never matched the recorded new bytes: no
                        // side effect happened, so the intent can be dropped.
                        engine.authority().delete_intent(&intent.id)?;
                        Ok(())
                    } else {
                        rollback_file(engine, intent, &path)?;
                        log_failed_and_clear(engine, intent, "hash_mismatch_rollback")?;
                        Ok(())
                    }
                }
            }
        }
        intent_state::AUTHORITY_COMMITTED => {
            repair_index_path(engine, &intent.path)?;
            engine.authority().delete_intent(&intent.id)?;
            Ok(())
        }
        intent_state::FAILED => log_failed_and_clear(engine, intent, "recorded_failure"),
        other => Err(unknown_state(other)),
    }
}

fn forward_write(engine: &Engine, intent: &IntentRecord, bytes: &[u8]) -> Result<()> {
    let new_sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("write intent 缺少 new_sha256"))?;
    let stored = engine.objects().put(bytes)?;
    if stored != new_sha {
        return Err(GrainError::io_reason(
            "hash_mismatch",
            "前滚对象哈希与 intent.new_sha256 不一致",
        ));
    }
    let record = FileRecord {
        path: intent.path.clone(),
        domain: domain_of(&intent.path),
        sha256: new_sha,
        size: bytes.len() as u64,
        written_by: intent.written_by.clone(),
        written_at: now_rfc3339(),
    };
    engine.authority().commit_write(
        &[record],
        &[],
        &intent.id,
        intent_state::AUTHORITY_COMMITTED,
    )?;
    // §6.13: 前滚到 authority_committed 的行 MUST 在同一轮补索引。
    match repair_index_path(engine, &intent.path) {
        Ok(()) => {
            engine.authority().delete_intent(&intent.id)?;
            Ok(())
        }
        Err(error) => {
            engine.mark_degraded(format!("index_pending:{}", intent.path));
            Err(error)
        }
    }
}

fn converge_delete(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    let path = absolute_path(engine, &intent.path);
    match engine.authority().file(&intent.path)? {
        Some(record) => {
            // The authoritative row still exists: finish the delete idempotently.
            if let Some(bytes) = read_file_if_exists(&path)? {
                if sha256_hex(&bytes) != record.sha256 {
                    // External bytes appeared between delete steps: keep them as
                    // evidence before the delete completes.
                    if let Ok(batch) = watch::drift::new_batch(engine.data_dir()) {
                        let _ = watch::drift::store_evidence(&batch, &intent.path, &bytes);
                        watch::log_event(
                            engine,
                            "drift.evidence",
                            json!({ "path": intent.path, "ts": batch.ts, "reason": "delete_interrupted" }),
                        );
                    }
                }
                platform::remove_file_retry(&path)?;
            }
            let trash = TrashRecord {
                id: format!("trash-{}", intent.id),
                path: record.path.clone(),
                domain: record.domain,
                sha256: record.sha256.clone(),
                size: record.size,
                deleted_at: now_rfc3339(),
                written_by: Some(intent.written_by.clone()),
                reason: Some(trash_reason::USER_DELETE.to_string()),
            };
            engine
                .authority()
                .trash_and_remove_file(&trash, &intent.id)?;
            match repair_index_delete(engine, &intent.path) {
                Ok(()) => {
                    engine.authority().delete_intent(&intent.id)?;
                    Ok(())
                }
                Err(error) => {
                    engine.mark_degraded(format!("index_pending:{}", intent.path));
                    Err(error)
                }
            }
        }
        None => {
            // The `files` row is already gone (trash-first two-step order): only
            // the index/scan cleanup can still be pending.
            match repair_index_delete(engine, &intent.path) {
                Ok(()) => {
                    engine.authority().delete_intent(&intent.id)?;
                    Ok(())
                }
                Err(error) => {
                    engine.mark_degraded(format!("index_pending:{}", intent.path));
                    Err(error)
                }
            }
        }
    }
}

fn converge_rename(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    let target_path = intent
        .target_path
        .clone()
        .ok_or_else(|| GrainError::invalid("rename intent 缺少 target_path"))?;
    let new_sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("rename intent 缺少 new_sha256"))?;
    let target_abs = absolute_path(engine, &target_path);
    match intent.state.as_str() {
        intent_state::PREPARED | intent_state::FILE_WRITTEN => {
            match read_file_if_exists(&target_abs)? {
                None => {
                    // No new file: erase nothing; the old path stays authoritative.
                    engine.authority().delete_intent(&intent.id)?;
                    Ok(())
                }
                Some(bytes) => {
                    if sha256_hex(&bytes) == new_sha {
                        forward_rename(engine, intent, &target_path, &bytes)
                    } else {
                        // Do not infer external content for a rename. The site is
                        // abandoned (not repaired), so it must be visible as
                        // degraded instead of reporting a clean recovery.
                        engine.mark_degraded(format!(
                            "recovery.intent_abandoned:rename:{}",
                            intent.path
                        ));
                        log_failed_and_clear(engine, intent, "target_hash_mismatch")?;
                        Ok(())
                    }
                }
            }
        }
        intent_state::AUTHORITY_COMMITTED => {
            repair_index_rename(engine, &intent.path, &target_path, &new_sha)?;
            let old_abs = absolute_path(engine, &intent.path);
            if old_abs.exists() {
                platform::remove_file_retry(&old_abs)?;
            }
            engine.authority().delete_intent(&intent.id)?;
            Ok(())
        }
        intent_state::FAILED => log_failed_and_clear(engine, intent, "recorded_failure"),
        other => Err(unknown_state(other)),
    }
}

fn forward_rename(
    engine: &Engine,
    intent: &IntentRecord,
    target_path: &str,
    bytes: &[u8],
) -> Result<()> {
    let new_sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("rename intent 缺少 new_sha256"))?;
    let stored = engine.objects().put(bytes)?;
    if stored != new_sha {
        return Err(GrainError::io_reason(
            "hash_mismatch",
            "改名对象哈希与 intent.new_sha256 不一致",
        ));
    }
    let old = engine.authority().file(&intent.path)?;
    let domain = old
        .as_ref()
        .map(|record| record.domain)
        .unwrap_or(Domain::Notes);
    let record = FileRecord {
        path: target_path.to_string(),
        domain,
        sha256: new_sha.clone(),
        size: bytes.len() as u64,
        written_by: intent.written_by.clone(),
        written_at: now_rfc3339(),
    };
    engine.authority().commit_write(
        &[record],
        std::slice::from_ref(&intent.path),
        &intent.id,
        intent_state::AUTHORITY_COMMITTED,
    )?;
    let old_abs = absolute_path(engine, &intent.path);
    if old_abs.exists() {
        platform::remove_file_retry(&old_abs)?;
    }
    match repair_index_rename(engine, &intent.path, target_path, &new_sha) {
        Ok(()) => {
            engine.authority().delete_intent(&intent.id)?;
            Ok(())
        }
        Err(error) => {
            engine.mark_degraded(format!("index_pending:{target_path}"));
            Err(error)
        }
    }
}

fn converge_restore(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    let path = absolute_path(engine, &intent.path);
    let sha = intent
        .new_sha256
        .clone()
        .or_else(|| intent.old_sha256.clone())
        .ok_or_else(|| GrainError::invalid("restore intent 缺少对象哈希"))?;
    match intent.state.as_str() {
        intent_state::PREPARED => {
            let bytes = engine.objects().get(&sha)?;
            match read_file_if_exists(&path)? {
                None => {
                    platform::atomic_write(&path, &bytes)?;
                    engine.authority().update_intent_state(
                        &intent.id,
                        intent_state::FILE_WRITTEN,
                        None,
                    )?;
                    complete_restore(engine, intent, &sha, &bytes)
                }
                Some(existing) if sha256_hex(&existing) == sha => {
                    complete_restore(engine, intent, &sha, &bytes)
                }
                Some(_) => {
                    // A different file now occupies the target: never overwrite.
                    // The site is abandoned (not repaired), so it must be visible
                    // as degraded instead of reporting a clean recovery.
                    engine.mark_degraded(format!(
                        "recovery.intent_abandoned:restore:{}",
                        intent.path
                    ));
                    log_failed_and_clear(engine, intent, "restore_target_conflict")?;
                    Ok(())
                }
            }
        }
        intent_state::FILE_WRITTEN | intent_state::AUTHORITY_COMMITTED => {
            let bytes = engine.objects().get(&sha)?;
            ensure_target_bytes(engine, &path, &sha, &bytes)?;
            complete_restore(engine, intent, &sha, &bytes)
        }
        intent_state::FAILED => log_failed_and_clear(engine, intent, "recorded_failure"),
        other => Err(unknown_state(other)),
    }
}

fn complete_restore(engine: &Engine, intent: &IntentRecord, sha: &str, bytes: &[u8]) -> Result<()> {
    let trash = find_trash(engine, &intent.path, sha)?;
    let domain = trash
        .as_ref()
        .map(|record| record.domain)
        .unwrap_or_else(|| domain_of(&intent.path));
    let record = FileRecord {
        path: intent.path.clone(),
        domain,
        sha256: sha.to_string(),
        size: bytes.len() as u64,
        // `§5.4` write-point mapping: trash restore always records `restore`.
        written_by: "restore".to_string(),
        written_at: now_rfc3339(),
    };
    engine.authority().commit_write(
        &[record],
        &[],
        &intent.id,
        intent_state::AUTHORITY_COMMITTED,
    )?;
    if domain == Domain::Notes {
        if let Err(error) = repair_index_path(engine, &intent.path) {
            engine.mark_degraded(format!("index_pending:{}", intent.path));
            return Err(error);
        }
    }
    if let Some(trash) = trash {
        engine.authority().delete_trash(&trash.id)?;
    }
    engine.authority().delete_intent(&intent.id)?;
    Ok(())
}

fn converge_accept_external(engine: &Engine, intent: &IntentRecord) -> Result<()> {
    let path = absolute_path(engine, &intent.path);
    let sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("accept-external intent 缺少 new_sha256"))?;
    match intent.state.as_str() {
        intent_state::PREPARED => match read_file_if_exists(&path)? {
            Some(bytes) if sha256_hex(&bytes) == sha => {
                forward_accept_external(engine, intent, &bytes)
            }
            // The external bytes are already gone: do not infer anything.
            _ => {
                engine.authority().delete_intent(&intent.id)?;
                Ok(())
            }
        },
        intent_state::FILE_WRITTEN | intent_state::AUTHORITY_COMMITTED => {
            let bytes = match engine.objects().get(&sha) {
                Ok(bytes) => bytes,
                Err(_) => {
                    // Object write may not have happened before the crash; the
                    // target file is the only remaining copy of the external bytes.
                    match read_file_if_exists(&path)? {
                        Some(bytes) if sha256_hex(&bytes) == sha => {
                            let stored = engine.objects().put(&bytes)?;
                            if stored != sha {
                                return Err(GrainError::io_reason(
                                    "hash_mismatch",
                                    "accept-external 对象哈希不一致",
                                ));
                            }
                            bytes
                        }
                        _ => {
                            return Err(GrainError::io_reason(
                                "object_integrity",
                                "accept-external 对象与目标文件均不可用",
                            )
                            .with_reason("object_integrity"))
                        }
                    }
                }
            };
            ensure_target_bytes(engine, &path, &sha, &bytes)?;
            forward_accept_external(engine, intent, &bytes)
        }
        intent_state::FAILED => log_failed_and_clear(engine, intent, "recorded_failure"),
        other => Err(unknown_state(other)),
    }
}

fn forward_accept_external(engine: &Engine, intent: &IntentRecord, bytes: &[u8]) -> Result<()> {
    let sha = intent
        .new_sha256
        .clone()
        .ok_or_else(|| GrainError::invalid("accept-external intent 缺少 new_sha256"))?;
    let stored = engine.objects().put(bytes)?;
    if stored != sha {
        return Err(GrainError::io_reason(
            "hash_mismatch",
            "accept-external 对象哈希与 intent.new_sha256 不一致",
        ));
    }
    let domain = domain_of(&intent.path);
    let record = FileRecord {
        path: intent.path.clone(),
        domain,
        sha256: sha,
        size: bytes.len() as u64,
        // `§5.4` write-point mapping: accepting external bytes always records
        // `accept-external` regardless of how the intent was originally queued.
        written_by: "accept-external".to_string(),
        written_at: now_rfc3339(),
    };
    engine.authority().commit_write(
        &[record],
        &[],
        &intent.id,
        intent_state::AUTHORITY_COMMITTED,
    )?;
    if domain == Domain::Notes {
        if let Err(error) = repair_index_path(engine, &intent.path) {
            engine.mark_degraded(format!("index_pending:{}", intent.path));
            return Err(error);
        }
    }
    engine.authority().delete_intent(&intent.id)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Intent helpers
// ---------------------------------------------------------------------------

fn rollback_file(engine: &Engine, intent: &IntentRecord, path: &Path) -> Result<()> {
    match intent.old_sha256.as_deref() {
        Some(old_sha) => {
            if !engine.objects().has(old_sha) {
                return Err(GrainError::io_reason(
                    "object_integrity",
                    format!("回滚对象缺失: {old_sha}"),
                )
                .with_reason("object_integrity"));
            }
            let bytes = engine.objects().get(old_sha)?;
            platform::atomic_write(path, &bytes)
        }
        None => platform::remove_file_retry(path),
    }
}

fn log_failed_and_clear(
    engine: &Engine,
    intent: &IntentRecord,
    fallback_reason: &str,
) -> Result<()> {
    let reason = intent
        .reason
        .clone()
        .unwrap_or_else(|| fallback_reason.to_string());
    watch::log_event(
        engine,
        "intent.failed",
        json!({
            "id": intent.id,
            "kind": intent.kind,
            "path": intent.path,
            "reason": reason,
        }),
    );
    engine.authority().delete_intent(&intent.id)?;
    Ok(())
}

fn ensure_target_bytes(
    engine: &Engine,
    path: &Path,
    expected_sha: &str,
    bytes: &[u8],
) -> Result<()> {
    match read_file_if_exists(path)? {
        Some(current) if sha256_hex(&current) == expected_sha => Ok(()),
        Some(current) => {
            // Preserve whatever appeared before writing the intended bytes.
            if let Ok(batch) = watch::drift::new_batch(engine.data_dir()) {
                let relative = relative_of(engine, path);
                if let Some(relative) = relative {
                    let _ = watch::drift::store_evidence(&batch, &relative, &current);
                }
            }
            platform::atomic_write(path, bytes)
        }
        None => platform::atomic_write(path, bytes),
    }
}

fn find_trash(engine: &Engine, path: &str, sha: &str) -> Result<Option<TrashRecord>> {
    engine.authority().find_trash_by_path_sha(path, sha)
}

// ---------------------------------------------------------------------------
// Index repair helpers (补索引 = Tantivy doc + notes_scan + commit)
// ---------------------------------------------------------------------------

/// Bounded retry for idempotent index repairs.
///
/// Windows scanners (Defender/indexer) may hold freshly written Tantivy files for
/// a few milliseconds, which surfaces as `E_IO`/`reason=index`
/// (`ERROR_ACCESS_DENIED`, os error 5). Retrying the idempotent repair keeps a
/// transient lock from leaving an intent unconverged + the daemon degraded; a
/// permanent failure still propagates (site kept, health degraded).
fn with_index_retry<T>(mut operation: impl FnMut() -> Result<T>) -> Result<T> {
    let mut delay = std::time::Duration::from_millis(25);
    for attempt in 0..3 {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if attempt < 2 && is_transient_index_error(&error) => {
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("with_index_retry always returns inside the loop")
}

fn is_transient_index_error(error: &GrainError) -> bool {
    error.code == ErrorCode::Io && matches!(error.reason(), Some("index") | Some("io"))
}

fn repair_index_path(engine: &Engine, relative: &str) -> Result<()> {
    // Secrets are authoritative files that never enter Tantivy or `notes_scan`
    // (`§5.6`/design D2): their intent convergence does no index work at all.
    if domain_of(relative) == Domain::Secrets {
        return Ok(());
    }
    with_index_retry(|| repair_index_path_once(engine, relative))
}

fn repair_index_path_once(engine: &Engine, relative: &str) -> Result<()> {
    match engine.authority().file(relative)? {
        None => repair_index_delete_once(engine, relative),
        Some(record) => {
            if record.domain != Domain::Notes {
                return Ok(());
            }
            let bytes = engine.objects().get(&record.sha256)?;
            let doc = search::index_doc_for(relative, &bytes, engine.settings())?;
            engine.index().upsert_document(&doc)?;
            engine.index().commit_and_reload()
        }
    }
}

fn repair_index_delete(engine: &Engine, relative: &str) -> Result<()> {
    // No index doc/scan row can exist for a secrets path (`§5.6`).
    if domain_of(relative) == Domain::Secrets {
        return Ok(());
    }
    with_index_retry(|| repair_index_delete_once(engine, relative))
}

fn repair_index_delete_once(engine: &Engine, relative: &str) -> Result<()> {
    engine.index().delete_document(relative)?;
    engine.index().commit_and_reload()
}

fn repair_index_rename(
    engine: &Engine,
    old_path: &str,
    new_path: &str,
    new_sha: &str,
) -> Result<()> {
    // A secrets rename never reaches the engine in P1; if a future path change
    // does, it re-encrypts and still stays out of the index (`§5.3`/§5.6).
    if domain_of(old_path) == Domain::Secrets && domain_of(new_path) == Domain::Secrets {
        return Ok(());
    }
    with_index_retry(|| repair_index_rename_once(engine, old_path, new_path, new_sha))
}

fn repair_index_rename_once(
    engine: &Engine,
    old_path: &str,
    new_path: &str,
    new_sha: &str,
) -> Result<()> {
    engine.index().delete_document(old_path)?;
    let record = engine.authority().file(new_path)?;
    let target_sha = record
        .map(|record| record.sha256)
        .unwrap_or_else(|| new_sha.to_string());
    let bytes = engine.objects().get(&target_sha)?;
    let doc = search::index_doc_for(new_path, &bytes, engine.settings())?;
    engine.index().upsert_document(&doc)?;
    engine.index().commit_and_reload()
}

// ---------------------------------------------------------------------------
// Index generation build
// ---------------------------------------------------------------------------

fn build_generation(engine: &Engine, files: &[FileRecord]) -> Result<usize> {
    let built_with = BuiltWith::from_settings(engine.settings());
    let settings = engine.settings();
    let note_count = files
        .iter()
        .filter(|record| record.domain == Domain::Notes)
        .count();
    let generation = next_generation(engine);
    // `§6.5`/`§9.2`: feed one `IndexDoc` at a time instead of holding the whole
    // corpus in a `Vec`; `build_generation_streaming` discards the partial
    // generation on error and verifies `doc_count` against the scan sidecar.
    let docs = files
        .iter()
        .filter(|record| record.domain == Domain::Notes)
        .map(|record| {
            let bytes = engine.objects().get(&record.sha256)?;
            search::index_doc_for(&record.path, &bytes, settings)
        });
    let info = engine
        .index()
        .build_generation_streaming(generation, built_with, settings, docs)?;
    // `§6.5` step 5: a generation with a document count that disagrees with the
    // authoritative note rows must never be activated.
    if info.doc_count != note_count {
        engine.index().discard_generation(generation);
        engine
            .index()
            .mark_health(IndexHealthState::Degraded, Some("recovery_rebuild_failed"))?;
        return Err(GrainError::io_reason(
            "index_rebuild_verify",
            format!(
                "恢复建索引校验失败：权威 notes 行 {note_count}，新代际文档 {}",
                info.doc_count
            ),
        ));
    }
    let mut health = IndexHealth::empty(built_with);
    health.state = IndexHealthState::Ok;
    health.doc_count = info.doc_count;
    health.segments = info.segments;
    health.last_rebuild_at = Some(now_rfc3339());
    health.last_rebuild_result = Some("recovery".to_string());
    health.updated_at = now_rfc3339();
    engine.index().activate_generation(&info, &health)?;
    Ok(note_count)
}

fn next_generation(engine: &Engine) -> u64 {
    let mut max_generation = 0u64;
    if let Ok(entries) = fs::read_dir(engine.data_dir().index_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Ok(generation) = name.parse::<u64>() {
                max_generation = max_generation.max(generation);
            }
        }
    }
    if let Ok(text) = fs::read_to_string(engine.data_dir().index_current_path()) {
        if let Ok(current) = text.trim().parse::<u64>() {
            max_generation = max_generation.max(current);
        }
    }
    max_generation.saturating_add(1)
}

// ---------------------------------------------------------------------------
// Pending drift restore retry
// ---------------------------------------------------------------------------

fn retry_pending_restores(engine: &Engine) -> Result<usize> {
    let pending = watch::drift::pending_restores(engine.authority())?;
    if pending.is_empty() {
        return Ok(0);
    }
    let mut remaining = Vec::new();
    let mut resolved = 0usize;
    for item in pending {
        let path = engine.data_dir().absolute(&item.path);
        match read_file_if_exists(&path)? {
            Some(bytes) if sha256_hex(&bytes) == item.sha256 => {
                resolved += 1;
                continue;
            }
            _ => {}
        }
        match engine.objects().get(&item.sha256) {
            Ok(authoritative) => {
                if let Some(current) = read_file_if_exists(&path)? {
                    if sha256_hex(&current) != item.sha256 {
                        // The external bytes changed again since the first
                        // failure: evidence them before overwriting. If that
                        // evidence write fails we must NOT overwrite — otherwise
                        // the newest external version would be silently lost.
                        let evidence =
                            watch::drift::new_batch(engine.data_dir()).and_then(|batch| {
                                watch::drift::store_evidence(&batch, &item.path, &current)
                            });
                        if let Err(error) = evidence {
                            watch::log_event(
                                engine,
                                "drift.restore_failed",
                                json!({
                                    "path": item.path,
                                    "reason": format!(
                                        "evidence_failed:{}",
                                        watch::short_reason(&error)
                                    ),
                                }),
                            );
                            engine.mark_degraded("drift.restore_pending");
                            remaining.push(item);
                            continue;
                        }
                    }
                }
                match platform::atomic_write(&path, &authoritative) {
                    Ok(()) => {
                        resolved += 1;
                        watch::log_event(
                            engine,
                            "drift.retried",
                            json!({ "path": item.path, "ts": item.updated_at }),
                        );
                    }
                    Err(error) => {
                        watch::log_event(
                            engine,
                            "drift.restore_failed",
                            json!({ "path": item.path, "reason": watch::short_reason(&error) }),
                        );
                        remaining.push(item);
                    }
                }
            }
            Err(error) => {
                engine.mark_degraded(format!("object_integrity:{}", item.path));
                watch::log_event(
                    engine,
                    "drift.restore_failed",
                    json!({ "path": item.path, "reason": watch::short_reason(&error) }),
                );
                remaining.push(item);
            }
        }
    }
    if !remaining.is_empty() {
        engine.mark_degraded("drift.restore_pending");
    }
    watch::drift::save_pending_restores(engine.authority(), &remaining)?;
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Skip notes for P3-absent sites
// ---------------------------------------------------------------------------

/// Share/merge (P3) sites are still extension points of this change; backup
/// restore sites are converged for real by [`backup::converge_sites`].
fn p2_site_notes(data_dir: &DataDir) -> Vec<String> {
    let mut notes = Vec::new();
    let staging = data_dir.shares_dir().join("staging");
    if let Ok(keys) = fs::read_dir(&staging) {
        for key in keys.flatten() {
            if let Ok(versions) = fs::read_dir(key.path()) {
                for version in versions.flatten() {
                    if version.path().join("merge.journal").is_file() {
                        notes.push("merge_site_skipped".to_string());
                    }
                }
            }
        }
    }
    let outbound = data_dir.shares_dir().join("outbound");
    if let Ok(entries) = fs::read_dir(&outbound) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with(".tmp-") || name.starts_with(".prev-") {
                    notes.push("share_outbound_site_skipped".to_string());
                }
            }
        }
    }
    notes.sort();
    notes.dedup();
    notes
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn domain_of(relative: &str) -> Domain {
    if relative.starts_with("secrets/") {
        Domain::Secrets
    } else {
        Domain::Notes
    }
}

fn absolute_path(engine: &Engine, relative: &str) -> std::path::PathBuf {
    engine.data_dir().absolute(relative)
}

fn relative_of(engine: &Engine, path: &Path) -> Option<String> {
    let root = engine.data_dir().root();
    let stripped = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in stripped.components() {
        match component {
            std::path::Component::Normal(part) => {
                parts.push(part.to_string_lossy().to_string());
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn read_file_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(GrainError::io_reason(
            "read_failed",
            format!("读取文件失败 {}: {error}", path.display()),
        )),
    }
}

fn unknown_state(state: &str) -> GrainError {
    GrainError::invalid(format!("未知 intent state: {state}")).with_reason("unknown_intent_state")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{intent_kind, intent_source, intent_state, IntentRecord, TrashRecord};
    use crate::layout::DataDir;
    use crate::types::Domain;
    use crate::types::HealthState;
    use std::time::Duration;
    use tempfile::tempdir;

    const NOTE_A: &str = "---\ntitle: A\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody a\n";
    const NOTE_B: &str = "---\ntitle: B\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody b\n";
    const NOTE_OLD: &str = "---\ntitle: Old\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\nold body\n";

    fn harness() -> (tempfile::TempDir, Engine) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        // Convergence repairs the index in the same round, so give it the
        // generation startup recovery would build from an empty authority.
        repair_index(&engine).expect("build empty index generation");
        (dir, engine)
    }

    fn write_worktree(engine: &Engine, relative: &str, bytes: &[u8]) {
        let path = engine.data_dir().absolute(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_intent(
        engine: &Engine,
        kind: &str,
        state: &str,
        path: &str,
        target: Option<&str>,
        new_sha: Option<&str>,
        old_sha: Option<&str>,
        reason: Option<&str>,
    ) -> IntentRecord {
        let now = now_rfc3339();
        let source = if kind == intent_kind::ACCEPT_EXTERNAL {
            intent_source::EXTERNAL
        } else {
            intent_source::OBJECT
        };
        let intent = IntentRecord {
            id: format!("test-{}", crate::authority::new_id()),
            kind: kind.to_string(),
            source: source.to_string(),
            path: path.to_string(),
            target_path: target.map(str::to_string),
            new_sha256: new_sha.map(str::to_string),
            old_sha256: old_sha.map(str::to_string),
            written_by: "ai".to_string(),
            state: state.to_string(),
            reason: reason.map(str::to_string),
            created_at: now.clone(),
            updated_at: now,
        };
        engine.authority().insert_intent(&intent).unwrap();
        intent
    }

    /// Register one authoritative note (files row + object + working-tree file).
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
                written_at: now_rfc3339(),
            })
            .unwrap();
        write_worktree(engine, relative, bytes);
        sha
    }

    /// Seed the Tantivy doc + `notes_scan` row for an authoritative note.
    fn index_note(engine: &Engine, relative: &str) {
        repair_index_path(engine, relative).expect("seed index doc");
    }

    fn assert_search_hits(engine: &Engine, query: &str, expected: &[&str]) {
        let result = engine
            .search_notes(&crate::types::SearchQuery {
                query: query.to_string(),
                ..Default::default()
            })
            .unwrap_or_else(|error| panic!("search {query:?} failed: {error}"));
        let mut paths: Vec<&str> = result.hits.iter().map(|hit| hit.path.as_str()).collect();
        paths.sort_unstable();
        let mut expected: Vec<&str> = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(paths, expected, "unexpected hits for query {query:?}");
    }

    fn assert_search_miss(engine: &Engine, query: &str) {
        let error = engine
            .search_notes(&crate::types::SearchQuery {
                query: query.to_string(),
                ..Default::default()
            })
            .expect_err("expected no search hit");
        assert_eq!(error.reason(), Some("no_results"));
    }

    fn register_trash_row(engine: &Engine, id: &str, relative: &str, sha: &str, size: u64) {
        engine
            .authority()
            .register_trash(&TrashRecord {
                id: id.to_string(),
                path: relative.to_string(),
                domain: Domain::Notes,
                sha256: sha.to_string(),
                size,
                deleted_at: now_rfc3339(),
                written_by: Some("ai".to_string()),
                reason: Some(trash_reason::USER_DELETE.to_string()),
            })
            .unwrap();
    }

    fn note_record(relative: &str, sha: &str, size: u64, written_by: &str) -> FileRecord {
        FileRecord {
            path: relative.to_string(),
            domain: Domain::Notes,
            sha256: sha.to_string(),
            size,
            written_by: written_by.to_string(),
            written_at: now_rfc3339(),
        }
    }

    /// Rerun recovery: nothing left to converge and no duplicate effects.
    fn assert_rerun_converges_nothing(engine: &Engine) -> RecoveryReport {
        let report = engine.run_recovery().unwrap();
        assert_eq!(
            report.intents_seen, 0,
            "rerun saw intents; reasons: {:?}",
            report.reasons
        );
        report
    }

    fn assert_intents_converged(engine: &Engine, report: &RecoveryReport, expected: usize) {
        let failures = watch::recent_intent_failures(engine, Duration::from_secs(86400));
        assert_eq!(
            report.intents_converged,
            expected,
            "converged={} seen={} failed={} degraded={} reasons={:?} intent_failures={failures:?}",
            report.intents_converged,
            report.intents_seen,
            report.intents_failed,
            report.degraded,
            report.reasons
        );
    }

    #[test]
    fn write_file_written_forward_is_idempotent() {
        let (_dir, engine) = harness();
        let sha = sha256_hex(NOTE_A.as_bytes());
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 1);
        assert_intents_converged(&engine, &report, 1);
        assert_eq!(report.intents_failed, 0);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        let record = engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .expect("files row committed");
        assert_eq!(record.sha256, sha);
        assert!(engine.objects().has(&sha));
        assert!(engine.authority().intents().unwrap().is_empty());
        assert!(
            engine
                .index()
                .scan_text("notes/grain/a.md")
                .unwrap()
                .is_some(),
            "index/scan sidecar must be repaired in the same recovery round"
        );

        // Rerun: nothing to converge, no duplicate effects.
        let second = engine.run_recovery().unwrap();
        assert_eq!(second.intents_seen, 0);
        assert_eq!(second.intents_converged, 0);
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/a.md")
                .unwrap()
                .unwrap()
                .sha256,
            sha
        );
    }

    #[test]
    fn write_file_written_mismatch_rolls_back_to_old_object() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/a.md", NOTE_OLD.as_bytes());
        // External bytes replaced the file after the crash.
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        let new_sha = sha256_hex(NOTE_B.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&new_sha),
            Some(&old_sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_OLD.as_bytes(),
            "old authoritative bytes must be rolled back"
        );
        assert!(engine.authority().intents().unwrap().is_empty());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].reason, "hash_mismatch_rollback");
    }

    #[test]
    fn delete_prepared_finishes_trash_registration_and_index_deletion() {
        let (_dir, engine) = harness();
        let sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::DELETE,
            intent_state::PREPARED,
            "notes/grain/a.md",
            None,
            None,
            Some(&sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
        assert!(
            !engine.data_dir().absolute("notes/grain/a.md").exists(),
            "delete must remove the working-tree file"
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert!(engine.authority().intents().unwrap().is_empty());

        // Idempotent rerun.
        let second = engine.run_recovery().unwrap();
        assert_eq!(second.intents_seen, 0);
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
    }

    #[test]
    fn rename_file_written_commits_new_row_and_removes_old_file() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/old.md", NOTE_OLD.as_bytes());
        write_worktree(&engine, "notes/grain/new.md", NOTE_A.as_bytes());
        let new_sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RENAME,
            intent_state::FILE_WRITTEN,
            "notes/grain/old.md",
            Some("notes/grain/new.md"),
            Some(&new_sha),
            Some(&old_sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(engine
            .authority()
            .file("notes/grain/old.md")
            .unwrap()
            .is_none());
        let record = engine
            .authority()
            .file("notes/grain/new.md")
            .unwrap()
            .expect("new files row");
        assert_eq!(record.sha256, new_sha);
        assert!(!engine.data_dir().absolute("notes/grain/old.md").exists());
        assert!(engine.data_dir().absolute("notes/grain/new.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/new.md")
            .unwrap()
            .is_some());
        assert!(engine.authority().intents().unwrap().is_empty());
    }

    #[test]
    fn restore_prepared_writes_object_and_removes_trash() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        engine
            .authority()
            .register_trash(&TrashRecord {
                id: "trash-restore-1".to_string(),
                path: "notes/grain/a.md".to_string(),
                domain: Domain::Notes,
                sha256: sha.clone(),
                size: NOTE_A.len() as u64,
                deleted_at: now_rfc3339(),
                written_by: Some("ai".to_string()),
                reason: Some(trash_reason::USER_DELETE.to_string()),
            })
            .unwrap();
        insert_intent(
            &engine,
            intent_kind::RESTORE,
            intent_state::PREPARED,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_A.as_bytes()
        );
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/a.md")
                .unwrap()
                .unwrap()
                .sha256,
            sha
        );
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
        assert!(engine.authority().intents().unwrap().is_empty());
    }

    #[test]
    fn accept_external_file_written_commits_disk_bytes() {
        let (_dir, engine) = harness();
        write_worktree(&engine, "notes/grain/ext.md", NOTE_A.as_bytes());
        let sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::ACCEPT_EXTERNAL,
            intent_state::FILE_WRITTEN,
            "notes/grain/ext.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        let record = engine
            .authority()
            .file("notes/grain/ext.md")
            .unwrap()
            .unwrap();
        assert_eq!(record.sha256, sha);
        assert_eq!(record.written_by, "accept-external");
        assert!(engine.objects().has(&sha));
        assert!(engine.authority().intents().unwrap().is_empty());
    }

    #[test]
    fn failed_intent_is_logged_then_cleared() {
        let (_dir, engine) = harness();
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::FAILED,
            "notes/grain/broken.md",
            None,
            None,
            None,
            Some("sharing_violation"),
        );
        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(engine.authority().intents().unwrap().is_empty());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "notes/grain/broken.md");
        assert_eq!(failures[0].reason, "sharing_violation");
    }

    #[test]
    fn intents_converge_before_reconciliation_runs() {
        let (_dir, engine) = harness();
        let sha = sha256_hex(NOTE_A.as_bytes());
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );
        engine.run_recovery().unwrap();
        // The watcher starts only after recovery: a reconciliation pass now sees
        // the recovered write as authoritative-same, never as unregistered.
        let report = engine.startup_reconcile().unwrap();
        assert!(report.unregistered.is_empty());
        assert!(report.failed.is_empty());
        assert!(report.restored == 0 && report.missing_restored == 0);
        assert_eq!(report.unchanged, 1);
        // A clean reconciliation must not change the lifecycle state.
        assert_eq!(engine.lifecycle(), crate::types::HealthState::Starting);
    }

    #[test]
    fn corrupt_object_sampling_degrades_health() {
        let (_dir, engine) = harness();
        let sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        // Drop the referenced object without touching the files row.
        let object_path = engine.objects().root().join(&sha[..2]).join(&sha);
        fs::remove_file(object_path).unwrap();

        let report = engine.run_recovery().unwrap();
        assert!(report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine.is_degraded());
        assert!(report
            .reasons
            .iter()
            .any(|reason| reason.contains("object_integrity")));
        assert!(!engine.health().index_ready);
    }

    #[test]
    fn pending_drift_restore_is_retried_on_recovery() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        watch::drift::record_pending_restore(
            engine.authority(),
            "notes/grain/a.md",
            &sha,
            Some("20261205T000000Z"),
            "sharing_violation",
        )
        .unwrap();
        // Simulate the state a failed watcher restore leaves behind: a durable
        // pending record plus a drift-only degraded health state.
        engine.mark_degraded("drift_restore_failed:notes/grain/a.md");
        engine.set_lifecycle(HealthState::Degraded);

        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_A.as_bytes()
        );
        assert!(watch::drift::pending_restores(engine.authority())
            .unwrap()
            .is_empty());
        // The explicit repair must also clear the drift-only degraded state (no
        // restart needed) so doctor/health stop reporting it.
        assert!(
            !engine.is_degraded(),
            "recovered reasons: {:?}",
            engine.degraded_reasons()
        );
        assert!(engine.health().ready);
        assert!(report
            .reasons
            .iter()
            .any(|reason| reason == "drift_restored:1"));
    }

    #[test]
    fn pending_restore_evidence_failure_does_not_overwrite_target() {
        let (_dir, engine) = harness();
        let relative = "notes/grain/a.md";
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        write_worktree(&engine, relative, NOTE_B.as_bytes());
        watch::drift::record_pending_restore(
            engine.authority(),
            relative,
            &sha,
            Some("20261205T000000Z"),
            "sharing_violation",
        )
        .unwrap();

        // Break the evidence store: the retry must not overwrite the (possibly
        // newer) external bytes when it cannot evidence them first.
        let drift_dir = engine.data_dir().drift_dir();
        fs::remove_dir_all(&drift_dir).unwrap();
        fs::write(&drift_dir, b"not a directory").unwrap();

        let report = engine.run_recovery().unwrap();
        assert!(report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(
            fs::read(engine.data_dir().absolute(relative)).unwrap(),
            NOTE_B.as_bytes(),
            "target must stay untouched when new evidence cannot be written"
        );
        assert_eq!(
            watch::drift::pending_restores(engine.authority())
                .unwrap()
                .len(),
            1,
            "the recovery intent must be retained for the next run"
        );
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(report
            .reasons
            .iter()
            .any(|reason| reason == "drift.restore_pending"));

        // Repairing the evidence store lets the next recovery converge without
        // losing the authoritative bytes.
        fs::remove_file(&drift_dir).unwrap();
        fs::create_dir_all(&drift_dir).unwrap();
        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(
            fs::read(engine.data_dir().absolute(relative)).unwrap(),
            NOTE_A.as_bytes()
        );
        assert!(watch::drift::pending_restores(engine.authority())
            .unwrap()
            .is_empty());
        assert!(
            !engine.is_degraded(),
            "recovered reasons: {:?}",
            engine.degraded_reasons()
        );
    }

    #[test]
    fn fresh_vault_recovery_builds_an_empty_index_generation() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        assert_eq!(engine.index().current_generation(), None);

        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(report.intents_seen, 0);
        assert!(engine.index().current_generation().is_some());
        assert!(engine.health().index_ready);
        assert!(!report
            .reasons
            .iter()
            .any(|reason| reason.starts_with("index_state")));
    }

    #[test]
    fn recovery_is_the_single_entry_point_during_maintenance() {
        let (_dir, engine) = harness();
        engine.set_maintenance(true);
        let error = engine.run_recovery().unwrap_err();
        engine.set_maintenance(false);
        assert_eq!(error.code, crate::error::ErrorCode::Busy);
        assert!(!engine.maintenance_active());
    }

    // -----------------------------------------------------------------------
    // §6.13 kind × state convergence matrix (each row: crash point injected
    // directly through intent/files/objects/working tree, then one recovery
    // round must reach the unique converged state and a rerun must be a no-op).
    // -----------------------------------------------------------------------

    #[test]
    fn write_prepared_forward_commits_object_authority_and_index_once() {
        let (_dir, engine) = harness();
        let sha = sha256_hex(NOTE_A.as_bytes());
        // Crash after the atomic file write but before `file_written` was
        // recorded, so the intent is still `prepared`.
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::PREPARED,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 1);
        assert_intents_converged(&engine, &report, 1);
        assert_eq!(report.intents_failed, 0);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        let record = engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .expect("files row committed");
        assert_eq!(record.sha256, sha);
        assert_eq!(record.written_by, "ai");
        assert!(engine.objects().has(&sha));
        assert!(engine.authority().intents().unwrap().is_empty());
        assert!(
            engine
                .index()
                .scan_text("notes/grain/a.md")
                .unwrap()
                .is_some(),
            "written object must be indexed in the same round"
        );
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);
        assert_eq!(engine.index().doc_count(), 1);

        let second = assert_rerun_converges_nothing(&engine);
        assert!(!second.degraded, "reasons: {:?}", second.reasons);
        assert_eq!(
            engine.index().doc_count(),
            1,
            "rerun must not duplicate docs"
        );
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);
    }

    #[test]
    fn write_prepared_without_matching_file_clears_intent_without_side_effects() {
        let (_dir, engine) = harness();
        // The bytes on disk do not match the recorded `new_sha256`.
        let mismatched_sha = sha256_hex(NOTE_A.as_bytes());
        write_worktree(&engine, "notes/grain/mismatch.md", NOTE_B.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::PREPARED,
            "notes/grain/mismatch.md",
            None,
            Some(&mismatched_sha),
            None,
            None,
        );
        // No file at all: the atomic file write never happened.
        let missing_sha = sha256_hex(NOTE_OLD.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::PREPARED,
            "notes/grain/missing.md",
            None,
            Some(&missing_sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 2);
        assert_intents_converged(&engine, &report, 2);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine.authority().files().unwrap().is_empty());
        assert!(engine.authority().intents().unwrap().is_empty());
        assert!(!engine.objects().has(&mismatched_sha));
        assert!(!engine.objects().has(&missing_sha));
        assert!(engine
            .index()
            .scan_text("notes/grain/mismatch.md")
            .unwrap()
            .is_none());
        assert!(engine
            .index()
            .scan_text("notes/grain/missing.md")
            .unwrap()
            .is_none());
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/mismatch.md")).unwrap(),
            NOTE_B.as_bytes(),
            "a prepared intent without a matching file must not touch the bytes"
        );
        assert!(
            watch::recent_intent_failures(&engine, Duration::from_secs(86400)).is_empty(),
            "no side effect happened, so no failure log is written"
        );
    }

    /// Verifier gap: `authority_committed` + missing index entry (§10.1 core
    /// crash point) must be repaired by the same recovery run.
    #[test]
    fn write_authority_committed_repairs_missing_index_and_becomes_searchable() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        engine
            .authority()
            .upsert_file(&note_record(
                "notes/grain/a.md",
                &sha,
                NOTE_A.len() as u64,
                "ai",
            ))
            .unwrap();
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        // Crash after the authority commit and before the Tantivy doc /
        // `notes_scan` row reached the index.
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::AUTHORITY_COMMITTED,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_none());

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(
            engine
                .index()
                .scan_text("notes/grain/a.md")
                .unwrap()
                .is_some(),
            "recovery must create the missing notes_scan row"
        );
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_eq!(engine.index().doc_count(), 1);

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.index().doc_count(), 1);
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);
    }

    #[test]
    fn delete_file_written_finishes_trash_and_index_cleanup_once() {
        let (_dir, engine) = harness();
        let sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        index_note(&engine, "notes/grain/a.md");
        // Crash after step 1 (trash row), the file removal and `file_written`,
        // but before the files row / intent transaction.
        register_trash_row(
            &engine,
            "trash-crash-delete",
            "notes/grain/a.md",
            &sha,
            NOTE_A.len() as u64,
        );
        fs::remove_file(engine.data_dir().absolute("notes/grain/a.md")).unwrap();
        insert_intent(
            &engine,
            intent_kind::DELETE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            None,
            Some(&sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert_eq!(
            engine.authority().trash_count().unwrap(),
            1,
            "recovery must reuse the trash row registered before the crash"
        );
        assert!(!engine.data_dir().absolute("notes/grain/a.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_eq!(engine.index().doc_count(), 0);

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
        assert_eq!(engine.index().doc_count(), 0);
    }

    #[test]
    fn delete_authority_committed_finishes_index_cleanup_once() {
        let (_dir, engine) = harness();
        let sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        index_note(&engine, "notes/grain/a.md");
        // Crash after the two-step delete committed (trash row in, files row
        // out) but before the index/doc cleanup.
        register_trash_row(
            &engine,
            "trash-crash-delete",
            "notes/grain/a.md",
            &sha,
            NOTE_A.len() as u64,
        );
        engine.authority().delete_file("notes/grain/a.md").unwrap();
        fs::remove_file(engine.data_dir().absolute("notes/grain/a.md")).unwrap();
        insert_intent(
            &engine,
            intent_kind::DELETE,
            intent_state::AUTHORITY_COMMITTED,
            "notes/grain/a.md",
            None,
            None,
            Some(&sha),
            None,
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_some());

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert_search_miss(&engine, "body");
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_eq!(engine.index().doc_count(), 0);

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.index().doc_count(), 0);
    }

    #[test]
    fn rename_prepared_forward_commits_target_and_drops_old_row_and_file() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/old.md", NOTE_OLD.as_bytes());
        index_note(&engine, "notes/grain/old.md");
        // Crash after the new working-tree file landed but before `file_written`.
        write_worktree(&engine, "notes/grain/new.md", NOTE_A.as_bytes());
        let new_sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RENAME,
            intent_state::PREPARED,
            "notes/grain/old.md",
            Some("notes/grain/new.md"),
            Some(&new_sha),
            Some(&old_sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine
            .authority()
            .file("notes/grain/old.md")
            .unwrap()
            .is_none());
        let record = engine
            .authority()
            .file("notes/grain/new.md")
            .unwrap()
            .expect("new files row");
        assert_eq!(record.sha256, new_sha);
        assert!(!engine.data_dir().absolute("notes/grain/old.md").exists());
        assert!(engine.data_dir().absolute("notes/grain/new.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/old.md")
            .unwrap()
            .is_none());
        assert!(engine
            .index()
            .scan_text("notes/grain/new.md")
            .unwrap()
            .is_some());
        assert_search_hits(&engine, "body", &["notes/grain/new.md"]);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_eq!(engine.index().doc_count(), 1);

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.index().doc_count(), 1);
    }

    #[test]
    fn rename_prepared_without_target_file_keeps_old_authority_and_clears_intent() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/old.md", NOTE_OLD.as_bytes());
        index_note(&engine, "notes/grain/old.md");
        let new_sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RENAME,
            intent_state::PREPARED,
            "notes/grain/old.md",
            Some("notes/grain/new.md"),
            Some(&new_sha),
            Some(&old_sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/old.md")
                .unwrap()
                .expect("old row untouched")
                .sha256,
            old_sha
        );
        assert!(engine.data_dir().absolute("notes/grain/old.md").exists());
        assert!(!engine.data_dir().absolute("notes/grain/new.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/old.md")
            .unwrap()
            .is_some());
        assert!(!engine.objects().has(&new_sha));
        assert!(engine.authority().intents().unwrap().is_empty());

        assert_rerun_converges_nothing(&engine);
    }

    #[test]
    fn rename_prepared_target_hash_mismatch_is_logged_and_degrades() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/old.md", NOTE_OLD.as_bytes());
        index_note(&engine, "notes/grain/old.md");
        // External bytes occupy the rename target: never inferred, never removed.
        write_worktree(&engine, "notes/grain/new.md", NOTE_B.as_bytes());
        let new_sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RENAME,
            intent_state::PREPARED,
            "notes/grain/old.md",
            Some("notes/grain/new.md"),
            Some(&new_sha),
            Some(&old_sha),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(
            report.degraded,
            "an abandoned rename must expose a degraded state"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("intent_abandoned:rename")),
            "reasons: {:?}",
            report.reasons
        );
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/old.md")
                .unwrap()
                .expect("old row stays authoritative")
                .sha256,
            old_sha
        );
        assert!(engine
            .authority()
            .file("notes/grain/new.md")
            .unwrap()
            .is_none());
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/new.md")).unwrap(),
            NOTE_B.as_bytes(),
            "external target bytes must not be overwritten or removed"
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/old.md")
            .unwrap()
            .is_some());
        assert!(engine.authority().intents().unwrap().is_empty());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, intent_kind::RENAME);
        assert_eq!(failures[0].reason, "target_hash_mismatch");

        // The intent is cleared; the degraded exposure stays until an operator
        // resolves it (never silently reported as a clean recovery).
        let second = engine.run_recovery().unwrap();
        assert_eq!(second.intents_seen, 0);
        assert!(second.degraded);
    }

    #[test]
    fn rename_authority_committed_repairs_index_and_removes_old_file() {
        let (_dir, engine) = harness();
        let old_sha = register_note(&engine, "notes/grain/old.md", NOTE_OLD.as_bytes());
        index_note(&engine, "notes/grain/old.md");
        write_worktree(&engine, "notes/grain/new.md", NOTE_A.as_bytes());
        let new_sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        let intent = insert_intent(
            &engine,
            intent_kind::RENAME,
            intent_state::PREPARED,
            "notes/grain/old.md",
            Some("notes/grain/new.md"),
            Some(&new_sha),
            Some(&old_sha),
            None,
        );
        // Crash after the authority commit: new row present, old row gone, but
        // the old working-tree file and the old index row still exist.
        let old_path = "notes/grain/old.md".to_string();
        engine
            .authority()
            .commit_write(
                &[note_record(
                    "notes/grain/new.md",
                    &new_sha,
                    NOTE_A.len() as u64,
                    "ai",
                )],
                std::slice::from_ref(&old_path),
                &intent.id,
                intent_state::AUTHORITY_COMMITTED,
            )
            .unwrap();
        assert!(engine.data_dir().absolute("notes/grain/old.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/old.md")
            .unwrap()
            .is_some());

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine
            .authority()
            .file("notes/grain/old.md")
            .unwrap()
            .is_none());
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/new.md")
                .unwrap()
                .expect("new row")
                .sha256,
            new_sha
        );
        assert!(!engine.data_dir().absolute("notes/grain/old.md").exists());
        assert!(engine
            .index()
            .scan_text("notes/grain/old.md")
            .unwrap()
            .is_none());
        assert!(engine
            .index()
            .scan_text("notes/grain/new.md")
            .unwrap()
            .is_some());
        assert_search_hits(&engine, "body", &["notes/grain/new.md"]);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_eq!(engine.index().doc_count(), 1);

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.index().doc_count(), 1);
    }

    #[test]
    fn restore_file_written_completes_authority_index_and_trash_cleanup() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        register_trash_row(
            &engine,
            "trash-crash-restore",
            "notes/grain/a.md",
            &sha,
            NOTE_A.len() as u64,
        );
        // Crash after the file write + `file_written`, before the authority commit.
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RESTORE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        let record = engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .expect("restore commits the files row");
        assert_eq!(record.sha256, sha);
        assert_eq!(record.written_by, "restore");
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_A.as_bytes()
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_some());
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);

        assert_rerun_converges_nothing(&engine);
    }

    #[test]
    fn restore_authority_committed_repairs_index_and_removes_trash() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        register_trash_row(
            &engine,
            "trash-crash-restore",
            "notes/grain/a.md",
            &sha,
            NOTE_A.len() as u64,
        );
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        let intent = insert_intent(
            &engine,
            intent_kind::RESTORE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );
        // Crash after the restore authority commit; the trash row and the
        // index/`notes_scan` entries are still missing.
        engine
            .authority()
            .commit_write(
                &[note_record(
                    "notes/grain/a.md",
                    &sha,
                    NOTE_A.len() as u64,
                    "restore",
                )],
                &[],
                &intent.id,
                intent_state::AUTHORITY_COMMITTED,
            )
            .unwrap();
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_none());

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/a.md")
                .unwrap()
                .expect("restored row")
                .written_by,
            "restore"
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/a.md")
            .unwrap()
            .is_some());
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert_search_hits(&engine, "body", &["notes/grain/a.md"]);

        assert_rerun_converges_nothing(&engine);
    }

    #[test]
    fn restore_prepared_target_conflict_keeps_bytes_and_degrades() {
        let (_dir, engine) = harness();
        let sha = engine.objects().put(NOTE_A.as_bytes()).unwrap();
        register_trash_row(
            &engine,
            "trash-crash-restore",
            "notes/grain/a.md",
            &sha,
            NOTE_A.len() as u64,
        );
        // A different file appeared on the restore target: never overwrite it.
        write_worktree(&engine, "notes/grain/a.md", NOTE_B.as_bytes());
        insert_intent(
            &engine,
            intent_kind::RESTORE,
            intent_state::PREPARED,
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(
            report.degraded,
            "a conflicted restore must expose a degraded state"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("intent_abandoned:restore")),
            "reasons: {:?}",
            report.reasons
        );
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_B.as_bytes(),
            "the occupying bytes must stay untouched"
        );
        assert!(engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .is_none());
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
        assert!(engine.authority().intents().unwrap().is_empty());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, intent_kind::RESTORE);
        assert_eq!(failures[0].reason, "restore_target_conflict");
    }

    #[test]
    fn accept_external_prepared_adopts_matching_external_bytes() {
        let (_dir, engine) = harness();
        write_worktree(&engine, "notes/grain/ext.md", NOTE_A.as_bytes());
        let sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::ACCEPT_EXTERNAL,
            intent_state::PREPARED,
            "notes/grain/ext.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        let record = engine
            .authority()
            .file("notes/grain/ext.md")
            .unwrap()
            .expect("external bytes adopted");
        assert_eq!(record.sha256, sha);
        assert_eq!(record.written_by, "accept-external");
        assert!(engine.objects().has(&sha));
        assert!(engine
            .index()
            .scan_text("notes/grain/ext.md")
            .unwrap()
            .is_some());
        assert_search_hits(&engine, "body", &["notes/grain/ext.md"]);
        assert!(engine.authority().intents().unwrap().is_empty());

        assert_rerun_converges_nothing(&engine);
        assert_eq!(engine.index().doc_count(), 1);
    }

    #[test]
    fn accept_external_prepared_hash_mismatch_clears_intent_and_keeps_bytes() {
        let (_dir, engine) = harness();
        write_worktree(&engine, "notes/grain/ext.md", NOTE_B.as_bytes());
        // The recorded hash no longer matches the external file: no inference.
        let stale_sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::ACCEPT_EXTERNAL,
            intent_state::PREPARED,
            "notes/grain/ext.md",
            None,
            Some(&stale_sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine
            .authority()
            .file("notes/grain/ext.md")
            .unwrap()
            .is_none());
        assert!(!engine.objects().has(&stale_sha));
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/ext.md")).unwrap(),
            NOTE_B.as_bytes()
        );
        assert!(engine
            .index()
            .scan_text("notes/grain/ext.md")
            .unwrap()
            .is_none());
        assert!(engine.authority().intents().unwrap().is_empty());

        assert_rerun_converges_nothing(&engine);
    }

    #[test]
    fn failed_intents_of_every_kind_are_logged_then_cleared() {
        let (_dir, engine) = harness();
        let stuck_sha = "11".repeat(32);
        let kinds = [
            intent_kind::DELETE,
            intent_kind::RENAME,
            intent_kind::RESTORE,
            intent_kind::ACCEPT_EXTERNAL,
        ];
        for kind in kinds {
            insert_intent(
                &engine,
                kind,
                intent_state::FAILED,
                &format!("notes/grain/{kind}.md"),
                Some("notes/grain/failed-target.md"),
                Some(&stuck_sha),
                None,
                Some("sharing_violation"),
            );
        }

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 4);
        assert_intents_converged(&engine, &report, 4);
        assert_eq!(report.intents_failed, 0);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert!(engine.authority().intents().unwrap().is_empty());
        assert!(engine.authority().files().unwrap().is_empty());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 4);
        assert!(failures
            .iter()
            .all(|failure| failure.reason == "sharing_violation"));

        // A rerun writes no duplicate failure events.
        assert_rerun_converges_nothing(&engine);
        assert!(engine
            .authority()
            .file("notes/grain/failed-target.md")
            .unwrap()
            .is_none());
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 4);
    }

    #[test]
    fn unknown_intent_state_keeps_site_and_degrades() {
        let (_dir, engine) = harness();
        let sha = sha256_hex(NOTE_A.as_bytes());
        insert_intent(
            &engine,
            intent_kind::WRITE,
            "corrupted_state",
            "notes/grain/a.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 1);
        assert_intents_converged(&engine, &report, 0);
        assert_eq!(report.intents_failed, 1);
        assert!(report.degraded);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.starts_with("intents_unconverged:")),
            "reasons: {:?}",
            report.reasons
        );
        let intents = engine.authority().intents().unwrap();
        assert_eq!(intents.len(), 1, "an unknown state must keep the site");
        assert_eq!(intents[0].state, "corrupted_state");

        let second = engine.run_recovery().unwrap();
        assert_eq!(second.intents_seen, 1);
        assert_eq!(engine.authority().intents().unwrap().len(), 1);
    }

    #[test]
    fn write_file_written_rollback_without_old_object_keeps_intent_and_degrades() {
        let (_dir, engine) = harness();
        write_worktree(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        let new_sha = sha256_hex(NOTE_B.as_bytes());
        let missing_old = "ab".repeat(32);
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::FILE_WRITTEN,
            "notes/grain/a.md",
            None,
            Some(&new_sha),
            Some(&missing_old),
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_eq!(report.intents_seen, 1);
        assert_intents_converged(&engine, &report, 0);
        assert_eq!(report.intents_failed, 1);
        assert!(report.degraded);
        assert_eq!(
            engine.authority().intents().unwrap().len(),
            1,
            "failed rollback must keep the site for a later run/doctor"
        );
        assert_eq!(
            fs::read(engine.data_dir().absolute("notes/grain/a.md")).unwrap(),
            NOTE_A.as_bytes(),
            "a failed rollback must not overwrite the target"
        );
        let failures = watch::recent_intent_failures(&engine, Duration::from_secs(86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, intent_kind::WRITE);
        assert_eq!(failures[0].reason, "object_integrity");
    }

    #[test]
    fn write_prepared_secrets_commits_authority_without_search_doc() {
        let (_dir, engine) = harness();
        let bytes = b"secret body payload\n";
        let sha = sha256_hex(bytes);
        write_worktree(&engine, "secrets/grain/s.md", bytes);
        insert_intent(
            &engine,
            intent_kind::WRITE,
            intent_state::PREPARED,
            "secrets/grain/s.md",
            None,
            Some(&sha),
            None,
            None,
        );

        let report = engine.run_recovery().unwrap();
        assert_intents_converged(&engine, &report, 1);
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        let record = engine
            .authority()
            .file("secrets/grain/s.md")
            .unwrap()
            .expect("secrets row committed");
        assert_eq!(record.domain, Domain::Secrets);
        assert_eq!(record.sha256, sha);
        assert!(engine.objects().has(&sha));
        assert!(
            engine
                .index()
                .scan_text("secrets/grain/s.md")
                .unwrap()
                .is_none(),
            "§5.6: secrets never enter the search index"
        );
        assert_search_miss(&engine, "secret payload");
        assert_eq!(engine.index().doc_count(), 0);
        assert!(engine.authority().intents().unwrap().is_empty());

        assert_rerun_converges_nothing(&engine);
    }

    /// Fresh vault without an index generation (startup recovery builds it).
    fn vault_without_index() -> (tempfile::TempDir, Engine) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        assert_eq!(engine.index().current_generation(), None);
        (dir, engine)
    }

    /// `§6.5`/`§9.2`: recovery builds a missing generation from the authority
    /// rows with the streaming iterator (one `IndexDoc` at a time), verifying
    /// `doc_count` and the `notes_scan` sidecar.
    #[test]
    fn missing_generation_is_rebuilt_streaming_from_authority_rows() {
        let (_dir, engine) = vault_without_index();
        let first_sha = register_note(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        let second_sha = register_note(&engine, "notes/grain/b.md", NOTE_B.as_bytes());

        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(report.index_repaired, 2);
        assert!(engine.index().current_generation().is_some());
        assert_eq!(engine.index().doc_count(), 2);
        assert_eq!(
            engine.index().scan_rows().unwrap().len(),
            2,
            "every doc must get its notes_scan row"
        );
        assert_search_hits(&engine, "body", &["notes/grain/a.md", "notes/grain/b.md"]);
        assert!(engine.health().index_ready);
        assert!(engine.objects().has(&first_sha));
        assert!(engine.objects().has(&second_sha));

        // A rerun keeps the same generation: no rebuild and no duplicate docs.
        let generation = engine.index().current_generation();
        let second = assert_rerun_converges_nothing(&engine);
        assert!(!second.degraded, "reasons: {:?}", second.reasons);
        assert_eq!(engine.index().current_generation(), generation);
        assert_eq!(engine.index().doc_count(), 2);
        assert_eq!(engine.index().scan_rows().unwrap().len(), 2);
    }

    #[test]
    fn generation_build_failure_degrades_and_leaves_no_partial_generation() {
        let (_dir, engine) = vault_without_index();
        // Authoritative row whose object is missing: the streaming build fails.
        let missing_sha = "cd".repeat(32);
        engine
            .authority()
            .upsert_file(&note_record(
                "notes/grain/missing.md",
                &missing_sha,
                16,
                "ai",
            ))
            .unwrap();

        let report = engine.run_recovery().unwrap();
        assert!(report.degraded);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.starts_with("index_repair_failed")),
            "reasons: {:?}",
            report.reasons
        );
        assert!(!engine.health().index_ready);
        assert!(engine.is_degraded());
        assert!(
            engine.index().current_generation().is_none(),
            "a failed build must never publish a partial generation"
        );
    }
}
