//! Read path: `kb_get`/`kb_list`/`kb_search`, index status, trash list and disk
//! usage (`docs/architecture.md` §6.4/§7.7). Reads never consult the working
//! tree for authoritative content.

use std::path::Path;

#[cfg(test)]
use crate::authority::FileRecord;
use crate::constants::{
    AUTHORITY_SCHEMA_VERSION, INDEX_META_FORMAT_VERSION, LIST_LIMIT_MAX, SEARCH_LIMIT_MAX,
};
use crate::error::{ErrorContext, GrainError, Result};
use crate::search::SearchOutcome;
use crate::storage::quota::QuotaReport;
use crate::types::{
    DiskUsage, Domain, HealthState, IndexHealthState, IndexStatus, ListQuery, ListResult, Note,
    SearchQuery, SearchResult, SuggestedAction, TrashItem, TrashList,
};

use super::Engine;

impl Engine {
    /// `kb_get`: whole Markdown from the authoritative object.
    pub fn get_note(&self, path: &str) -> Result<Note> {
        // `§6.8`/local-daemon spec (task 9.2): while a replace import moves the
        // `notes/`/`secrets/` trees (or rebuilds the authority from them), a
        // path read must report the documented `E_BUSY` instead of a transient
        // `E_NOT_FOUND`/stale row.
        if self.replace_move_window_active() {
            return Err(GrainError::busy(
                "备份 replace 正在搬移 notes/ 与 secrets/（维护门开启），按路径读取暂不可用；请稍后重试",
            )
            .with_reason(crate::backup::MAINTENANCE_REASON));
        }
        let record = self.authority.file(path)?.ok_or_else(|| {
            GrainError::not_found(format!("笔记不存在：{path}")).with_context(ErrorContext {
                path: Some(path.to_string()),
                ..Default::default()
            })
        })?;
        // `objects.get` integrity-checks the bytes: corruption surfaces as
        // `E_IO` with `context.reason = object_integrity` (`§5.5`) and must also
        // degrade the engine so `/health` stops claiming readiness.
        let bytes = self.read_authoritative_object(path, &record.sha256)?;
        let parsed = crate::notes::parse_note(&bytes);
        let frontmatter = parsed.frontmatter.unwrap_or_default();
        Ok(Note {
            path: path.to_string(),
            title: frontmatter.title,
            project: frontmatter.project,
            note_type: frontmatter.note_type,
            tags: frontmatter.tags,
            keywords: frontmatter.keywords,
            created: frontmatter.created,
            updated: frontmatter.updated,
            body: parsed.body,
        })
    }

    /// `kb_list`/`notes list`: path-ascending pagination with filters.
    pub fn list_notes(&self, query: &ListQuery) -> Result<ListResult> {
        validate_page_limit(query.limit, LIST_LIMIT_MAX, "notes list")?;
        crate::search::list_notes(self, query)
    }

    /// `kb_search`/`notes search`: honest completeness contract.
    pub fn search_notes(&self, query: &SearchQuery) -> Result<SearchResult> {
        validate_page_limit(query.limit, SEARCH_LIMIT_MAX, "notes search")?;
        crate::search::search_notes(self, query)
    }

    /// `kb_search`: same search, but a zero hit keeps its real completeness
    /// fields (index stale state + fallback outcome) instead of being collapsed
    /// into `E_NOT_FOUND` (`§6.4`/§7.2, design D4). MCP maps this directly into
    /// `structuredContent`; CLI/IPC keep using [`Self::search_notes`].
    pub fn search_notes_detailed(&self, query: &SearchQuery) -> Result<SearchOutcome> {
        validate_page_limit(query.limit, SEARCH_LIMIT_MAX, "notes search")?;
        crate::search::search_notes_detailed(self, query)
    }

    /// Read authoritative note bytes; an `object_integrity` failure degrades the
    /// engine instead of silently serving external file content (`§5.5`).
    fn read_authoritative_object(&self, path: &str, sha256: &str) -> Result<Vec<u8>> {
        match self.objects.get(sha256) {
            Ok(bytes) => Ok(bytes),
            Err(error) => {
                if error.reason() == Some("object_integrity") {
                    self.mark_object_integrity_degraded(path);
                }
                Err(error)
            }
        }
    }

    /// Mark the engine degraded after a read hit a missing/corrupt authoritative
    /// object (`§5.5`/§6.4): health must stop claiming readiness, while the
    /// current request still serves whatever it can (list/search) or fails with
    /// `E_IO` (`get_note`). The reason is never cleared silently.
    pub(crate) fn mark_object_integrity_degraded(&self, path: &str) {
        self.mark_degraded(format!("object_integrity:{path}"));
        if matches!(self.lifecycle(), HealthState::Ready | HealthState::Starting) {
            self.set_lifecycle(HealthState::Degraded);
        }
        crate::watch::log_event(
            self,
            "object_integrity",
            serde_json::json!({ "path": path }),
        );
    }

