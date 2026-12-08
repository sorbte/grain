//! Maintenance path: index rebuild, startup recovery, drift evidence handling,
//! purge and doctor (`docs/architecture.md` §6.3/§6.5/§6.13).
//!
//! Long work runs under the maintenance gate: business writes get `E_BUSY`,
//! reads keep serving the current generation. Drift classification compares the
//! working tree against authoritative `files` rows by sha256, evidences external
//! bytes under `.grain/drift/<ts>/`, restores the authoritative bytes atomically
//! and never adopts unregistered files.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::json;

use crate::authority::{
    intent_kind, intent_source, intent_state, FileRecord, IntentRecord, TrashRecord,
};
use crate::constants::HEALTH_SAMPLE_CAP;
use crate::error::{GrainError, Result};
use crate::layout::{normalize_relative, now_rfc3339, DataDir};
use crate::objects::sha256_hex;
use crate::platform;
use crate::types::{
    DoctorReport, Domain, DriftList, DriftShow, HealthState, PurgeResult, RecoveryReport,
};
use crate::watch::{self, drift, ReconcileReport};

use super::Engine;

/// Maximum number of unregistered paths echoed in one aggregated log event.
/// The event carries the full `count`; per-path logging would let a scan of a
/// large repository flood `daemon.log` (and rotate it) without adding signal.
const UNREGISTERED_LOG_SAMPLE_LIMIT: usize = 20;

/// One normalized file to classify plus its physical path resolution helpers.
struct ReconcileContext {
    report: ReconcileReport,
    unindexed_added: Vec<String>,
    unindexed_removed: Vec<String>,
    batch: Option<drift::EvidenceBatch>,
    drift_added: usize,
    intent_paths: HashSet<String>,
    /// Paths with a durable `drift.restore_pending` record before this scan.
    pending_paths: HashSet<String>,
    /// Pending paths whose restore succeeded (or whose bytes already match) in
    /// this scan; their pending record is cleared after the scan.
    healed_paths: Vec<String>,
    /// Health's current unindexed sample set at scan start (exact bookkeeping).
    known_unindexed: HashSet<String>,
}

impl ReconcileContext {
    fn new(engine: &Engine) -> Result<Self> {
        let mut intent_paths = HashSet::new();
        for intent in engine.authority().intents()? {
            intent_paths.insert(intent.path);
            if let Some(target) = intent.target_path {
                intent_paths.insert(target);
            }
        }
        // One bounded read per scan: the doctor/pending surface must self-heal
        // once a later reconcile proves the file matches the authority again.
        let pending_paths = drift::pending_restores(engine.authority())
            .map(|pending| pending.into_iter().map(|item| item.path).collect())
            .unwrap_or_default();
        Ok(Self {
            report: ReconcileReport::default(),
            unindexed_added: Vec::new(),
            unindexed_removed: Vec::new(),
            batch: None,
            drift_added: 0,
            intent_paths,
            pending_paths,
            healed_paths: Vec::new(),
            known_unindexed: engine.index().health().unindexed.into_iter().collect(),
        })
    }
}

enum Classification {
    Skipped,
    Unchanged,
    Restored,
    MissingRestored,
    Unregistered,
    Corrupt(String),
    Failed(String),
}

/// Cheap result of the read-only parallel pre-scan. Only changed files keep
/// their bytes; the common unchanged path keeps only the decision.
enum PreScan {
    Symlink,
    SkippedIntent,
    Unchanged,
    Changed(Vec<u8>),
    Missing,
    ReadFailed(String),
    /// A managed file present on disk but absent from authority.
    UnregisteredPresent,
    /// An unregistered candidate that is no longer a regular file.
    UnregisteredAbsent,
}

/// Serial pre-scan below this many candidates (thread startup would cost more
/// than it saves, and tiny trees keep the exact old code path).
const PARALLEL_RECONCILE_MIN_CANDIDATES: usize = 256;
/// Upper bound on pre-scan workers; file I/O parallelism past this point mostly
/// queues in the OS/Defender and increases memory without helping.
const PARALLEL_RECONCILE_MAX_WORKERS: usize = 8;

/// One read-only pre-scan unit. Mirrors the serial classification order:
/// symlink -> intent skip -> registered hash compare/unregistered presence.
fn pre_scan_one(
    data: &DataDir,
    relative: &str,
    expected: &HashMap<String, String>,
    intent_paths: &HashSet<String>,
) -> PreScan {
    if !watch::is_managed_file(relative) {
        return PreScan::UnregisteredAbsent;
    }
    let abs = data.absolute(relative);
    let metadata = match fs::symlink_metadata(&abs) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return PreScan::ReadFailed(watch::short_reason(&GrainError::from(error)));
        }
    };
    if metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        return PreScan::Symlink;
    }
    if intent_paths.contains(relative) {
        return PreScan::SkippedIntent;
    }
    let Some(expected_hash) = expected.get(relative) else {
        return if metadata
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_file())
        {
            PreScan::UnregisteredPresent
        } else {
            PreScan::UnregisteredAbsent
        };
    };
    match fs::read(&abs) {
        Ok(bytes) if sha256_hex(&bytes) == *expected_hash => PreScan::Unchanged,
        Ok(bytes) => PreScan::Changed(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PreScan::Missing,
        Err(error) => PreScan::ReadFailed(watch::short_reason(&GrainError::from(error))),
    }
}

impl Engine {
    /// The only recovery entry point (`recovery::run`). Must run before the
    /// daemon starts watching or reports ready.
    pub fn run_recovery(&self) -> Result<RecoveryReport> {
        match crate::recovery::run(self) {
            Ok(report) => {
                self.record_recovery(&report);
                if report.degraded {
                    self.set_lifecycle(HealthState::Degraded);
                } else if self.has_no_pending_drift_restores() {
                    // A successful recovery is an explicit repair pass: drop a
                    // drift-only degraded state that it just resolved.
                    self.heal_drift_health_if_clean();
                }
                Ok(report)
            }
            Err(error) => {
                self.mark_degraded(format!("recovery_failed:{}", watch::short_reason(&error)));
                self.set_lifecycle(HealthState::Degraded);
                Err(error)
            }
        }
    }

    /// `doctor check [--deep] [--perf] [--fix-acl]`.
    pub fn doctor_check(&self, deep: bool, perf: bool, fix_acl: bool) -> Result<DoctorReport> {
        crate::doctor::check(self, deep, perf, fix_acl)
    }

    /// `drift list`: evidence directories newest first.
    pub fn drift_list(&self, limit: usize, offset: usize) -> Result<DriftList> {
        let limit = limit.clamp(1, crate::constants::LIST_LIMIT_MAX);
        let scan = drift::scan_evidence(&self.data_dir);
        if !scan.complete {
            self.mark_degraded("drift.scan_incomplete");
            return Err(GrainError::io_reason(
                "drift_scan_incomplete",
                "漂移留证目录扫描不完整，拒绝返回可能漏项的证据列表",
            ));
        }
        let total = scan.items.len();
        let items = scan.items.into_iter().skip(offset).take(limit).collect();
        Ok(DriftList {
            items,
            total,
            limit,
            offset,
        })
    }

    /// `drift show <ts>`: evidenced paths and sizes for one timestamp.
    pub fn drift_show(&self, ts: &str) -> Result<DriftShow> {
        let items = drift::show_evidence(&self.data_dir, ts)?;
        Ok(DriftShow {
            ts: ts.to_string(),
            items,
        })
    }

    /// `drift restore <ts> <path>`: write a chosen evidence version back;
    /// returns `E_CONFLICT` if the target now exists (`§5.9`).
    pub fn drift_restore(&self, ts: &str, path: &str) -> Result<()> {
        let relative = normalize_relative(path)?;
        let bytes = drift::read_evidence(&self.data_dir, ts, &relative)?;
        let target = self.data_dir.absolute(&relative);
        // `exists()` follows links and misses dangling symlinks; use
        // `symlink_metadata` so a symlink (out of managed scope, §6.3) is a
        // conflict instead of being silently replaced; also closes the TOCTOU
        // gap where the target appears between the check and the write.
        match fs::symlink_metadata(&target) {
            Ok(_) => {
                return Err(GrainError::conflict(format!(
                    "目标路径已存在，拒绝覆盖: {relative}；请先删除或改名"
                ))
                .with_context(crate::error::ErrorContext {
                    path: Some(relative.clone()),
                    ..Default::default()
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(GrainError::io_reason(
                    "stat",
                    format!("读取目标路径属性失败 {}: {error}", relative),
                ));
            }
        }
        let sha = sha256_hex(&bytes);
        let domain = domain_of(&relative);
        let now = now_rfc3339();
        // §10.2: `drift restore` writes note/secret bytes back through the same
        // content-write path as `trash restore`, so it must run the free-space
        // pre-check under the writer before the intent/file/object write.
        self.ensure_write_space()?;
        let intent = IntentRecord {
            id: format!("drift-restore-{}", crate::authority::new_id()),
            kind: intent_kind::ACCEPT_EXTERNAL.to_string(),
            source: intent_source::EXTERNAL.to_string(),
            path: relative.clone(),
            target_path: None,
            new_sha256: Some(sha.clone()),
            old_sha256: None,
            written_by: "accept-external".to_string(),
            state: intent_state::PREPARED.to_string(),
            reason: None,
            created_at: now.clone(),
            updated_at: now,
        };
        self.authority().insert_intent(&intent)?;
        if let Err(error) = platform::atomic_write(&target, &bytes) {
            // Keep the (prepared) intent: a later recovery run sees the target
            // disagreeing with new_sha256 and clears it without side effects.
            watch::log_event(
                self,
                "drift.restore_failed",
                json!({ "path": relative, "reason": watch::short_reason(&error) }),
            );
            return Err(error);
        }
        self.authority()
            .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)?;
        let stored = self.objects().put(&bytes)?;
        if stored != sha {
            return Err(GrainError::io_reason(
                "hash_mismatch",
                "留证字节对象哈希不一致",
            ));
        }
        let record = FileRecord {
            path: relative.clone(),
            domain,
            sha256: sha,
            size: bytes.len() as u64,
            written_by: "accept-external".to_string(),
            written_at: now_rfc3339(),
        };
        self.authority().commit_write(
            &[record],
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        )?;
        if domain == Domain::Notes {
            match self.index_document(&relative, &bytes) {
                Ok(()) => {
                    self.authority().delete_intent(&intent.id)?;
                }
                Err(error) => {
                    // §6.1: 文件与权威已成功，索引失败返回成功 + indexStale；
                    // keep the authority_committed intent for recovery repair.
                    self.mark_degraded(format!("index_pending:{relative}"));
                    watch::log_event(
                        self,
                        "index.pending",
                        json!({ "path": relative, "reason": watch::short_reason(&error) }),
                    );
                }
            }
        } else {
            self.authority().delete_intent(&intent.id)?;
        }
        Ok(())
    }

    /// `drift purge [--older-than]`: retention cleanup; incomplete scans must not
    /// delete evidence.
    pub fn drift_purge(&self, older_than_days: Option<u64>) -> Result<PurgeResult> {
        // Effective settings (persisted file) so `settings set` takes effect
        // immediately without a daemon restart; `--older-than` still wins.
        let settings = self.effective_settings();
        let keep_days = older_than_days.unwrap_or_else(|| settings.drift_keep_days());
        let max_bytes = settings.drift_max_bytes();
        let scan = drift::scan_evidence(&self.data_dir);
        if !scan.complete {
            self.mark_degraded("drift.scan_incomplete");
            watch::log_event(
                self,
                "drift.purge_skipped",
                json!({ "reason": "scan_incomplete" }),
            );
            return Ok(PurgeResult { removed: 0 });
        }
        let removed = drift::purge_evidence(&self.data_dir, keep_days, max_bytes)?;
        if removed > 0 {
            watch::log_event(self, "drift.purge", json!({ "removed": removed }));
            self.refresh_drift_count();
        }
        Ok(PurgeResult {
            removed: removed as usize,
        })
    }

    /// `trash purge [--older-than]`: retention cleanup by age and capacity
    /// (`trash.keepDays` + `trash.maxBytes`, oldest first).
    pub fn trash_purge(&self, older_than_days: Option<u64>) -> Result<PurgeResult> {
        // Effective settings (persisted file) so `settings set` takes effect
        // immediately without a daemon restart; `--older-than` still wins.
        let settings = self.effective_settings();
        let keep_days = older_than_days.unwrap_or_else(|| settings.trash_keep_days());
        let cutoff = if keep_days == 0 {
            // keepDays = 0 means "do not retain": evict everything.
            "9999-12-31T23:59:59Z".to_string()
        } else {
            (chrono::Utc::now() - chrono::Duration::days(keep_days as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let mut removed = self.authority().purge_trash_before(&cutoff)?;

        let max_bytes = settings.trash_max_bytes();
        let rows = self.all_trash_rows()?;
        let mut total: u64 = rows.iter().map(|row| row.size).sum();
        // Appendix A: `trash.maxBytes=0` means "no capacity eviction" — only
        // `keepDays` removes entries in that case.
        if max_bytes > 0 && total > max_bytes {
            let mut oldest = rows;
            oldest.sort_by(|left, right| left.deleted_at.cmp(&right.deleted_at));
            for row in oldest {
                if total <= max_bytes {
                    break;
                }
                self.authority().delete_trash(&row.id)?;
                total = total.saturating_sub(row.size);
                removed += 1;
            }
        }
        if removed > 0 {
            watch::log_event(self, "trash.purge", json!({ "removed": removed }));
        }
        Ok(PurgeResult { removed })
    }

    /// Reconcile a set of paths reported by the OS watcher (debounced batch).
    ///
    /// While the maintenance gate is held (`§6.5` rebuild / recovery) the watcher
    /// must keep its hands off the working tree: a concurrent reconcile could
    /// restore/evidence files the maintenance task is adopting and leave drift
    /// behind for the next rebuild. Skipping is safe because the maintenance task
    /// performs its own full scan.
    pub fn reconcile_paths(&self, paths: &[String]) -> Result<ReconcileReport> {
        // `§6.8`/task 9.2 + verify C1: backup import moves/replaces whole
        // `notes/`/`secrets/` trees without per-file intents, so the watcher must
        // stay out for the **whole** import window (queued + executing, plus the
        // replace move window). Otherwise OS events from the swap are classified
        // as external drift and `drift.restore` writes the old object bytes over
        // the freshly imported tree while the command still reports success.
        if self.maintenance_active() || self.import_active() || self.replace_move_window_active() {
            return Ok(ReconcileReport::default());
        }
        // §6.7/§6.13.1/watch-drift: while a persisted pull window exists the
        // pulled bytes must never be classified as external drift (no evidence,
        // no restore). Events are dropped here; the window convergence pass
        // reconciles the affected paths from the workspace once it clears.
        if self.sync_has_window() {
            watch::log_event(
                self,
                "sync.window_events_dropped",
                json!({ "paths": paths.len() }),
            );
            return Ok(ReconcileReport::default());
        }
        if paths.is_empty() {
            return Ok(ReconcileReport::default());
        }
        let mut ctx = ReconcileContext::new(self)?;
        let candidates = self.event_candidates(paths)?;
        for relative in &candidates {
            self.classify_into(relative, &mut ctx);
        }
        // Directory events: recompute the unindexed set for the affected
        // prefixes so files deleted from an event-covered directory stop
        // counting in `index status`/health (`§6.3`, WARNING 2).
        for prefix in self.unindexed_prune_prefixes(paths) {
            if let Err(error) = self.reconcile_unindexed_prefix(&prefix) {
                self.mark_degraded("index.health_write_failed");
                watch::log_event(
                    self,
                    "index.health_write_failed",
                    json!({ "prefix": prefix, "reason": watch::short_reason(&error) }),
                );
            }
        }
        self.log_unregistered_summary(&ctx.report.unregistered);
        let drift_ts = ctx.batch.as_ref().map(|batch| batch.ts.clone());
        if let Err(error) = self.publish_incremental_health(
            &ctx.unindexed_added,
            &ctx.unindexed_removed,
            ctx.drift_added,
            drift_ts.as_deref(),
        ) {
            self.mark_degraded("index.health_write_failed");
            watch::log_event(
                self,
                "index.health_write_failed",
                json!({ "reason": watch::short_reason(&error) }),
            );
        }
        self.apply_healed_paths(&ctx);
        // Corrupt/unrestorable sites must never leave health claiming Ready.
        if !ctx.report.corrupt.is_empty() || !ctx.report.failed.is_empty() {
            self.set_lifecycle(HealthState::Degraded);
        }
        Ok(std::mem::take(&mut ctx.report))
    }

    /// Full startup reconciliation scan before `indexReady=true`.
    pub fn startup_reconcile(&self) -> Result<ReconcileReport> {
        // Same guard as `reconcile_paths` (`§6.5` + verify C1): the rebuild/import
        // owns the working tree while it runs; its own scan is authoritative.
        if self.maintenance_active() || self.import_active() || self.replace_move_window_active() {
            return Ok(ReconcileReport::default());
        }
        // Defensive: recovery converges the window before the watcher starts, so
        // this only triggers when a window appeared/reappeared; a full scan would
        // misclassify the pulled bytes as drift (§6.13.1).
        if self.sync_has_window() {
            return Ok(ReconcileReport::default());
        }
        let mut ctx = ReconcileContext::new(self)?;
        let files = self.authority().files()?;
        let mut candidates: BTreeSet<String> =
            files.iter().map(|record| record.path.clone()).collect();
        let mut scan_complete = true;
        let present = match watch::scan_managed_files(&self.data_dir) {
            Ok(present) => Some(present),
            Err(error) => {
                scan_complete = false;
                self.mark_degraded("reconcile.scan_incomplete");
                watch::log_event(
                    self,
                    "reconcile.scan_incomplete",
                    json!({ "reason": watch::short_reason(&error) }),
                );
                None
            }
        };
        let registered: HashSet<&str> = files.iter().map(|record| record.path.as_str()).collect();
        if let Some(present) = present {
            for relative in present {
                if !registered.contains(relative.as_str()) {
                    candidates.insert(relative);
                }
            }
        }
        let expected: HashMap<String, String> = files
            .iter()
            .map(|record| (record.path.clone(), record.sha256.clone()))
            .collect();
        let candidates: Vec<String> = candidates.into_iter().collect();
        let workers = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(1)
            .min(PARALLEL_RECONCILE_MAX_WORKERS);
        if workers > 1 && candidates.len() >= PARALLEL_RECONCILE_MIN_CANDIDATES {
            // Expensive read+hash work is parallel; restore/evidence/health and
            // every write still run sequentially below, in the original order.
            let intent_paths = ctx.intent_paths.clone();
            let scans = self.parallel_pre_scan(&candidates, &expected, &intent_paths, workers);
            for (relative, scan) in candidates.iter().zip(scans) {
                self.classify_prepared(relative, &scan, &mut ctx);
            }
        } else {
            for relative in &candidates {
                self.classify_into(relative, &mut ctx);
            }
        }
        self.apply_healed_paths(&ctx);
        self.log_unregistered_summary(&ctx.report.unregistered);
        if scan_complete {
            let mut unindexed = ctx.report.unregistered.clone();
            unindexed.sort();
            unindexed.dedup();
            if let Err(error) = self.publish_full_health(&unindexed) {
                self.mark_degraded("index.health_write_failed");
                watch::log_event(
                    self,
                    "index.health_write_failed",
                    json!({ "reason": watch::short_reason(&error) }),
                );
            }
        }
        let index_ready = self.index().health().state.is_ready();
        self.set_index_ready(index_ready);
        // §6.3: corrupt objects/sites that cannot be restored degrade health
        // instead of being reported as a healthy ready daemon.
        if !ctx.report.corrupt.is_empty() || !ctx.report.failed.is_empty() {
            self.set_lifecycle(HealthState::Degraded);
        }
        Ok(std::mem::take(&mut ctx.report))
    }

    // -----------------------------------------------------------------------
    // Reconciliation internals
    // -----------------------------------------------------------------------

    fn event_candidates(&self, events: &[String]) -> Result<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        let mut files_cache: Option<Vec<FileRecord>> = None;
        for raw in events {
            let Some(relative) = event_relative(self, raw) else {
                continue;
            };
            let relative = relative.trim_matches('/').to_string();
            if relative.is_empty() {
                continue;
            }
            if watch::is_managed_file(&relative) {
                out.insert(relative);
                continue;
            }
            if !watch::is_managed_prefix(&relative) {
                continue;
            }
            let abs = self.data_dir.absolute(&relative);
            if abs.is_dir() {
                match watch::scan_managed_under(&self.data_dir, &relative) {
                    Ok(found) => out.extend(found),
                    Err(_) => {
                        // Cannot enumerate the directory: fall back to the
                        // authoritative rows below it so nothing is missed.
                        let files = self.authority().files()?;
                        let prefix = format!("{relative}/");
                        for record in &files {
                            if record.path.starts_with(&prefix) {
                                out.insert(record.path.clone());
                            }
                        }
                        files_cache = Some(files);
                    }
                }
            } else {
                // Deleted file/directory event: classify the authority rows it
                // covers so they can be restored as missing.
                let prefix = format!("{relative}/");
                if files_cache.is_none() {
                    files_cache = Some(self.authority().files()?);
                }
                if let Some(files) = files_cache.as_ref() {
                    for record in files {
                        if record.path == relative || record.path.starts_with(&prefix) {
                            out.insert(record.path.clone());
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Directory-like event paths whose subtree needs an exact unindexed
    /// recomputation (file events are handled per-path by classification).
    fn unindexed_prune_prefixes(&self, events: &[String]) -> Vec<String> {
        let mut prefixes = BTreeSet::new();
        for raw in events {
            let Some(relative) = event_relative(self, raw) else {
                continue;
            };
            let relative = relative.trim_matches('/').to_string();
            if relative.is_empty()
                || !watch::is_managed_prefix(&relative)
                || watch::is_managed_file(&relative)
            {
                continue;
            }
            prefixes.insert(relative);
        }
        prefixes.into_iter().collect()
    }

    /// Read+hash every candidate in parallel and return one `PreScan` per
    /// candidate in the original order. Only files whose bytes differ from the
    /// expected authority hash keep their bytes.
    fn parallel_pre_scan(
        &self,
        candidates: &[String],
        expected: &HashMap<String, String>,
        intent_paths: &HashSet<String>,
        workers: usize,
    ) -> Vec<PreScan> {
        let data = self.data_dir.clone();
        let chunk_size = candidates.len().div_ceil(workers);
        let mut slots: Vec<Option<PreScan>> = (0..candidates.len()).map(|_| None).collect();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for (chunk_index, chunk) in candidates.chunks(chunk_size).enumerate() {
                let data = &data;
                handles.push(scope.spawn(move || {
                    let base = chunk_index * chunk_size;
                    let mut results = Vec::with_capacity(chunk.len());
                    for (offset, relative) in chunk.iter().enumerate() {
                        results.push((
                            base + offset,
                            pre_scan_one(data, relative, expected, intent_paths),
                        ));
                    }
                    results
                }));
            }
            for handle in handles {
                let results = handle.join().expect("reconcile pre-scan worker panicked");
                for (index, scan) in results {
                    slots[index] = Some(scan);
                }
            }
        });
        slots
            .into_iter()
            .map(|scan| scan.expect("pre-scan covers every candidate"))
            .collect()
    }

    /// Sequential classification of one pre-scanned candidate. This mirrors
    /// `classify_into` exactly, but reuses the bytes/hash from the parallel pass
    /// instead of reading and hashing again.
    fn classify_prepared(&self, relative: &str, scan: &PreScan, ctx: &mut ReconcileContext) {
        if !watch::is_managed_file(relative) {
            return;
        }
        ctx.report.checked += 1;
        match scan {
            PreScan::Symlink => return,
            // Matches the serial order: a symlink check wins over the intent
            // skip; an unfinished intent path is unchanged without touching data.
            PreScan::SkippedIntent => {
                ctx.report.unchanged += 1;
                return;
            }
            _ => {}
        }
        let record = match self.authority().file(relative) {
            Ok(record) => record,
            Err(error) => {
                self.fail_classification(relative, ctx, &error);
                return;
            }
        };
        let Some(record) = record else {
            match scan {
                PreScan::UnregisteredPresent => {
                    if ctx.known_unindexed.insert(relative.to_string()) {
                        ctx.unindexed_added.push(relative.to_string());
                    }
                    self.record_outcome(relative, Classification::Unregistered, ctx);
                }
                PreScan::UnregisteredAbsent => {
                    self.mark_unregistered_absent(relative, ctx);
                }
                _ => {}
            }
            return;
        };
        self.mark_unindexed_removed(relative, ctx);
        let abs = self.data_dir.absolute(relative);
        let outcome = match scan {
            PreScan::Unchanged => {
                self.mark_healed_if_pending(relative, ctx);
                Classification::Unchanged
            }
            PreScan::Changed(bytes) => self.restore_external(relative, &abs, &record, bytes, ctx),
            PreScan::Missing => self.restore_missing(relative, &abs, &record, ctx),
            PreScan::ReadFailed(reason) => Classification::Failed(format!("read_failed:{reason}")),
            PreScan::Symlink
            | PreScan::SkippedIntent
            | PreScan::UnregisteredPresent
            | PreScan::UnregisteredAbsent => Classification::Skipped,
        };
        self.record_outcome(relative, outcome, ctx);
    }

    fn classify_into(&self, relative: &str, ctx: &mut ReconcileContext) {
        if !watch::is_managed_file(relative) {
            return;
        }
        ctx.report.checked += 1;
        let abs = self.data_dir.absolute(relative);
        if let Ok(metadata) = fs::symlink_metadata(&abs) {
            // Symlinks are out of scope (§6.3).
            if metadata.file_type().is_symlink() {
                return;
            }
        }
        // Self-write suppression derived from unfinished intents: the write path
        // owns the file until the intent is cleared; the watcher re-checks the
        // hash once after the window ends.
        if ctx.intent_paths.contains(relative) {
            ctx.report.unchanged += 1;
            return;
        }
        let record = match self.authority().file(relative) {
            Ok(record) => record,
            Err(error) => {
                self.fail_classification(relative, ctx, &error);
                return;
            }
        };
        let outcome = self.classify_managed_path(relative, &abs, record.as_ref(), ctx);
        self.record_outcome(relative, outcome, ctx);
    }

    fn record_outcome(&self, relative: &str, outcome: Classification, ctx: &mut ReconcileContext) {
        match outcome {
            Classification::Skipped => {}
            Classification::Unchanged => ctx.report.unchanged += 1,
            Classification::Restored => ctx.report.restored += 1,
            Classification::MissingRestored => ctx.report.missing_restored += 1,
            Classification::Unregistered => {
                ctx.report.unregistered.push(relative.to_string());
                ctx.unindexed_added.push(relative.to_string());
            }
            Classification::Corrupt(reason) => {
                // Defense in depth: a failed/corrupt outcome must never leave the
                // path in the "healed" set (no pending cleanup / health recovery).
                ctx.healed_paths.retain(|path| path != relative);
                ctx.report.corrupt.push(relative.to_string());
                self.mark_degraded(format!("object_integrity:{relative}"));
                watch::log_event(
                    self,
                    "reconcile.corrupt",
                    json!({ "path": relative, "reason": reason }),
                );
            }
            Classification::Failed(reason) => {
                ctx.healed_paths.retain(|path| path != relative);
                ctx.report.failed.push(relative.to_string());
                watch::log_event(
                    self,
                    "reconcile.failed",
                    json!({ "path": relative, "reason": reason }),
                );
            }
        }
    }

    fn classify_managed_path(
        &self,
        relative: &str,
        abs: &Path,
        record: Option<&FileRecord>,
        ctx: &mut ReconcileContext,
    ) -> Classification {
        let Some(record) = record else {
            // Unregistered external file: never adopt or index it (§6.3).
            let exists = fs::symlink_metadata(abs)
                .map(|metadata| metadata.file_type().is_file())
                .unwrap_or(false);
            return if exists {
                if ctx.known_unindexed.insert(relative.to_string()) {
                    ctx.unindexed_added.push(relative.to_string());
                }
                Classification::Unregistered
            } else {
                // Deleted unregistered file: drop it from the health samples so
                // `unindexedCount` falls back instead of staying stale.
                if ctx.known_unindexed.remove(relative) {
                    ctx.unindexed_removed.push(relative.to_string());
                }
                Classification::Skipped
            };
        };
        // A registered path is never "unindexed".
        self.mark_unindexed_removed(relative, ctx);
        // NOTE: a pending restore is marked healed ONLY on a verified success
        // below (restore succeeded, or the bytes already equal the authority).
        // Marking it before knowing the outcome would clear the recovery intent
        // and report `health.recovered` while the restore actually failed (R4).
        match fs::read(abs) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.restore_missing(relative, abs, record, ctx)
            }
            Err(error) => Classification::Failed(format!(
                "read_failed:{}",
                watch::short_reason(&GrainError::from(error))
            )),
            Ok(bytes) => {
                if sha256_hex(&bytes) == record.sha256 {
                    // Verified: the working-tree bytes match the authority again.
                    self.mark_healed_if_pending(relative, ctx);
                    return Classification::Unchanged;
                }
                self.restore_external(relative, abs, record, &bytes, ctx)
            }
        }
    }

    /// Record one removal from the unindexed sample set (only when it was known
    /// to be counted; this keeps `unindexedCount` honest when samples are capped).
    fn mark_unindexed_removed(&self, relative: &str, ctx: &mut ReconcileContext) {
        if ctx.known_unindexed.remove(relative) {
            ctx.unindexed_removed.push(relative.to_string());
        }
    }

    /// Unregistered candidate that is no longer a regular file: drop it from the
    /// health sample set if it was previously counted.
    fn mark_unregistered_absent(&self, relative: &str, ctx: &mut ReconcileContext) {
        if ctx.known_unindexed.remove(relative) {
            ctx.unindexed_removed.push(relative.to_string());
        }
    }

    /// Note that a previously failing drift restore for `relative` now matches
    /// the authority again (restored or already correct).
    fn mark_healed_if_pending(&self, relative: &str, ctx: &mut ReconcileContext) {
        if ctx.pending_paths.contains(relative)
            && !ctx.healed_paths.iter().any(|path| path == relative)
        {
            ctx.healed_paths.push(relative.to_string());
        }
    }

    fn restore_external(
        &self,
        relative: &str,
        abs: &Path,
        record: &FileRecord,
        external: &[u8],
        ctx: &mut ReconcileContext,
    ) -> Classification {
        // Evidence first: the external version must never be lost.
        if let Err(error) = self.evidence_external(relative, external, ctx) {
            return Classification::Failed(format!(
                "evidence_failed:{}",
                watch::short_reason(&error)
            ));
        }
        match self.objects().get(&record.sha256) {
            Ok(authoritative) => match platform::atomic_write(abs, &authoritative) {
                Ok(()) => {
                    self.mark_healed_if_pending(relative, ctx);
                    watch::log_event(
                        self,
                        "drift.restored",
                        json!({
                            "path": relative,
                            "ts": ctx.batch.as_ref().map(|batch| batch.ts.clone()),
                        }),
                    );
                    Classification::Restored
                }
                Err(error) => {
                    self.record_restore_failure(relative, record, ctx, &error);
                    Classification::Failed(format!(
                        "restore_failed:{}",
                        watch::short_reason(&error)
                    ))
                }
            },
            Err(error) if error.reason() == Some("object_integrity") => {
                Classification::Corrupt(watch::short_reason(&error))
            }
            Err(error) => {
                self.record_restore_failure(relative, record, ctx, &error);
                Classification::Failed(format!(
                    "object_read_failed:{}",
                    watch::short_reason(&error)
                ))
            }
        }
    }

    fn restore_missing(
        &self,
        relative: &str,
        abs: &Path,
        record: &FileRecord,
        ctx: &mut ReconcileContext,
    ) -> Classification {
        match self.objects().get(&record.sha256) {
            Ok(authoritative) => match platform::atomic_write(abs, &authoritative) {
                Ok(()) => {
                    self.mark_healed_if_pending(relative, ctx);
                    watch::log_event(self, "drift.missing_restored", json!({ "path": relative }));
                    Classification::MissingRestored
                }
                Err(error) => {
                    self.record_restore_failure(relative, record, ctx, &error);
                    Classification::Failed(format!(
                        "restore_failed:{}",
                        watch::short_reason(&error)
                    ))
                }
            },
            Err(error) if error.reason() == Some("object_integrity") => {
                Classification::Corrupt(watch::short_reason(&error))
            }
            Err(error) => {
                self.record_restore_failure(relative, record, ctx, &error);
                Classification::Failed(format!(
                    "object_read_failed:{}",
                    watch::short_reason(&error)
                ))
            }
        }
    }

    fn evidence_external(
        &self,
        relative: &str,
        bytes: &[u8],
        ctx: &mut ReconcileContext,
    ) -> Result<()> {
        let batch = match ctx.batch.as_ref() {
            Some(batch) => batch,
            None => {
                ctx.batch = Some(drift::new_batch(&self.data_dir)?);
                ctx.batch.as_ref().expect("batch initialized above")
            }
        };
        drift::store_evidence(batch, relative, bytes)?;
        ctx.drift_added += 1;
        Ok(())
    }

    fn record_restore_failure(
        &self,
        relative: &str,
        record: &FileRecord,
        ctx: &ReconcileContext,
        error: &GrainError,
    ) {
        let evidence_ts = ctx.batch.as_ref().map(|batch| batch.ts.clone());
        if let Err(meta_error) = drift::record_pending_restore(
            self.authority(),
            relative,
            &record.sha256,
            evidence_ts.as_deref(),
            &watch::short_reason(error),
        ) {
            self.mark_degraded("drift.pending_meta_failed");
            watch::log_event(
                self,
                "drift.pending_meta_failed",
                json!({ "reason": watch::short_reason(&meta_error) }),
            );
        }
        self.mark_degraded(format!("drift_restore_failed:{relative}"));
        watch::log_event(
            self,
            "drift.restore_failed",
            json!({ "path": relative, "reason": watch::short_reason(error) }),
        );
    }

    fn fail_classification(&self, relative: &str, ctx: &mut ReconcileContext, error: &GrainError) {
        ctx.report.failed.push(relative.to_string());
        self.mark_degraded("reconcile.authority_error");
        watch::log_event(
            self,
            "reconcile.failed",
            json!({ "path": relative, "reason": watch::short_reason(error) }),
        );
    }

    /// Emit one aggregated `reconcile.unregistered` event per scan.
    ///
    /// A full scan of a large repository can find thousands of unregistered
    /// files; one log line per path drowned `daemon.log` (and its rotation)
    /// without adding information. Report the full `count` plus a bounded
    /// sample; `health.pending`/`unindexed` samples keep their own cap.
    fn log_unregistered_summary(&self, unregistered: &[String]) {
        if unregistered.is_empty() {
            return;
        }
        let samples: Vec<&str> = unregistered
            .iter()
            .take(UNREGISTERED_LOG_SAMPLE_LIMIT)
            .map(String::as_str)
            .collect();
        watch::log_event(
            self,
            "reconcile.unregistered",
            json!({ "count": unregistered.len(), "samples": samples }),
        );
    }

    // -----------------------------------------------------------------------
    // Index health publishing
    // -----------------------------------------------------------------------

    fn publish_full_health(&self, unindexed: &[String]) -> Result<()> {
        let scan = drift::scan_evidence(&self.data_dir);
        let mut health = self.index().health();
        health.unindexed_count = unindexed.len();
        health.unindexed = unindexed.iter().take(HEALTH_SAMPLE_CAP).cloned().collect();
        health.drift_count = scan.total_paths();
        health.drift_last_at = scan.items.first().map(|item| item.ts.clone());
        health.updated_at = now_rfc3339();
        self.index().save_health(&health)
    }

    fn publish_incremental_health(
        &self,
        added: &[String],
        removed: &[String],
        drift_added: usize,
        drift_ts: Option<&str>,
    ) -> Result<()> {
        if added.is_empty() && removed.is_empty() && drift_added == 0 {
            return Ok(());
        }
        let mut health = self.index().health();
        let mut changed = false;
        for relative in added {
            if health.unindexed.iter().any(|path| path == relative) {
                continue;
            }
            if health.unindexed.len() < HEALTH_SAMPLE_CAP {
                health.unindexed.push(relative.clone());
            }
            health.unindexed_count = health.unindexed_count.saturating_add(1);
            changed = true;
        }
        for relative in removed {
            if let Some(position) = health.unindexed.iter().position(|path| path == relative) {
                health.unindexed.remove(position);
                health.unindexed_count = health.unindexed_count.saturating_sub(1);
                changed = true;
            } else if health.unindexed_count > health.unindexed.len() {
                health.unindexed_count = health.unindexed_count.saturating_sub(1);
                changed = true;
            }
        }
        if drift_added > 0 {
            health.drift_count = health.drift_count.saturating_add(drift_added);
            if let Some(ts) = drift_ts {
                health.drift_last_at = Some(ts.to_string());
            }
            changed = true;
        }
        if changed {
            health.updated_at = now_rfc3339();
            self.index().save_health(&health)?;
        }
        Ok(())
    }

    /// Recompute the exact unindexed set for one event-covered directory prefix
    /// (`§6.3` health freshness): deleted unregistered files must stop counting,
    /// unlike a pure incremental add/remove bookkeeping which cannot see files
    /// that were never in a sample.
    fn reconcile_unindexed_prefix(&self, prefix: &str) -> Result<()> {
        let normalized = prefix.trim_matches('/');
        if normalized.is_empty() || !watch::is_managed_prefix(normalized) {
            return Ok(());
        }
        let present = watch::scan_managed_under(&self.data_dir, normalized)?;
        let registered: HashSet<String> = self
            .authority()
            .files_under(normalized)?
            .into_iter()
            .map(|record| record.path)
            .collect();
        let mut exact: Vec<String> = present
            .into_iter()
            .filter(|path| !registered.contains(path))
            .collect();
        exact.sort();
        exact.dedup();

        let mut health = self.index().health();
        let prefix_with_sep = format!("{normalized}/");
        let before = health.unindexed.len();
        health
            .unindexed
            .retain(|path| path != normalized && !path.starts_with(&prefix_with_sep));
        let removed = before - health.unindexed.len();
        if removed > 0 {
            health.unindexed_count = health.unindexed_count.saturating_sub(removed);
        }
        for path in exact {
            if health.unindexed.contains(&path) {
                continue;
            }
            if health.unindexed.len() < HEALTH_SAMPLE_CAP {
                health.unindexed.push(path);
            }
            health.unindexed_count = health.unindexed_count.saturating_add(1);
        }
        health.updated_at = now_rfc3339();
        self.index().save_health(&health)
    }

    fn refresh_drift_count(&self) {
        let scan = drift::scan_evidence(&self.data_dir);
        let count = scan.total_paths();
        let last_at = scan.items.first().map(|item| item.ts.clone());
        let mut health = self.index().health();
        if health.drift_count != count || health.drift_last_at != last_at {
            health.drift_count = count;
            health.drift_last_at = last_at;
            health.updated_at = now_rfc3339();
            if let Err(error) = self.index().save_health(&health) {
                watch::log_event(
                    self,
                    "index.health_write_failed",
                    json!({ "reason": watch::short_reason(&error) }),
                );
            }
        }
    }

    /// Clear durable pending-restore records for paths that a later reconcile
    /// proved healthy again, then clear the drift-only degraded condition.
    fn apply_healed_paths(&self, ctx: &ReconcileContext) {
        if ctx.healed_paths.is_empty() {
            return;
        }
        match drift::remove_pending_restores(self.authority(), &ctx.healed_paths) {
            Ok(removed) => {
                if removed > 0 {
                    watch::log_event(
                        self,
                        "drift.pending_cleared",
                        json!({ "count": removed, "paths": ctx.healed_paths }),
                    );
                }
                // Only an empty pending queue proves the drift failure class is
                // fully repaired; unrelated pending paths keep health degraded.
                if self.has_no_pending_drift_restores() {
                    self.heal_drift_health_if_clean();
                }
            }
            Err(error) => {
                self.mark_degraded("drift.pending_meta_failed");
                watch::log_event(
                    self,
                    "drift.pending_meta_failed",
                    json!({ "reason": watch::short_reason(&error) }),
                );
            }
        }
    }

    /// True when no durable drift-restore record is waiting for a retry.
    pub(crate) fn has_no_pending_drift_restores(&self) -> bool {
        drift::pending_restores(self.authority())
            .map(|pending| pending.is_empty())
            .unwrap_or(false)
    }

    /// Leave the degraded health state once every remaining reason was caused by
    /// a drift restore failure that has since been repaired. Explicit repair
    /// paths only (recovery/reconcile success); unrelated degradation is kept.
    pub(crate) fn heal_drift_health_if_clean(&self) -> bool {
        let reasons = self.degraded_reasons();
        if reasons.is_empty()
            || !reasons
                .iter()
                .all(|reason| is_drift_degradation_reason(reason))
        {
            return false;
        }
        let was_degraded = self.lifecycle() == HealthState::Degraded;
        self.clear_degraded();
        if was_degraded {
            // `clear_degraded` moves a degraded lifecycle to starting; this is an
            // explicit repair pass, so restore readiness for the running daemon.
            self.mark_ready();
        }
        watch::log_event(self, "health.recovered", json!({ "reasons": reasons }));
        true
    }

    // -----------------------------------------------------------------------
    // Small helpers
    // -----------------------------------------------------------------------

    fn all_trash_rows(&self) -> Result<Vec<TrashRecord>> {
        let mut rows = Vec::new();
        let mut offset = 0usize;
        for _ in 0..100 {
            let (page, total) = self.authority().list_trash(1000, offset)?;
            offset += page.len();
            rows.extend(page);
            if offset >= total || rows.len() >= total {
                break;
            }
        }
        Ok(rows)
    }

    fn index_document(&self, relative: &str, bytes: &[u8]) -> Result<()> {
        let doc = crate::search::index_doc_for(relative, bytes, self.settings())?;
        self.index().upsert_document(&doc)?;
        self.index().commit_and_reload()
    }
}

fn domain_of(relative: &str) -> Domain {
    if relative.starts_with("secrets/") {
        Domain::Secrets
    } else {
        Domain::Notes
    }
}

/// Degraded reasons that a successful drift restore/recovery can repair on its
/// own; anything else keeps the daemon degraded.
fn is_drift_degradation_reason(reason: &str) -> bool {
    reason == "drift.restore_pending"
        || reason == "drift.pending_meta_failed"
        || reason.starts_with("drift_restore_failed:")
}

fn event_relative(engine: &Engine, raw: &str) -> Option<String> {
    let path = Path::new(raw);
    if path.is_absolute() {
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
    } else {
        normalize_relative(raw).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::IntentRecord;
    use crate::config::Settings;
    use crate::layout::DataDir;
    use crate::types::Domain;
    use tempfile::tempdir;

    const NOTE_A: &str = "---\ntitle: A\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody a\n";
    const NOTE_B: &str = "---\ntitle: B\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody b\n";
    /// External note carrying the original case: filters MUST be normalized while
    /// the display text stays as written.
    const NOTE_EXTERNAL_UPPER: &str = "---\ntitle: 外部标题\nproject: GRAIN\ntags: [Rust, TANTIVY]\nkeywords: [Connection Pool Leak, 连接耗尽]\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody b\n";

    fn harness() -> (tempfile::TempDir, Engine) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        crate::recovery::repair_index(&engine).expect("build empty index generation");
        (dir, engine)
    }

    fn register(engine: &Engine, relative: &str, bytes: &[u8]) -> String {
        let sha = engine.objects().put(bytes).unwrap();
        engine
            .authority()
            .upsert_file(&FileRecord {
                path: relative.to_string(),
                domain: domain_of(relative),
                sha256: sha.clone(),
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: now_rfc3339(),
            })
            .unwrap();
        let path = engine.data_dir().absolute(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        sha
    }

    fn worktree_bytes(engine: &Engine, relative: &str) -> Vec<u8> {
        fs::read(engine.data_dir().absolute(relative)).unwrap()
    }

    fn log_events(engine: &Engine, event: &str) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(engine.data_dir().daemon_log_path()).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| value.get("event").and_then(|name| name.as_str()) == Some(event))
            .collect()
    }

    fn object_file_count(engine: &Engine) -> usize {
        let mut stack = vec![engine.objects().root().to_path_buf()];
        let mut count = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if metadata.is_dir() {
                    stack.push(entry.path());
                } else {
                    count += 1;
                }
            }
        }
        count
    }

    /// Persist settings key/values for the opened engine (no Engine restart).
    fn set_settings(engine: &Engine, pairs: &[(&str, serde_json::Value)]) {
        let path = engine.data_dir().settings_path();
        let mut settings = Settings::load(&path).unwrap_or_else(|_| Settings::new());
        for (key, value) in pairs {
            settings.set(key, value.clone()).unwrap();
        }
        settings.save(&path).unwrap();
    }

    /// Persist a `storage.minFreeBytes` threshold for the opened engine (the
    /// write pre-check reads the effective settings, not the startup snapshot).
    fn set_min_free_bytes(engine: &Engine, bytes: u64) {
        set_settings(
            engine,
            &[("storage.minFreeBytes", serde_json::json!(bytes))],
        );
    }

    #[test]
    fn unregistered_logs_are_aggregated_per_scan() {
        // Regression (Linux watcher flood): a full scan of 50k notes produced
        // one `reconcile.unregistered` line per path. Each scan must log at most
        // one aggregated event with the full count and a bounded sample.
        let (_dir, engine) = harness();
        let paths: Vec<String> = (0..50)
            .map(|index| format!("notes/grain/unregistered-{index}.md"))
            .collect();
        for relative in &paths {
            let absolute = engine.data_dir().absolute(relative);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(&absolute, NOTE_A.as_bytes()).unwrap();
        }

        let report = engine.startup_reconcile().unwrap();
        assert_eq!(report.unregistered.len(), 50);
        let events = log_events(&engine, "reconcile.unregistered");
        assert_eq!(events.len(), 1, "one aggregated event per full scan");
        assert_eq!(events[0]["count"], 50);
        assert_eq!(
            events[0]["samples"].as_array().unwrap().len(),
            UNREGISTERED_LOG_SAMPLE_LIMIT
        );

        // A watcher-batch reconcile aggregates the same way (one more event).
        let report = engine.reconcile_paths(&paths).unwrap();
        assert_eq!(report.unregistered.len(), 50);
        let events = log_events(&engine, "reconcile.unregistered");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["count"], 50);
    }

    #[test]
    fn reconcile_fast_scan_classifies_and_restores_external_changes() {
        let (_dir, engine) = harness();
        let sha = register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());

        // unchanged
        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.checked, 1);
        assert_eq!(report.unchanged, 1);
        assert_eq!(report.restored, 0);

        // external modification: evidenced first, then authoritative bytes restored
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(report.corrupt.len(), 0);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_A.as_bytes()
        );