    /// `index status` / `kb_status`: identical shape on every surface (`§7.7`).
    ///
    /// `rowCount`/`secretCount` come from the authority `files` table, not from
    /// the index, so a stale index is visible as `pending`/`indexReady=false`
    /// instead of lying about the repository contents.
    pub fn index_status(&self) -> Result<IndexStatus> {
        let health = self.index.health();
        let files = self.authority.files()?;
        let row_count = files
            .iter()
            .filter(|record| record.domain == Domain::Notes)
            .count();
        let secret_count = files
            .iter()
            .filter(|record| record.domain == Domain::Secrets)
            .count();
        let trash_count = self.authority.trash_count()?;
        let initialized = self.data_dir.has_user_skeleton() || !files.is_empty();
        let corrupt = self.index.is_corrupt() || health.state == IndexHealthState::Corrupt;

        let mut state = if corrupt {
            IndexHealthState::Corrupt
        } else if !initialized && self.index.current_generation().is_none() {
            IndexHealthState::Pending
        } else if health.state == IndexHealthState::Ok
            && self.index.current_generation().is_some()
            && self.index.doc_count() != row_count
        {
            // The index no longer mirrors the authority rows (for example after
            // an interrupted incremental update): report pending, not ok.
            IndexHealthState::Pending
        } else {
            health.state
        };
        if state == IndexHealthState::Pending && health.reason.is_some() {
            // Keep a pending state truthful even when the reconciliation above
            // found an extra reason.
            state = IndexHealthState::Pending;
        }

        let suggested_action = if !initialized {
            SuggestedAction::IndexRebuild
        } else if corrupt {
            SuggestedAction::Doctor
        } else if state != IndexHealthState::Ok
            || health.pending_count > 0
            || health.unindexed_count > 0
        {
            SuggestedAction::IndexRebuild
        } else if health.drift_count > 0 {
            SuggestedAction::RestoreDrift
        } else {
            SuggestedAction::None
        };

        Ok(IndexStatus {
            initialized,
            // The search index format version (`§5.6`/§5.13); the authority
            // schema version is reported by `doctor`/`kb_status.schemaVersion`
            // in P1. Both are 1 in P0.
            schema_version: INDEX_META_FORMAT_VERSION.max(AUTHORITY_SCHEMA_VERSION),
            row_count,
            secret_count,
            index_ready: state.is_ready(),
            state,
            pending_count: health.pending_count,
            unindexed_count: health.unindexed_count,
            drift_count: health.drift_count,
            trash_count,
            last_rebuild_at: health.last_rebuild_at.clone(),
            last_rebuild_result: health.last_rebuild_result.clone(),
            suggested_action,
            segments: self.index.segments(),
        })
    }

    /// `trash list`: paginated trash rows, newest first.
    pub fn trash_list(&self, limit: usize, offset: usize) -> Result<TrashList> {
        let limit = limit.clamp(1, LIST_LIMIT_MAX);
        let (rows, total) = self.authority.list_trash(limit, offset)?;
        let items = rows
            .into_iter()
            .map(|record| TrashItem {
                id: record.id,
                path: record.path,
                domain: record.domain,
                size: record.size,
                deleted_at: record.deleted_at,
                reason: record.reason,
            })
            .collect();
        Ok(TrashList {
            items,
            total,
            limit,
            offset,
        })
    }

    /// `disk usage`: per-category byte counts plus free space and the additive
    /// `quota` object (`§7.7`). The quota reuses the byte counts computed here
    /// (no second directory walk) and reads the effective settings so a
    /// `settings set` is visible immediately.
    pub fn disk_usage(&self) -> Result<DiskUsage> {
        let root = self.data_dir.root();
        let authority_bytes = file_size(self.data_dir.authority_db_path())
            + file_size(with_suffix(&self.data_dir.authority_db_path(), "-wal"))
            + file_size(with_suffix(&self.data_dir.authority_db_path(), "-shm"));
        let audit_bytes = dir_size_filtered(&self.data_dir.grain_dir(), |name| {
            name == "audit.jsonl" || name.starts_with("audit.jsonl.")
        });
        let trash_bytes = self
            .authority
            .trash_count()
            .ok()
            .and_then(|total| self.authority.list_trash(total.max(1), 0).ok())
            .map(|(rows, _)| rows.into_iter().map(|record| record.size).sum())
            .unwrap_or(0);
        let drift_bytes = dir_size(&self.data_dir.drift_dir());
        // Existing `freeBytes` contract keeps `0` on a failed probe; the quota
        // judgement receives `None` so "unknown" is not reported as "below".
        let free_bytes = fs2::available_space(root).ok();
        let settings = self.effective_settings();
        Ok(DiskUsage {
            data_dir: self.data_dir.display(),
            notes: dir_size(&self.data_dir.notes_dir()),
            secrets: dir_size(&self.data_dir.secrets_dir()),
            authority: authority_bytes,
            objects: dir_size(&self.data_dir.objects_dir()),
            index: dir_size(&self.data_dir.index_dir()),
            audit: audit_bytes,
            drift: drift_bytes,
            trash: trash_bytes,
            shares: dir_size(&self.data_dir.shares_dir()),
            backup: dir_size(&self.data_dir.backup_dir()),
            free_bytes: free_bytes.unwrap_or(0),
            quota: QuotaReport::collect(&settings, trash_bytes, drift_bytes, free_bytes),
        })
    }
}