        let evidence = engine.drift_list(10, 0).unwrap();
        assert_eq!(evidence.total, 1);
        let shown = engine.drift_show(&evidence.items[0].ts).unwrap();
        assert_eq!(shown.items.len(), 1);
        assert_eq!(shown.items[0].path, "notes/grain/a.md");
        assert_eq!(shown.items[0].bytes, NOTE_B.len() as u64);
        assert_eq!(
            drift::read_evidence(engine.data_dir(), &evidence.items[0].ts, "notes/grain/a.md")
                .unwrap(),
            NOTE_B.as_bytes()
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
    }

    /// Verify C1: the watcher must stay out for the whole backup-import window
    /// (`import_active` covers queued+executing; `replace_move_window` covers the
    /// directory swap) and never evidence/restore the import's bytes as drift.
    #[test]
    fn reconcile_skips_the_whole_import_window() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        // Simulate the replace move window: disk now holds package bytes while
        // the authority rows still describe the old tree.
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        let paths = ["notes/grain/a.md".to_string()];

        engine.set_import_active(true);
        let report = engine.reconcile_paths(&paths).unwrap();
        assert_eq!(report.checked, 0, "watcher must not scan during import");
        let report = engine.startup_reconcile().unwrap();
        assert_eq!(report.checked, 0, "full scan must not run during import");
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes(),
            "the import bytes must not be drift-restored"
        );
        assert_eq!(
            engine.drift_list(10, 0).unwrap().total,
            0,
            "no drift evidence may be produced during import"
        );
        engine.set_import_active(false);

        engine.set_replace_move_window(true);
        let report = engine.reconcile_paths(&paths).unwrap();
        assert_eq!(report.checked, 0, "move window also stops the watcher");
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 0);
        engine.set_replace_move_window(false);

        // After the window the watcher works normally again (drift restored).
        let report = engine.reconcile_paths(&paths).unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_A.as_bytes()
        );
    }

    #[test]
    fn reconcile_restores_missing_files_and_reports_unregistered_ones() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/missing.md", NOTE_A.as_bytes());
        fs::remove_file(engine.data_dir().absolute("notes/grain/missing.md")).unwrap();
        fs::write(
            engine.data_dir().absolute("notes/grain/extra.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();

        let report = engine
            .reconcile_paths(&[
                "notes/grain/missing.md".to_string(),
                "notes/grain/extra.md".to_string(),
            ])
            .unwrap();
        assert_eq!(report.missing_restored, 1);
        assert_eq!(
            report.unregistered,
            vec!["notes/grain/extra.md".to_string()]
        );
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/missing.md"),
            NOTE_A.as_bytes()
        );
        // Unregistered files are not adopted.
        assert!(engine
            .authority()
            .file("notes/grain/extra.md")
            .unwrap()
            .is_none());
        let health = engine.index().health();
        assert!(health
            .unindexed
            .contains(&"notes/grain/extra.md".to_string()));
    }

    #[test]
    fn corrupt_object_refuses_restore_and_degrades() {
        let (_dir, engine) = harness();
        let sha = register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::remove_file(engine.objects().root().join(&sha[..2]).join(&sha)).unwrap();
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();

        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.corrupt, vec!["notes/grain/a.md".to_string()]);
        assert!(report.failed.is_empty());
        // The external bytes stay untouched: never overwrite without proof.
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );
        assert!(engine.is_degraded());
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(engine
            .degraded_reasons()
            .iter()
            .any(|reason| reason == "object_integrity:notes/grain/a.md"));

        // A present-but-hash-mismatched object is corrupt too (not just missing).
        let object_path = engine.objects().root().join(&sha[..2]).join(&sha);
        fs::write(&object_path, b"corrupted object bytes").unwrap();
        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.corrupt, vec!["notes/grain/a.md".to_string()]);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );
    }

    #[test]
    fn self_write_intent_suppresses_drift_then_rechecks() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        // A write intent owns this path while in flight.
        let new_sha = sha256_hex(NOTE_B.as_bytes());
        let now = now_rfc3339();
        let intent = IntentRecord {
            id: format!("test-{}", crate::authority::new_id()),
            kind: intent_kind::WRITE.to_string(),
            source: intent_source::OBJECT.to_string(),
            path: "notes/grain/a.md".to_string(),
            target_path: None,
            new_sha256: Some(new_sha),
            old_sha256: None,
            written_by: "ai".to_string(),
            state: intent_state::PREPARED.to_string(),
            reason: None,
            created_at: now.clone(),
            updated_at: now,
        };
        engine.authority().insert_intent(&intent).unwrap();
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();

        let suppressed = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(suppressed.unchanged, 1);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );

        // After the intent disappears the next pass re-checks the hash and
        // restores the authoritative bytes (the recheck contract).
        engine.authority().delete_intent(&intent.id).unwrap();
        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_A.as_bytes()
        );
    }

    #[test]
    fn startup_reconcile_scans_authority_and_working_tree() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        register(&engine, "notes/grain/b.md", NOTE_B.as_bytes());
        fs::write(engine.data_dir().absolute("notes/grain/a.md"), b"modified").unwrap();
        fs::write(engine.data_dir().absolute("notes/grain/c.md"), b"extra").unwrap();

        let report = engine.startup_reconcile().unwrap();
        assert_eq!(report.checked, 3);
        assert_eq!(report.restored, 1);
        assert_eq!(report.unregistered, vec!["notes/grain/c.md".to_string()]);
        assert!(report.failed.is_empty() && report.corrupt.is_empty());
        let health = engine.index().health();
        assert_eq!(health.unindexed_count, 1);
        assert_eq!(health.drift_count, 1);
        assert!(!engine.is_degraded());
    }

    #[test]
    fn startup_reconcile_parallel_path_preserves_serial_semantics() {
        // >256 candidates exercise the parallel pre-scan; the mixed tree still
        // has to produce exactly the serial counts/order/restores.
        let (_dir, engine) = harness();
        for index in 0..260 {
            let relative = format!("notes/grain/parallel-{index:03}.md");
            let bytes = format!(
                "---\ntitle: N{index}\nproject: grain\nkeywords: []\n---\n\nbody {index}\n"
            );
            register(&engine, &relative, bytes.as_bytes());
        }
        let modified = "notes/grain/parallel-005.md";
        let missing = "notes/grain/parallel-010.md";
        fs::write(engine.data_dir().absolute(modified), b"external change").unwrap();
        fs::remove_file(engine.data_dir().absolute(missing)).unwrap();
        fs::write(
            engine.data_dir().absolute("notes/grain/unregistered.md"),
            b"x",
        )
        .unwrap();

        let report = engine.startup_reconcile().unwrap();
        assert_eq!(report.checked, 261);
        assert_eq!(report.restored, 1);
        assert_eq!(report.missing_restored, 1);
        assert_eq!(report.unchanged, 258);
        assert_eq!(
            report.unregistered,
            vec!["notes/grain/unregistered.md".to_string()]
        );
        assert!(report.failed.is_empty() && report.corrupt.is_empty());
        assert_eq!(
            worktree_bytes(&engine, modified),
            b"---\ntitle: N5\nproject: grain\nkeywords: []\n---\n\nbody 5\n".to_vec()
        );
        assert_eq!(
            worktree_bytes(&engine, missing),
            b"---\ntitle: N10\nproject: grain\nkeywords: []\n---\n\nbody 10\n".to_vec()
        );
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/unregistered.md"),
            b"x",
            "unregistered files must never be adopted or rewritten"
        );
        let health = engine.index().health();
        assert_eq!(health.unindexed_count, 1);
        assert_eq!(health.drift_count, 1);
        assert!(!engine.is_degraded());
    }

    #[test]
    fn drift_restore_conflicts_when_target_exists_and_writes_when_absent() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        let evidence = engine.drift_list(10, 0).unwrap();
        let ts = evidence.items[0].ts.clone();

        // Target exists -> E_CONFLICT, no overwrite.
        let error = engine.drift_restore(&ts, "notes/grain/a.md").unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_A.as_bytes()
        );

        // Remove the target: the evidenced external version can be restored.
        fs::remove_file(engine.data_dir().absolute("notes/grain/a.md")).unwrap();
        engine.drift_restore(&ts, "notes/grain/a.md").unwrap();
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );
        let record = engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .unwrap();
        assert_eq!(record.sha256, sha256_hex(NOTE_B.as_bytes()));
        assert_eq!(record.written_by, "accept-external");
        assert!(engine.authority().intents().unwrap().is_empty());
    }

    /// `p2-disk-quota` W-2: `drift restore` is a content write and must run the
    /// same `storage.minFreeBytes` pre-check as `trash restore`.
    #[test]
    fn drift_restore_respects_the_write_space_precheck() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        let ts = engine.drift_list(10, 0).unwrap().items[0].ts.clone();
        // Remove the target so the restore would otherwise succeed.
        fs::remove_file(engine.data_dir().absolute("notes/grain/a.md")).unwrap();

        let files_before = engine.authority().files().unwrap().len();
        let intents_before = engine.authority().intents().unwrap().len();
        let objects_before = object_file_count(&engine);
        set_min_free_bytes(&engine, 1024 * 1024 * 1024 * 1024);

        let error = engine.drift_restore(&ts, "notes/grain/a.md").unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(error.reason(), Some("disk_full"));
        assert!(
            !engine.data_dir().absolute("notes/grain/a.md").exists(),
            "rejected drift restore must not write the note file"
        );
        assert_eq!(engine.authority().files().unwrap().len(), files_before);
        assert_eq!(engine.authority().intents().unwrap().len(), intents_before);
        assert_eq!(object_file_count(&engine), objects_before);
        // Reads keep working from the authoritative object.
        assert!(engine
            .get_note("notes/grain/a.md")
            .unwrap()
            .body
            .contains("body a"));
        println!(
            "DISK_QUOTA_EVIDENCE drift_restore code={} reason={} noteFile={} files={} intents={} objects={}",
            error.code.as_str(),
            error.reason().unwrap_or("<none>"),
            engine.data_dir().absolute("notes/grain/a.md").exists(),
            engine.authority().files().unwrap().len(),
            engine.authority().intents().unwrap().len(),
            object_file_count(&engine),
        );

        // Zero disables the check: the same restore succeeds.
        set_min_free_bytes(&engine, 0);
        engine.drift_restore(&ts, "notes/grain/a.md").unwrap();
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );
        assert_eq!(
            engine
                .authority()
                .file("notes/grain/a.md")
                .unwrap()
                .unwrap()
                .sha256,
            sha256_hex(NOTE_B.as_bytes())
        );
    }

    #[test]
    fn drift_purge_retention_and_list_pagination() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 1);

        // Pagination past the end is empty, not an error.
        let page = engine.drift_list(10, 5).unwrap();
        assert_eq!(page.total, 1);
        assert!(page.items.is_empty());

        // Default retention keeps fresh evidence.
        assert_eq!(engine.drift_purge(None).unwrap().removed, 0);
        // --older-than 0 evicts everything.
        assert_eq!(engine.drift_purge(Some(0)).unwrap().removed, 1);
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 0);
        assert_eq!(engine.index().health().drift_count, 0);
    }

    /// W-2 (round 3): `settings set` only writes the file; purge must read the
    /// effective settings so a same-process `doctor` suggestion and an actual
    /// `grain trash purge`/`grain drift purge` use the same limits. Explicit
    /// `--older-than 0` still evicts everything.
    #[test]
    fn purge_uses_effective_settings_without_engine_restart() {
        let (_dir, engine) = harness();
        let store = |title: &str| {
            engine
                .store_note(crate::types::StoreInput {
                    title: title.to_string(),
                    project: "grain".to_string(),
                    keywords: vec!["demo".to_string()],
                    body: "body".to_string(),
                    ..Default::default()
                })
                .unwrap()
                .path
        };
        let evidence = |stamp: &str| {
            let path = engine
                .data_dir()
                .drift_dir()
                .join(stamp)
                .join("notes")
                .join("a.md");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, NOTE_B.as_bytes()).unwrap();
        };

        let first = store("purge-first");
        engine.delete_note(&first).unwrap();
        assert_eq!(engine.authority().trash_count().unwrap(), 1);
        evidence("20260101T000000Z");

        // Persist small limits WITHOUT reopening the Engine; purge must see them.
        set_settings(
            &engine,
            &[
                ("trash.maxBytes", serde_json::json!(1)),
                ("drift.maxBytes", serde_json::json!(1)),
            ],
        );
        assert!(
            engine.trash_purge(None).unwrap().removed >= 1,
            "trash purge must use the effective trash.maxBytes"
        );
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
        assert!(
            engine.drift_purge(None).unwrap().removed >= 1,
            "drift purge must use the effective drift.maxBytes"
        );
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 0);

        // Explicit `--older-than 0` keeps its documented "evict everything" win.
        let second = store("purge-second");
        engine.delete_note(&second).unwrap();
        evidence("20260102T000000Z");
        assert_eq!(engine.trash_purge(Some(0)).unwrap().removed, 1);
        assert_eq!(engine.drift_purge(Some(0)).unwrap().removed, 1);
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 0);
    }

    #[test]
    fn trash_purge_respects_age_and_capacity() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let mut settings = Settings::new();
        settings
            .set("trash.maxBytes", serde_json::json!(50))
            .unwrap();
        settings
            .set("trash.keepDays", serde_json::json!(30))
            .unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();

        for (id, size) in [("t1", 60u64), ("t2", 60u64)] {
            engine
                .authority()
                .register_trash(&TrashRecord {
                    id: id.to_string(),
                    path: format!("notes/grain/{id}.md"),
                    domain: Domain::Notes,
                    sha256: sha256_hex(id.as_bytes()),
                    size,
                    deleted_at: now_rfc3339(),
                    written_by: None,
                    reason: Some("user_delete".to_string()),
                })
                .unwrap();
        }
        // Capacity policy evicts the oldest entries first.
        let result = engine.trash_purge(None).unwrap();
        assert_eq!(result.removed, 2);
        assert_eq!(engine.authority().trash_count().unwrap(), 0);

        engine
            .authority()
            .register_trash(&TrashRecord {
                id: "t3".to_string(),
                path: "notes/grain/t3.md".to_string(),
                domain: Domain::Notes,
                sha256: sha256_hex(b"t3"),
                size: 10,
                deleted_at: "2020-01-01T00:00:00.000Z".to_string(),
                written_by: None,
                reason: Some("user_delete".to_string()),
            })
            .unwrap();
        // Age policy with --older-than 0 also evicts fresh entries.
        assert_eq!(engine.trash_purge(Some(0)).unwrap().removed, 1);
        assert_eq!(engine.authority().trash_count().unwrap(), 0);
    }

    #[test]
    fn trash_max_bytes_zero_disables_capacity_eviction() {
        // Appendix A: `trash.maxBytes=0` means "only keepDays applies"; it must
        // NOT be treated as "zero capacity -> evict everything".
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let mut settings = Settings::new();
        settings
            .set("trash.maxBytes", serde_json::json!(0))
            .unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();

        for (id, size) in [("zero-1", 60u64), ("zero-2", 60u64)] {
            engine
                .authority()
                .register_trash(&TrashRecord {
                    id: id.to_string(),
                    path: format!("notes/grain/{id}.md"),
                    domain: Domain::Notes,
                    sha256: sha256_hex(id.as_bytes()),
                    size,
                    deleted_at: now_rfc3339(),
                    written_by: None,
                    reason: Some("user_delete".to_string()),
                })
                .unwrap();
        }
        assert_eq!(engine.trash_purge(None).unwrap().removed, 0);
        assert_eq!(engine.authority().trash_count().unwrap(), 2);

        // Age policy still works with the capacity check disabled.
        engine
            .authority()
            .register_trash(&TrashRecord {
                id: "zero-old".to_string(),
                path: "notes/grain/zero-old.md".to_string(),
                domain: Domain::Notes,
                sha256: sha256_hex(b"zero-old"),
                size: 10,
                deleted_at: "2020-01-01T00:00:00.000Z".to_string(),
                written_by: None,
                reason: Some("user_delete".to_string()),
            })
            .unwrap();
        assert_eq!(engine.trash_purge(None).unwrap().removed, 1);
        assert_eq!(engine.authority().trash_count().unwrap(), 2);
    }

    #[test]
    fn drift_restore_indexes_normalized_project_and_tags() {
        // Drift-restore path: the evidenced external bytes are written back and
        // indexed; the index doc must carry the normalized filter values.
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_EXTERNAL_UPPER.as_bytes(),
        )
        .unwrap();
        engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        let evidence = engine.drift_list(10, 0).unwrap();
        let ts = evidence.items[0].ts.clone();

        fs::remove_file(engine.data_dir().absolute("notes/grain/a.md")).unwrap();
        engine.drift_restore(&ts, "notes/grain/a.md").unwrap();
        let record = engine
            .authority()
            .file("notes/grain/a.md")
            .unwrap()
            .unwrap();
        assert_eq!(record.written_by, "accept-external");
        assert!(engine.authority().intents().unwrap().is_empty());

        let list = engine
            .list_notes(&crate::types::ListQuery {
                project: Some("grain".to_string()),
                tags: vec!["rust".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list.total, 1, "drift-restored note must match filters");
        assert_eq!(list.notes[0].project, "grain");
        assert_eq!(
            list.notes[0].tags,
            vec!["rust".to_string(), "tantivy".to_string()]
        );
    }

    #[test]
    fn recovery_index_repair_normalizes_project_and_tags() {
        // Recovery补索引 path: repair_index builds missing docs through the same
        // `index_doc_for`, so filter values are normalized there too.
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_EXTERNAL_UPPER.as_bytes());
        let repaired = crate::recovery::repair_index(&engine).unwrap();
        assert_eq!(repaired, 1);
        let list = engine
            .list_notes(&crate::types::ListQuery {
                project: Some("grain".to_string()),
                tags: vec!["RUST".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.notes[0].project, "grain");
    }

    #[test]
    fn reconcile_is_skipped_while_the_maintenance_gate_is_held() {
        // Regression (watch/rebuild race): a watcher pass running while
        // `rebuild_index --accept-external` holds the maintenance gate must not
        // restore/evidence working-tree files, otherwise the next rebuild sees
        // drift again and fails with E_CONFLICT.
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        engine.set_maintenance(true);

        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report, ReconcileReport::default());
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes(),
            "a skipped reconcile must not restore the authoritative bytes"
        );
        let full = engine.startup_reconcile().unwrap();
        assert_eq!(full, ReconcileReport::default());
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_B.as_bytes()
        );
        assert_eq!(engine.drift_list(10, 0).unwrap().total, 0);

        // Once the gate is released the normal drift handling resumes.
        engine.set_maintenance(false);
        let report = engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(
            worktree_bytes(&engine, "notes/grain/a.md"),
            NOTE_A.as_bytes()
        );
    }

    // ------------------------------------------------------------------
    // Health freshness / drift pending self-heal
    // ------------------------------------------------------------------

    fn issue_codes(report: &crate::types::DoctorReport) -> Vec<&str> {
        report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect()
    }

    #[test]
    fn unregistered_count_falls_after_file_and_directory_deletion() {
        let (_dir, engine) = harness();
        let root = engine.data_dir().notes_dir().join("proj/deep");
        fs::create_dir_all(&root).unwrap();
        let first = "notes/proj/deep/a.md".to_string();
        let second = "notes/proj/deep/b.md".to_string();
        fs::write(engine.data_dir().absolute(&first), NOTE_A.as_bytes()).unwrap();
        fs::write(engine.data_dir().absolute(&second), NOTE_A.as_bytes()).unwrap();

        let report = engine
            .reconcile_paths(&[first.clone(), second.clone()])
            .unwrap();
        assert_eq!(report.unregistered.len(), 2);
        let health = engine.index().health();
        assert_eq!(health.unindexed_count, 2);
        assert!(health.unindexed.contains(&first));

        // Deleting one unregistered file must drop it from health right away
        // (previously it stayed counted until the 600s full scan/restart).
        fs::remove_file(engine.data_dir().absolute(&first)).unwrap();
        let report = engine
            .reconcile_paths(std::slice::from_ref(&first))
            .unwrap();
        assert!(report.unregistered.is_empty());
        let health = engine.index().health();
        assert_eq!(health.unindexed_count, 1, "health: {health:?}");
        assert!(!health.unindexed.contains(&first));

        // Removing a whole unregistered directory is an event-covered prefix:
        // the affected subtree is recomputed exactly and drops to zero.
        fs::remove_dir_all(engine.data_dir().notes_dir().join("proj")).unwrap();
        let report = engine
            .reconcile_paths(&["notes/proj/deep".to_string()])
            .unwrap();
        assert!(report.unregistered.is_empty());
        let health = engine.index().health();
        assert_eq!(health.unindexed_count, 0, "health: {health:?}");
        assert!(health.unindexed.is_empty());
    }

    #[test]
    fn drift_pending_self_heals_and_health_recovers() {
        let (_dir, engine) = harness();
        let sha = register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        let path = "notes/grain/a.md".to_string();
        watch::drift::record_pending_restore(
            engine.authority(),
            &path,
            &sha,
            Some("20261205T000000Z"),
            "sharing_violation",
        )
        .unwrap();
        engine.mark_degraded(format!("drift_restore_failed:{path}"));
        engine.set_lifecycle(HealthState::Degraded);
        assert!(engine.is_degraded());

        // The file already matches the authority again (e.g. the holding handle
        // was released): the next reconcile keeps the bytes and clears pending.
        let report = engine.reconcile_paths(std::slice::from_ref(&path)).unwrap();
        assert_eq!(report.unchanged, 1);
        assert!(
            watch::drift::pending_restores(engine.authority())
                .unwrap()
                .is_empty(),
            "a self-healed path must not keep a pending restore record"
        );
        assert!(
            engine.degraded_reasons().is_empty(),
            "drift-only degradation must clear after the repair: {:?}",
            engine.degraded_reasons()
        );
        assert!(!engine.is_degraded());
        assert!(engine.health().ready);

        let doctor = engine.doctor_check(false, false, false).unwrap();
        let codes = issue_codes(&doctor);
        assert!(
            !codes.contains(&"drift_restore_pending"),
            "codes: {codes:?}"
        );
        assert!(!codes.contains(&"degraded"), "codes: {codes:?}");
    }

    #[test]
    fn drift_last_at_tracks_evidence_and_resets_on_purge() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/a.md", NOTE_A.as_bytes());
        fs::write(
            engine.data_dir().absolute("notes/grain/a.md"),
            NOTE_B.as_bytes(),
        )
        .unwrap();
        engine
            .reconcile_paths(&["notes/grain/a.md".to_string()])
            .unwrap();
        let evidence = engine.drift_list(10, 0).unwrap();
        let health = engine.index().health();
        assert_eq!(health.drift_count, 1);
        assert_eq!(
            health.drift_last_at.as_deref(),
            Some(evidence.items[0].ts.as_str())
        );

        assert_eq!(engine.drift_purge(Some(0)).unwrap().removed, 1);
        let health = engine.index().health();
        assert_eq!(health.drift_count, 0);
        assert!(health.drift_last_at.is_none());
    }

    // ------------------------------------------------------------------
    // CRITICAL-3: Windows held target -> pending -> recovery convergence
    // ------------------------------------------------------------------

    #[cfg(windows)]
    fn hold_without_delete(path: &Path) -> windows_sys::Win32::Foundation::HANDLE {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // Read/write sharing keeps reconciliation able to read the external
        // bytes, while the missing FILE_SHARE_DELETE makes ReplaceFileW fail with
        // a sharing violation exactly like an editor/AV holding the file.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            handle,
            INVALID_HANDLE_VALUE,
            "CreateFileW(no delete share) failed on {}",
            path.display()
        );
        handle
    }

    #[cfg(windows)]
    fn close_handle(handle: windows_sys::Win32::Foundation::HANDLE) {
        let closed = unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        assert_ne!(closed, 0, "CloseHandle failed");
    }

    #[cfg(windows)]
    #[test]
    fn windows_held_handle_restore_keeps_pending_then_recovery_heals() {
        use std::time::{Duration as StdDuration, Instant};
        let (_dir, engine) = harness();
        let relative = "notes/grain/held.md".to_string();
        let sha = register(&engine, &relative, NOTE_A.as_bytes());
        let absolute = engine.data_dir().absolute(&relative);
        fs::write(&absolute, NOTE_B.as_bytes()).unwrap();

        let handle = hold_without_delete(&absolute);
        let started = Instant::now();
        let report = engine
            .reconcile_paths(std::slice::from_ref(&relative))
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(report.failed, vec![relative.clone()]);
        assert_eq!(report.restored, 0);
        assert!(
            elapsed >= StdDuration::from_millis(400),
            "bounded retry should have slept through the sharing-violation backoff, took {elapsed:?}"
        );

        // Evidence of the external version exists and the target still holds the
        // external bytes (no partial overwrite); authoritative object untouched.
        let scan = drift::scan_evidence(engine.data_dir());
        assert_eq!(scan.total_paths(), 1);
        assert_eq!(
            drift::read_evidence(engine.data_dir(), &scan.items[0].ts, &relative).unwrap(),
            NOTE_B.as_bytes()
        );
        assert_eq!(worktree_bytes(&engine, &relative), NOTE_B.as_bytes());
        assert_eq!(engine.objects().get(&sha).unwrap(), NOTE_A.as_bytes());

        // The failure is reported, durable and actionable.
        let pending = watch::drift::pending_restores(engine.authority()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].path, relative);
        assert_eq!(pending[0].sha256, sha);
        assert!(engine.is_degraded());
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(!log_events(&engine, "drift.restore_failed").is_empty());
        let doctor = engine.doctor_check(false, false, false).unwrap();
        assert!(
            issue_codes(&doctor).contains(&"drift_restore_pending"),
            "doctor must surface the retained intent: {:?}",
            doctor.issues
        );

        // A SECOND reconcile of the same still-held path must keep the recovery
        // intent: the pending record, degraded lifecycle and doctor finding must
        // survive, and neither `drift.pending_cleared` nor `health.recovered` may
        // be logged (R4: failure must never be reported as success).
        let second = engine
            .reconcile_paths(std::slice::from_ref(&relative))
            .unwrap();
        assert_eq!(second.failed, vec![relative.clone()]);
        assert_eq!(
            watch::drift::pending_restores(engine.authority())
                .unwrap()
                .len(),
            1,
            "a repeated failure must not clear the retained recovery intent"
        );
        assert!(engine.is_degraded());
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(!engine.health().ready);
        assert!(
            log_events(&engine, "health.recovered").is_empty(),
            "recovered must only be reported after a verified success"
        );
        assert!(
            log_events(&engine, "drift.pending_cleared").is_empty(),
            "pending must only be cleared after a verified success"
        );
        assert!(
            log_events(&engine, "drift.restore_failed").len() >= 2,
            "both failed attempts must be recorded"
        );
        let doctor = engine.doctor_check(false, false, false).unwrap();
        assert!(
            issue_codes(&doctor).contains(&"drift_restore_pending"),
            "doctor must still surface the retained intent after the second failure: {:?}",
            doctor.issues
        );

        // Releasing the handle lets the next recovery converge idempotently.
        close_handle(handle);
        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(worktree_bytes(&engine, &relative), NOTE_A.as_bytes());
        assert!(watch::drift::pending_restores(engine.authority())
            .unwrap()
            .is_empty());
        assert!(
            !engine.is_degraded(),
            "recovered reasons: {:?}",
            engine.degraded_reasons()
        );
        assert!(
            engine.health().ready,
            "health must recover after the repair"
        );
        let doctor = engine.doctor_check(false, false, false).unwrap();
        let codes = issue_codes(&doctor);
        assert!(
            !codes.contains(&"drift_restore_pending"),
            "codes: {codes:?}"
        );
        assert!(!codes.contains(&"degraded"), "codes: {codes:?}");
        assert!(
            !log_events(&engine, "health.recovered").is_empty(),
            "a verified repair must report health recovery"
        );
    }

    #[test]
    fn repeated_restore_failures_keep_pending_and_never_report_recovered() {
        // Platform-independent regression for the iteration-2 verifier finding:
        // on the second failed reconcile of the same path the pending record was
        // cleared and `health.recovered` logged even though the file was never
        // restored. Evidence writes fail here (broken evidence store), so both
        // rounds are genuine restore failures.
        let (_dir, engine) = harness();
        let relative = "notes/grain/repeat.md".to_string();
        let sha = register(&engine, &relative, NOTE_A.as_bytes());
        watch::drift::record_pending_restore(
            engine.authority(),
            &relative,
            &sha,
            Some("20261205T000000Z"),
            "sharing_violation",
        )
        .unwrap();
        engine.mark_degraded(format!("drift_restore_failed:{relative}"));
        engine.set_lifecycle(HealthState::Degraded);
        fs::write(engine.data_dir().absolute(&relative), NOTE_B.as_bytes()).unwrap();

        // Make evidence writes fail for both rounds.
        let drift_dir = engine.data_dir().drift_dir();
        fs::remove_dir_all(&drift_dir).unwrap();
        fs::write(&drift_dir, b"not a directory").unwrap();

        for round in 0..2 {
            let report = engine
                .reconcile_paths(std::slice::from_ref(&relative))
                .unwrap();
            assert_eq!(report.failed, vec![relative.clone()], "round {round}");
            assert_eq!(
                watch::drift::pending_restores(engine.authority())
                    .unwrap()
                    .len(),
                1,
                "round {round}: the retained recovery intent must survive"
            );
            assert!(engine.is_degraded(), "round {round}");
            assert_eq!(engine.lifecycle(), HealthState::Degraded, "round {round}");
            assert!(!engine.health().ready, "round {round}");
            assert!(
                log_events(&engine, "health.recovered").is_empty(),
                "round {round}: recovered must not be reported on failure"
            );
            assert!(
                log_events(&engine, "drift.pending_cleared").is_empty(),
                "round {round}: pending must not be cleared on failure"
            );
            let doctor = engine.doctor_check(false, false, false).unwrap();
            assert!(
                issue_codes(&doctor).contains(&"drift_restore_pending"),
                "round {round}: doctor must keep reporting the pending retry"
            );
        }

        // Repairing the evidence store lets recovery converge — only then may the
        // pending record disappear and health recover.
        fs::remove_file(&drift_dir).unwrap();
        fs::create_dir_all(&drift_dir).unwrap();
        let report = engine.run_recovery().unwrap();
        assert!(!report.degraded, "reasons: {:?}", report.reasons);
        assert_eq!(worktree_bytes(&engine, &relative), NOTE_A.as_bytes());
        assert!(watch::drift::pending_restores(engine.authority())
            .unwrap()
            .is_empty());
        assert!(
            !engine.is_degraded(),
            "recovered reasons: {:?}",
            engine.degraded_reasons()
        );
        assert!(engine.health().ready);
        assert!(!log_events(&engine, "health.recovered").is_empty());
        let doctor = engine.doctor_check(false, false, false).unwrap();
        let codes = issue_codes(&doctor);
        assert!(
            !codes.contains(&"drift_restore_pending"),
            "codes: {codes:?}"
        );
        assert!(!codes.contains(&"degraded"), "codes: {codes:?}");
    }
}