/// Engine entry points reject out-of-range `limit`s with `E_INVALID` instead of
/// silently clamping to the cap, so MCP/CLI/IPC surface the same behavior
/// (`§6.4`/§8.6). `types::page()` keeps an internal clamp as a last resort.
fn validate_page_limit(limit: Option<usize>, max: usize, operation: &str) -> Result<()> {
    if let Some(limit) = limit {
        if limit == 0 || limit > max {
            return Err(GrainError::invalid_field(
                "limit",
                format!("{operation} 的 limit 必须在 1..={max} 之间，实际 {limit}"),
            ));
        }
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

fn file_size(path: std::path::PathBuf) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn dir_size(path: &Path) -> u64 {
    dir_size_filtered(path, |_| true)
}

fn dir_size_filtered(path: &Path, include: impl Fn(&str) -> bool) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() && include(&entry.file_name().to_string_lossy()) {
                total += metadata.len();
            }
        }
    }
    total
}

/// Helper used by recovery/doctor to compare index rows with authority rows.
#[cfg(test)]
pub(crate) fn notes_row_count(files: &[FileRecord]) -> usize {
    files
        .iter()
        .filter(|record| record.domain == Domain::Notes)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::index::{BuiltWith, IndexDoc, IndexHealth};
    use crate::layout::{now_rfc3339, DataDir};
    use crate::types::{ListQuery, SearchQuery, StoreInput};
    use serde_json::json;
    use tempfile::TempDir;

    fn engine() -> (TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open(data).unwrap();
        (dir, engine)
    }

    /// Engine opened with a persisted `settings.json` (quota values are read
    /// from the effective settings, not the startup snapshot).
    fn engine_with_settings(mutate: impl FnOnce(&mut Settings)) -> (TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        // Create `.grain/` with private permissions before `Settings::save`
        // (a plain `create_dir_all` would leave it 0755 on Linux and the engine
        // correctly refuses to open a non-private data directory).
        data.ensure_runtime().unwrap();
        let mut settings = Settings::new();
        mutate(&mut settings);
        settings.save(&data.settings_path()).unwrap();
        let engine = Engine::open(data).unwrap();
        (dir, engine)
    }

    fn index_doc(path: &str, title_tokens: &str, title_display: &str) -> IndexDoc {
        IndexDoc {
            path: path.to_string(),
            project: "grain".to_string(),
            tags: vec!["rust".to_string()],
            title_display: title_display.to_string(),
            keywords_display: "关键词".to_string(),
            created: "2026-01-01".to_string(),
            updated: "2026-01-02".to_string(),
            note_type: Some("note".to_string()),
            title_tokens: title_tokens.to_string(),
            keywords_tokens: String::new(),
            body_tokens: String::new(),
            scan_text: title_display.to_string(),
        }
    }

    fn build_index(engine: &Engine, docs: Vec<IndexDoc>) {
        let settings = Settings::new();
        let info = engine
            .index()
            .build_generation(1, docs, BuiltWith::from_settings(&settings), &settings)
            .unwrap();
        let mut health = IndexHealth::empty(BuiltWith::from_settings(&settings));
        health.state = IndexHealthState::Ok;
        health.doc_count = info.doc_count;
        health.segments = info.segments;
        health.last_rebuild_at = Some(now_rfc3339());
        health.last_rebuild_result = Some("ok".to_string());
        engine.index().activate_generation(&info, &health).unwrap();
    }

    #[test]
    fn get_note_returns_missing_not_found() {
        let (_dir, engine) = engine();
        let error = engine.get_note("notes/grain/missing.md").unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
    }

    #[test]
    fn store_then_get_round_trips_through_authority_objects() {
        let (_dir, engine) = engine();
        let outcome = engine
            .store_note(StoreInput {
                title: "缓存穿透".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["rust".to_string()],
                body: "正文内容".to_string(),
                created: None,
            })
            .unwrap();
        let note = engine.get_note(&outcome.path).unwrap();
        assert_eq!(note.title, "缓存穿透");
        assert_eq!(note.body, "正文内容");
    }

    #[test]
    fn list_without_index_falls_back_to_authority_and_marks_stale() {
        let (_dir, engine) = engine();
        engine
            .store_note(StoreInput {
                title: "A".to_string(),
                project: "grain".to_string(),
                keywords: vec!["a".to_string()],
                note_type: None,
                tags: vec![],
                body: "a".to_string(),
                created: None,
            })
            .unwrap();
        let result = engine.list_notes(&ListQuery::default()).unwrap();
        assert_eq!(result.notes.len(), 1);
        assert!(result.index_stale, "no index generation -> stale");
        assert_eq!(result.total, 1);
        assert_eq!(result.limit, 100);
    }

    #[test]
    fn list_from_index_sorts_and_pages() {
        let (_dir, engine) = engine();
        build_index(
            &engine,
            vec![
                index_doc("notes/grain/b.md", "b", "b"),
                index_doc("notes/grain/a.md", "a", "a"),
                index_doc("notes/grain/c.md", "c", "c"),
            ],
        );
        let page = ListQuery {
            limit: Some(2),
            offset: Some(1),
            ..Default::default()
        };
        let result = engine.list_notes(&page).unwrap();
        assert!(!result.index_stale);
        assert_eq!(result.total, 3);
        assert_eq!(result.notes.len(), 2);
        assert_eq!(result.notes[0].path, "notes/grain/b.md");
        assert_eq!(result.notes[1].path, "notes/grain/c.md");
    }

    #[test]
    fn search_zero_hit_reasons_are_honest() {
        let (_dir, engine) = engine();
        // No index generation: stale, must not claim the knowledge is absent.
        let error = engine
            .search_notes(&SearchQuery {
                query: "连接".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
        assert_eq!(error.reason(), Some("index_stale"));

        build_index(&engine, vec![index_doc("notes/grain/a.md", "连接", "连接")]);
        // Fresh index + normal query + fallback scanned -> no_results.
        let error = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.reason(), Some("no_results"));
        // Fresh index + single CJK char with fallback disabled -> skipped reason.
        let mut settings = Settings::new();
        settings
            .set("search.substringFallback", serde_json::json!("never"))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();
        build_index(&engine, vec![index_doc("notes/grain/a.md", "连接", "连接")]);
        let error = engine
            .search_notes(&SearchQuery {
                query: "库".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.reason(), Some("fallback_skipped"));
    }

    /// Design D4 / §7.2: zero-hit completeness fields must come from the real
    /// search state, not from re-deriving them out of the reason string. The
    /// stale-but-scanned combination is the one the old MCP mapping got wrong.
    #[test]
    fn search_notes_detailed_reports_real_completeness_fields() {
        use crate::error::SearchReason;
        use crate::search::SearchOutcome;
        use crate::types::SubstringScan;

        fn zero_hit(outcome: SearchOutcome) -> crate::search::ZeroHit {
            match outcome {
                SearchOutcome::ZeroHit(zero_hit) => zero_hit,
                SearchOutcome::Hits(result) => {
                    panic!("expected a zero hit, got {} hits", result.hits.len())
                }
            }
        }

        let (_dir, engine) = engine();
        // (1) No index generation: stale, and the auto fallback cannot run.
        let zero = zero_hit(
            engine
                .search_notes_detailed(&SearchQuery {
                    query: "连接".to_string(),
                    ..Default::default()
                })
                .unwrap(),
        );
        assert_eq!(zero.reason, SearchReason::IndexStale);
        assert!(zero.index_stale);
        assert_eq!(zero.substring_scan, SubstringScan::Skipped);
        assert_eq!(zero.total_hits, 0);
        // The collapsed CLI/IPC contract stays E_NOT_FOUND + reason.
        let error = engine
            .search_notes(&SearchQuery {
                query: "连接".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
        assert_eq!(error.reason(), Some("index_stale"));

        // (2) Fresh index, completed fallback scan, no match: no_results.
        build_index(&engine, vec![index_doc("notes/grain/a.md", "连接", "连接")]);
        let zero = zero_hit(
            engine
                .search_notes_detailed(&SearchQuery {
                    query: "缓存穿透".to_string(),
                    ..Default::default()
                })
                .unwrap(),
        );
        assert_eq!(zero.reason, SearchReason::NoResults);
        assert!(!zero.index_stale);
        assert_eq!(zero.substring_scan, SubstringScan::Scanned);

        // (3) Pending index but the fallback really scanned: the structured
        // result must keep indexStale=true AND substringScan=scanned.
        engine
            .index()
            .mark_health(IndexHealthState::Pending, Some("test_pending"))
            .unwrap();
        let zero = zero_hit(
            engine
                .search_notes_detailed(&SearchQuery {
                    query: "不存在的词".to_string(),
                    ..Default::default()
                })
                .unwrap(),
        );
        assert_eq!(zero.reason, SearchReason::IndexStale);
        assert!(zero.index_stale);
        assert_eq!(
            zero.substring_scan,
            SubstringScan::Scanned,
            "stale index with a completed fallback scan must report scanned"
        );

        // (4) Degraded index is stale too, and the scan outcome stays real.
        engine
            .index()
            .mark_health(IndexHealthState::Degraded, Some("test_degraded"))
            .unwrap();
        let zero = zero_hit(
            engine
                .search_notes_detailed(&SearchQuery {
                    query: "不存在的词".to_string(),
                    ..Default::default()
                })
                .unwrap(),
        );
        assert_eq!(zero.reason, SearchReason::IndexStale);
        assert!(zero.index_stale);
        assert_eq!(zero.substring_scan, SubstringScan::Scanned);
    }

    #[test]
    fn search_notes_detailed_reports_skipped_fallback() {
        use crate::error::SearchReason;
        use crate::search::SearchOutcome;
        use crate::types::SubstringScan;

        // `never` + a query that needs the literal fallback -> skipped.
        let mut settings = Settings::new();
        settings
            .set("search.substringFallback", serde_json::json!("never"))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();
        build_index(&engine, vec![index_doc("notes/grain/a.md", "连接", "连接")]);
        let outcome = engine
            .search_notes_detailed(&SearchQuery {
                query: "库".to_string(),
                ..Default::default()
            })
            .unwrap();
        match outcome {
            SearchOutcome::ZeroHit(zero) => {
                assert_eq!(zero.reason, SearchReason::FallbackSkipped);
                assert!(!zero.index_stale);
                assert_eq!(zero.substring_scan, SubstringScan::Skipped);
                assert_eq!(zero.total_hits, 0);
            }
            SearchOutcome::Hits(_) => panic!("expected a zero hit"),
        }
    }

    /// A found note is a normal `Hits` outcome carrying the real scan state.
    #[test]
    fn search_notes_detailed_returns_hits_with_real_completeness() {
        use crate::search::SearchOutcome;
        use crate::types::SubstringScan;

        let (_dir, engine) = engine();
        engine
            .store_note(StoreInput {
                title: "缓存穿透".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec![],
                body: "讨论缓存穿透的防护".to_string(),
                created: None,
            })
            .unwrap();
        engine.rebuild_index(false).unwrap();
        match engine
            .search_notes_detailed(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap()
        {
            SearchOutcome::Hits(result) => {
                assert_eq!(result.hits.len(), 1);
                assert_eq!(result.total_hits, 1);
                assert!(!result.index_stale);
                assert_eq!(result.substring_scan, SubstringScan::Scanned);
            }
            SearchOutcome::ZeroHit(zero) => panic!("expected hits, got {zero:?}"),
        }
    }

    #[test]
    fn search_hits_carry_snippet_and_scores_but_not_total_duplication() {
        let (_dir, engine) = engine();
        engine
            .store_note(StoreInput {
                title: "缓存穿透".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["rust".to_string()],
                body: "这里讨论缓存穿透的防护".to_string(),
                created: None,
            })
            .unwrap();
        engine.rebuild_index(false).unwrap();
        let result = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.total_hits, 1);
        assert_eq!(result.hits[0].title, "缓存穿透");
        assert!(result.hits[0].snippet.contains("缓存穿透"));
        assert!(result.hits[0].score.is_some());
        assert!(!result.index_stale);
    }

    #[test]
    fn search_fallback_finds_literal_emoji_and_reports_scanned() {
        let (_dir, engine) = engine();
        let path = engine
            .store_note(StoreInput {
                title: "缓存防护".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["rust".to_string()],
                body: "缓存 🔥 穿透的防护记录".to_string(),
                created: None,
            })
            .unwrap()
            .path;
        engine.rebuild_index(false).unwrap();
        // Emoji cannot become a main-path token (`§5.6.1` rule 5), so the literal
        // scan sidecar must find it and report `scanned`/`score=null`.
        let result = engine
            .search_notes(&SearchQuery {
                query: "🔥".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].path, path);
        assert_eq!(result.hits[0].score, None);
        assert_eq!(result.substring_scan, crate::types::SubstringScan::Scanned);
        assert_eq!(result.total_hits, 0, "totalHits counts the main path only");
        assert!(result.hits[0].snippet.contains("🔥"));
        assert!(!result.index_stale);
    }

    #[test]
    fn search_never_mode_reports_fallback_skipped_for_literal_query() {
        let mut settings = Settings::new();
        settings
            .set("search.substringFallback", serde_json::json!("never"))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, settings).unwrap();
        engine
            .store_note(StoreInput {
                title: "缓存防护".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec![],
                body: "缓存 🔥 穿透".to_string(),
                created: None,
            })
            .unwrap();
        engine.rebuild_index(false).unwrap();
        let error = engine
            .search_notes(&SearchQuery {
                query: "🔥".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
        assert_eq!(error.reason(), Some("fallback_skipped"));
    }

    #[test]
    fn search_and_list_apply_project_exact_and_tags_any_filters() {
        let (_dir, engine) = engine();
        let grain_path = engine
            .store_note(StoreInput {
                title: "缓存穿透".to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["rust".to_string(), "index".to_string()],
                body: "缓存穿透一".to_string(),
                created: None,
            })
            .unwrap()
            .path;
        engine
            .store_note(StoreInput {
                title: "缓存穿透".to_string(),
                project: "other".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["tantivy".to_string()],
                body: "缓存穿透二".to_string(),
                created: None,
            })
            .unwrap();
        engine.rebuild_index(false).unwrap();

        let by_project = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                project: Some("GRAIN".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_project.hits.len(), 1);
        assert_eq!(by_project.hits[0].project, "grain");

        let by_tag = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                tags: vec!["TANTIVY".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_tag.hits.len(), 1);
        assert_eq!(by_tag.hits[0].project, "other");

        let list = engine
            .list_notes(&ListQuery {
                project: Some("grain".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.notes[0].project, "grain");

        let tag_list = engine
            .list_notes(&ListQuery {
                tags: vec!["index".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(tag_list.total, 1);
        assert_eq!(tag_list.notes[0].path, grain_path);
    }

    #[test]
    fn list_marks_index_stale_when_health_is_pending() {
        let (_dir, engine) = engine();
        build_index(&engine, vec![index_doc("notes/grain/a.md", "a", "a")]);
        engine
            .index()
            .mark_health(IndexHealthState::Pending, Some("test_pending"))
            .unwrap();
        let list = engine.list_notes(&ListQuery::default()).unwrap();
        assert!(list.index_stale);
        let search = engine
            .search_notes(&SearchQuery {
                query: "a".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert!(search.index_stale);
    }

    #[test]
    fn status_shape_matches_contract() {
        let (_dir, engine) = engine();
        let status = engine.index_status().unwrap();
        assert!(!status.initialized);
        assert_eq!(status.state, IndexHealthState::Pending);
        assert_eq!(status.suggested_action, SuggestedAction::IndexRebuild);
        assert_eq!(status.trash_count, 0);
        assert_eq!(status.row_count, 0);
        let json = serde_json::to_value(&status).unwrap();
        for key in [
            "initialized",
            "schemaVersion",
            "rowCount",
            "secretCount",
            "indexReady",
            "state",
            "pendingCount",
            "unindexedCount",
            "driftCount",
            "trashCount",
            "suggestedAction",
            "segments",
        ] {
            assert!(json.get(key).is_some(), "index status 缺少字段 {key}");
        }
    }

    #[test]
    fn trash_list_paginates() {
        let (_dir, engine) = engine();
        let result = engine.trash_list(10, 0).unwrap();
        assert_eq!(result.total, 0);
        assert!(result.items.is_empty());
        assert_eq!(result.limit, 10);
    }

    #[test]
    fn disk_usage_totals_are_present() {
        let (_dir, engine) = engine();
        let usage = engine.disk_usage().unwrap();
        assert!(!usage.data_dir.is_empty());
        assert!(usage.free_bytes > 0);
    }

    /// `p2-disk-quota` 2.3: the additive `quota` object reuses the byte counts
    /// already computed by `disk_usage` (trash rows / drift dir / free probe),
    /// keeps the 12 old JSON fields unchanged and follows the effective
    /// settings.
    #[test]
    fn disk_usage_quota_reuses_counts_and_keeps_old_fields() {
        let (_dir, engine) = engine_with_settings(|settings| {
            settings.set("trash.maxBytes", json!(1)).unwrap();
            settings.set("drift.maxBytes", json!(1)).unwrap();
            settings.set("storage.minFreeBytes", json!(0)).unwrap();
        });
        let path = engine
            .store_note(StoreInput {
                title: "配额测试".to_string(),
                project: "grain".to_string(),
                keywords: vec!["配额".to_string()],
                body: "quota body".to_string(),
                ..Default::default()
            })
            .unwrap()
            .path;
        engine.delete_note(&path).unwrap();
        let drift_file = engine
            .data_dir()
            .drift_dir()
            .join("20260101T000000Z")
            .join("notes")
            .join("a.md");
        std::fs::create_dir_all(drift_file.parent().unwrap()).unwrap();
        std::fs::write(&drift_file, b"0123456789").unwrap();

        let usage = engine.disk_usage().unwrap();
        let json = serde_json::to_value(&usage).unwrap();
        for field in [
            "dataDir",
            "notes",
            "secrets",
            "authority",
            "objects",
            "index",
            "audit",
            "drift",
            "trash",
            "shares",
            "backup",
            "freeBytes",
        ] {
            assert!(json.get(field).is_some(), "disk usage 缺少既有字段 {field}");
        }
        assert_eq!(
            json.as_object().unwrap().len(),
            13,
            "既有 12 字段 + 只增的 quota"
        );
        assert_eq!(json["quota"]["trash"]["usedBytes"], json!(usage.trash));
        assert_eq!(json["quota"]["drift"]["usedBytes"], json!(usage.drift));
        assert_eq!(
            json["quota"]["storage"]["freeBytes"],
            json!(usage.free_bytes)
        );

        assert!(usage.trash > 0);
        assert_eq!(usage.quota.trash.used_bytes, usage.trash);
        assert_eq!(usage.quota.trash.max_bytes, 1);
        assert!(usage.quota.trash.over, "trash bytes > trash.maxBytes=1");
        assert_eq!(usage.quota.drift.used_bytes, 10);
        assert!(usage.quota.drift.over, "drift bytes > drift.maxBytes=1");
        assert_eq!(usage.quota.storage.min_free_bytes, 0);
        assert!(!usage.quota.storage.below, "minFreeBytes=0 disables below");
        assert_eq!(usage.quota.backup.max_bytes, 128 * 1024 * 1024 * 1024);
        assert_eq!(usage.quota.backup.part_max_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(usage.quota.backup.max_parts, 64);
        assert!(usage.quota.is_over());

        // Effective settings: changing the persisted file is visible immediately
        // (the daemon does not need a restart for `disk usage`).
        let mut settings = Settings::load(&engine.data_dir().settings_path()).unwrap();
        settings.set("trash.maxBytes", json!(0)).unwrap();
        settings.set("drift.maxBytes", json!(0)).unwrap();
        settings.save(&engine.data_dir().settings_path()).unwrap();
        let updated = engine.disk_usage().unwrap();
        assert_eq!(updated.quota.trash.max_bytes, 0);
        assert!(!updated.quota.trash.over);
        assert!(!updated.quota.drift.over);
        assert!(!updated.quota.is_over());
    }

    #[test]
    fn notes_row_count_only_counts_notes_domain() {
        let record = |path: &str, domain: Domain| FileRecord {
            path: path.to_string(),
            domain,
            sha256: "0".repeat(64),
            size: 0,
            written_by: "test".to_string(),
            written_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let files = vec![
            record("notes/a.md", Domain::Notes),
            record("secrets/b.md", Domain::Secrets),
        ];
        assert_eq!(notes_row_count(&files), 1);
    }

    // ---------------------------------------------------------------------
    // Regression tests for the core contract fixes.
    // ---------------------------------------------------------------------

    fn store(engine: &Engine, title: &str, body: &str) -> String {
        engine
            .store_note(StoreInput {
                title: title.to_string(),
                project: "grain".to_string(),
                keywords: vec!["缓存".to_string()],
                note_type: None,
                tags: vec!["rust".to_string()],
                body: body.to_string(),
                created: None,
            })
            .unwrap()
            .path
    }

    fn object_path(engine: &Engine, sha256: &str) -> std::path::PathBuf {
        engine.objects().root().join(&sha256[..2]).join(sha256)
    }

    /// Regression (search-index CRITICAL): notes adopted by
    /// `index rebuild --accept-external` carry whatever case the external file
    /// had. Their indexed `project`/`tags` MUST use the same normalization as
    /// the query side, otherwise `notes list --project/--tags` silently misses
    /// them while the result claims `indexStale=false`.
    #[test]
    fn accept_external_normalizes_project_and_tags_for_list_and_search() {
        let (_dir, engine) = engine();
        let relative = "notes/grain/external.md";
        let absolute = engine.data_dir().absolute(relative);
        std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        std::fs::write(
            &absolute,
            "---\ntitle: GORM 连接池泄漏排查\nproject: GRAIN\ntype: experience\n\
             tags: [Rust, TANTIVY]\nkeywords: [Connection Pool Leak, 连接耗尽]\n\
             created: 2026-12-05\nupdated: 2026-12-05\n---\n\n缓存穿透的排查记录。\n",
        )
        .unwrap();

        let rebuild = engine.rebuild_index(true).unwrap();
        assert_eq!(rebuild.accepted, vec![relative.to_string()]);

        let list = engine
            .list_notes(&ListQuery {
                project: Some("grain".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list.total, 1, "project filter must hit the adopted note");
        assert!(!list.index_stale);
        assert_eq!(list.notes[0].project, "grain");
        assert_eq!(
            list.notes[0].tags,
            vec!["rust".to_string(), "tantivy".to_string()]
        );
        // Display values (including keywords) keep the original text.
        assert_eq!(list.notes[0].title, "GORM 连接池泄漏排查");
        assert_eq!(
            list.notes[0].keywords,
            vec!["Connection Pool Leak".to_string(), "连接耗尽".to_string()]
        );

        let by_tag = engine
            .list_notes(&ListQuery {
                tags: vec!["Rust".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_tag.total, 1, "tags filter must be normalized too");

        let found = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                project: Some("grain".to_string()),
                tags: vec!["rust".to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        assert!(
            found.hits[0].score.is_some(),
            "main path hit carries a score"
        );
        assert!(!found.index_stale);
    }

    #[test]
    fn get_note_object_integrity_degrades_health() {
        let (_dir, engine) = engine();
        let path = store(&engine, "缓存穿透", "正文");
        let record = engine.authority().file(&path).unwrap().unwrap();
        engine.mark_ready();

        // Tampered object bytes: the authoritative hash no longer matches.
        std::fs::write(object_path(&engine, &record.sha256), b"tampered").unwrap();

        let error = engine.get_note(&path).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(error.reason(), Some("object_integrity"));
        assert!(engine.is_degraded());
        assert_eq!(engine.lifecycle(), HealthState::Degraded);
        assert!(
            !engine.health().ready,
            "health must stop claiming readiness"
        );
        assert!(
            engine
                .degraded_reasons()
                .iter()
                .any(|reason| reason == &format!("object_integrity:{path}")),
            "{:?}",
            engine.degraded_reasons()
        );
    }

    #[test]
    fn list_authority_fallback_marks_object_integrity_degraded() {
        let (_dir, engine) = engine();
        let path = store(&engine, "缓存穿透", "正文");
        let record = engine.authority().file(&path).unwrap().unwrap();
        engine.mark_ready();
        // No index generation -> the authoritative fallback reads objects.
        std::fs::remove_file(object_path(&engine, &record.sha256)).unwrap();

        let result = engine.list_notes(&ListQuery::default()).unwrap();
        assert!(result.index_stale);
        assert!(
            result.notes.is_empty(),
            "corrupt rows are skipped, not faked"
        );
        assert!(engine.is_degraded());
        assert!(!engine.health().ready);
        assert!(engine
            .degraded_reasons()
            .iter()
            .any(|reason| reason == &format!("object_integrity:{path}")));
    }

    #[test]
    fn search_snippet_object_integrity_degrades_without_failing_the_search() {
        let (_dir, engine) = engine();
        let path = store(&engine, "缓存穿透", "缓存穿透的防护记录");
        engine.rebuild_index(false).unwrap();
        let record = engine.authority().file(&path).unwrap().unwrap();
        engine.mark_ready();
        std::fs::write(object_path(&engine, &record.sha256), b"tampered").unwrap();

        // A single corrupt object only costs the snippet (`§6.4`): the hit is
        // still returned, but health is degraded.
        let result = engine
            .search_notes(&SearchQuery {
                query: "缓存穿透".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.total_hits, 1);
        assert!(result.hits[0].score.is_some());
        assert_eq!(result.hits[0].snippet, "");
        assert!(engine.is_degraded());
        assert!(!engine.health().ready);
    }

    #[test]
    fn out_of_range_limits_are_rejected_with_e_invalid() {
        let (_dir, engine) = engine();
        for limit in [0usize, LIST_LIMIT_MAX + 1, usize::MAX] {
            let error = engine
                .list_notes(&ListQuery {
                    limit: Some(limit),
                    ..Default::default()
                })
                .unwrap_err();
            assert_eq!(error.code, crate::error::ErrorCode::Invalid, "{limit}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("limit"),
                "{limit}"
            );
        }
        for limit in [0usize, SEARCH_LIMIT_MAX + 1, usize::MAX] {
            let error = engine
                .search_notes(&SearchQuery {
                    query: "连接".to_string(),
                    limit: Some(limit),
                    ..Default::default()
                })
                .unwrap_err();
            assert_eq!(error.code, crate::error::ErrorCode::Invalid, "{limit}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("limit"),
                "{limit}"
            );
        }

        // The documented bounds are accepted rather than silently clamped.
        let page = engine
            .list_notes(&ListQuery {
                limit: Some(LIST_LIMIT_MAX),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.limit, LIST_LIMIT_MAX);
        let error = engine
            .search_notes(&SearchQuery {
                query: "连接".to_string(),
                limit: Some(SEARCH_LIMIT_MAX),
                ..Default::default()
            })
            .unwrap_err();
        assert_ne!(
            error.code,
            crate::error::ErrorCode::Invalid,
            "boundary search limit must pass validation"
        );
    }
}
