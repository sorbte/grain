//! Write path: `kb_store`/`kb_update`/`kb_rename`/`kb_delete`/trash restore and
//! settings mutation (`docs/architecture.md` §6.1/§6.2).
//!
//! Every mutation: validate -> render bytes -> sha256 -> intent(prepared) ->
//! atomic file write -> object write -> authority commit (same transaction as
//! intent state) -> index/scan update -> clear intent. Index failure after the
//! authority commit must not roll the write back; it returns success with
//! `indexStale=true`.

use serde_json::{json, Value};

use crate::authority::{
    intent_kind, intent_source, intent_state, new_id, trash_reason, written_by, FileRecord,
    IntentRecord, TrashRecord,
};
use crate::config::Settings;
use crate::constants::MAX_SLUG_SUFFIX;
use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::{now_rfc3339, today_utc};
use crate::notes::{self, Frontmatter};
use crate::objects::sha256_hex;
use crate::platform;
use crate::search;
use crate::storage::quota::{
    check_write_space, WriteSpace, DISK_FULL_REASON, DISK_SPACE_UNKNOWN_EVENT,
};
use crate::types::{
    DeleteOutcome, Domain, RenameInput, StoreAction, StoreInput, StoreOutcome, UpdateInput,
};

use super::Engine;

/// One authoritative content write performed by a non-AI writer (currently
/// `backup import --mode merge`, `§6.8`).
///
/// The intent/trash/file/object/authority sequence is identical to
/// `kb_store`/`kb_update`/`secret_set`; the only differences are the explicit
/// `written_by` value (`import`) and that the index is updated by the caller in
/// one batch (`§6.1` ⑥) instead of per file.
pub(crate) struct AuthoritativeWrite<'a> {
    /// Data-directory-relative target path (`notes/...` or `secrets/...`).
    pub path: &'a str,
    pub domain: Domain,
    /// Exact authoritative bytes to publish.
    pub bytes: &'a [u8],
    /// Previous version; `Some` registers it in the trash (`overwrite`) before
    /// the new bytes land and makes a crash rollback restore it.
    pub old: Option<&'a FileRecord>,
    /// `intents.written_by` / `files.written_by` (`§5.4`).
    pub written_by: &'a str,
}

impl Engine {
    /// `kb_store`: create a note, auto-suffixing `-2`..`-999` on content-write
    /// path collisions (`E_CONFLICT` when exhausted).
    pub fn store_note(&self, input: StoreInput) -> Result<StoreOutcome> {
        // ① validation and normalization (no side effects on failure).
        notes::validate_store_input(&input)?;
        let title = notes::normalize_title(&input.title)?;
        let project = notes::normalize_project(&input.project)?;
        let keywords = notes::normalize_keywords(&input.keywords)?;
        let tags = notes::normalize_list_named(&input.tags, "tags")?;
        let note_type = notes::normalize_note_type(input.note_type.as_deref())?;
        // Move the owned body into normalization: `kb_store` no longer needs it,
        // so the common (no `\r`) case avoids an 8 MiB copy (design D4).
        let body = notes::normalize_body_owned(input.body);
        let created = match input.created.as_deref() {
            Some(value) => notes::normalize_date(value)?,
            None => today_utc(),
        };
        let updated = today_utc();

        // Path conflict resolution happens before any mutation.
        let path = self.resolve_store_path(&project, &title)?;

        // §10.2: free-space pre-check before the first side effect (no intent,
        // no skeleton, no file/object/authority row on rejection).
        self.ensure_write_space()?;

        // ② render bytes + sha256.
        let frontmatter = Frontmatter {
            title,
            project,
            note_type,
            tags,
            keywords,
            created,
            updated,
            unknown: Vec::new(),
        };
        let bytes = notes::render_note(&frontmatter, &body);
        let sha256 = sha256_hex(&bytes);

        // ③ intent(prepared).
        let intent =
            self.insert_write_intent(intent_kind::WRITE, &path, None, Some(&sha256), None)?;

        // ④ atomic file write -> file_written.
        if let Err(error) = self.write_note_file(&path, &bytes) {
            return Err(self
                .abort_file_write(&intent.id, || self.remove_file(&path), error)
                .0);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = self.rollback_file(&path, None);
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }

        // ⑤ object write + authority commit (same transaction as intent state).
        if let Err(error) = self.objects.put(&bytes) {
            let rollback = self.rollback_file(&path, None);
            return Err(self.abort_after_file_change(&intent.id, rollback, "object_write", error));
        }
        let record = self.new_file_record(&path, &sha256, bytes.len() as u64, written_by::AI);
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = self.rollback_file(&path, None);
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }

        // ⑥ index update; failure is reported, never rolled back.
        let index_ok = self.sync_index_after_commit(&[path.as_str()], &[]);

        // ⑦ clear intent only when the index is consistent.
        if index_ok {
            self.clear_intent(&intent.id);
        }
        if body.len() >= crate::platform::LARGE_BODY_TRIM_THRESHOLD_BYTES {
            crate::platform::trim_allocator_after_large_body();
        }
        Ok(StoreOutcome {
            path,
            action: StoreAction::Created,
            index_stale: index_stale(index_ok),
        })
    }

    /// `kb_update`: body/frontmatter update, path unchanged, `updated` refreshed.
    pub fn update_note(&self, input: UpdateInput) -> Result<StoreOutcome> {
        notes::validate_update_input(&input)?;
        let path = self.validate_note_path(&input.path)?;
        let old = self.require_note(&path)?;
        let (mut frontmatter, old_body) = self.read_authoritative_note(&old)?;

        if let Some(title) = input.title.as_deref() {
            frontmatter.title = notes::normalize_title(title)?;
        }
        if let Some(note_type) = input.note_type.as_deref() {
            frontmatter.note_type = notes::normalize_note_type(Some(note_type))?;
        }
        if let Some(tags) = input.tags.as_deref() {
            frontmatter.tags = notes::normalize_list_named(tags, "tags")?;
        }
        if let Some(keywords) = input.keywords.as_deref() {
            frontmatter.keywords = notes::normalize_keywords(keywords)?;
        }
        let body = match input.body {
            // Owned input: move instead of cloning the (possibly 8 MiB) body.
            Some(body) => notes::normalize_body_owned(body),
            None => old_body,
        };
        frontmatter.updated = today_utc();
        self.ensure_frontmatter_identity(&mut frontmatter, &path);

        let bytes = notes::render_note(&frontmatter, &body);
        let sha256 = sha256_hex(&bytes);
        if sha256 == old.sha256 {
            // Nothing actually changed (same day, same fields): idempotent success.
            return Ok(StoreOutcome {
                path,
                action: StoreAction::Updated,
                index_stale: None,
            });
        }

        // §10.2: pre-check before the overwrite trash row and intent.
        self.ensure_write_space()?;

        // ③ intent(prepared). `kb_update` keeps the path; the old version goes to
        // the trash as an overwrite (§6.2) before the new bytes land.
        let intent = self.insert_write_intent(
            intent_kind::WRITE,
            &path,
            None,
            Some(&sha256),
            Some(&old.sha256),
        )?;
        let (trash_id, trash_inserted) = match self.register_overwrite_trash(&old) {
            Ok(result) => result,
            Err(error) => {
                self.fail_intent(&intent.id, "trash_register");
                return Err(error);
            }
        };

        // ④ atomic file write -> file_written.
        if let Err(error) = self.write_note_file(&path, &bytes) {
            let (error, cleanup_allowed) = self.abort_file_write(
                &intent.id,
                || self.rollback_file(&path, Some(&old.sha256)),
                error,
            );
            if cleanup_allowed {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(error);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = self.rollback_file(&path, Some(&old.sha256));
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }

        // ⑤ object write + authority commit.
        if let Err(error) = self.objects.put(&bytes) {
            let rollback = self.rollback_file(&path, Some(&old.sha256));
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "object_write", error));
        }
        let record = self.new_file_record(&path, &sha256, bytes.len() as u64, written_by::AI);
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = self.rollback_file(&path, Some(&old.sha256));
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }

        // ⑥ index update (upsert deletes the old doc by path first).
        let index_ok = self.sync_index_after_commit(&[path.as_str()], &[]);
        if index_ok {
            self.clear_intent(&intent.id);
        }
        if body.len() >= crate::platform::LARGE_BODY_TRIM_THRESHOLD_BYTES {
            crate::platform::trim_allocator_after_large_body();
        }
        Ok(StoreOutcome {
            path,
            action: StoreAction::Updated,
            index_stale: index_stale(index_ok),
        })
    }

    /// `kb_rename`: new path + rewritten frontmatter + new object; target exists
    /// returns `E_CONFLICT` without auto-suffix.
    pub fn rename_note(&self, input: RenameInput) -> Result<StoreOutcome> {
        notes::validate_rename_input(&input)?;
        let source = self.validate_note_path(&input.path)?;
        let old = self.require_note(&source)?;
        let (mut frontmatter, body) = self.read_authoritative_note(&old)?;
        self.ensure_frontmatter_identity(&mut frontmatter, &source);

        if let Some(title) = input.title.as_deref() {
            frontmatter.title = notes::normalize_title(title)?;
        }
        if let Some(project) = input.project.as_deref() {
            frontmatter.project = notes::normalize_project(project)?;
        }
        frontmatter.updated = today_utc();

        let generated = notes::note_rel_path(&frontmatter.project, &frontmatter.title);
        // A case/NFC-only "rename" resolves to the same physical path: rewrite the
        // same file (frontmatter still changes) instead of reporting a conflict.
        let same_path = notes::collision_key(&generated) == notes::collision_key(&source);
        let target = if same_path {
            source.clone()
        } else {
            if self.target_occupied(&generated)? {
                return Err(GrainError::conflict(format!("改名目标已存在：{generated}"))
                    .with_context(ErrorContext {
                        path: Some(generated),
                        ..Default::default()
                    }));
            }
            generated
        };

        let bytes = notes::render_note(&frontmatter, &body);
        let sha256 = sha256_hex(&bytes);
        let target_display = target.clone();
        let same = target == source;

        // §10.2: pre-check before the rename intent writes anything.
        self.ensure_write_space()?;

        // The old file only disappears after the authority commit, so a crash
        // before that keeps the old path authoritative (rename intent drives it).
        let intent = self.insert_write_intent(
            intent_kind::RENAME,
            &source,
            Some(&target),
            Some(&sha256),
            Some(&old.sha256),
        )?;

        if let Err(error) = self.write_note_file(&target, &bytes) {
            let rollback = || {
                if same {
                    self.rollback_file(&source, Some(&old.sha256))
                } else {
                    self.remove_file(&target)
                }
            };
            return Err(self.abort_file_write(&intent.id, rollback, error).0);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = if same {
                self.rollback_file(&source, Some(&old.sha256))
            } else {
                self.remove_file(&target)
            };
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }

        if let Err(error) = self.objects.put(&bytes) {
            let rollback = if same {
                self.rollback_file(&source, Some(&old.sha256))
            } else {
                self.remove_file(&target)
            };
            return Err(self.abort_after_file_change(&intent.id, rollback, "object_write", error));
        }
        let record = self.new_file_record(&target, &sha256, bytes.len() as u64, written_by::AI);
        let deletes: Vec<String> = if same {
            Vec::new()
        } else {
            vec![source.clone()]
        };
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &deletes,
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = if same {
                self.rollback_file(&source, Some(&old.sha256))
            } else {
                self.remove_file(&target)
            };
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }

        // ⑥ index: delete the old path doc (unless identical) and upsert the new one.
        let index_ok = if same {
            self.sync_index_after_commit(&[target.as_str()], &[])
        } else {
            self.sync_index_after_commit(&[target.as_str()], &[source.as_str()])
        };

        // ⑦ remove the old working-tree file; a failure keeps the intent so
        // startup recovery retries this cleanup (rename is already authoritative).
        if !same {
            self.remove_file(&source)?;
        }
        if index_ok {
            self.clear_intent(&intent.id);
        }
        Ok(StoreOutcome {
            path: target_display,
            action: StoreAction::Renamed,
            index_stale: index_stale(index_ok),
        })
    }

    /// `kb_delete`: move to trash (never hard-delete), return trash id.
    pub fn delete_note(&self, path: &str) -> Result<DeleteOutcome> {
        let path = self.validate_note_path(path)?;
        let record = self.require_note(&path)?;
        if record.domain != Domain::Notes {
            return Err(GrainError::unsupported("P0 只支持删除 notes/ 下的笔记"));
        }

        // intent(delete, source=object, prepared)
        let intent =
            self.insert_write_intent(intent_kind::DELETE, &path, None, None, Some(&record.sha256))?;

        // Step 1 (own transaction): register the trash row first; the object is
        // referenced by `files` or `trash` at every point in time.
        let trash_record = TrashRecord {
            id: new_id(),
            path: path.clone(),
            domain: record.domain,
            sha256: record.sha256.clone(),
            size: record.size,
            deleted_at: now_rfc3339(),
            written_by: Some(written_by::AI.to_string()),
            reason: Some(trash_reason::USER_DELETE.to_string()),
        };
        let inserted = match self.authority.register_trash(&trash_record) {
            Ok(inserted) => inserted,
            Err(error) => {
                self.fail_intent(&intent.id, "trash_register");
                return Err(error);
            }
        };
        let trash_id = if inserted {
            trash_record.id.clone()
        } else {
            self.authority
                .find_trash_by_path_sha(&path, &record.sha256)?
                .map(|entry| entry.id)
                .unwrap_or_else(|| trash_record.id.clone())
        };

        // Remove the working-tree file, then mark file_written.
        if let Err(error) = self.remove_file(&path) {
            if inserted {
                let _ = self.authority.delete_trash(&trash_id);
            }
            self.fail_intent(&intent.id, "file_remove");
            return Err(error);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            // Restore the file from its authoritative object and abort.
            let rollback = self
                .objects
                .get(&record.sha256)
                .and_then(|bytes| self.write_note_file(&path, &bytes));
            if rollback.is_ok() && inserted {
                let _ = self.authority.delete_trash(&trash_id);
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }

        // Step 2 (single transaction): drop the files row + mark committed.
        self.authority
            .trash_and_remove_file(&trash_record, &intent.id)?;

        // Index cleanup; failure keeps `authority_committed` for recovery.
        let index_ok = self.sync_index_after_commit(&[], &[path.as_str()]);
        if index_ok {
            self.clear_intent(&intent.id);
        }
        Ok(DeleteOutcome {
            path,
            action: "deleted".to_string(),
            trash_id,
        })
    }

    /// Restore one trash entry by id; occupied target returns `E_CONFLICT`.
    ///
    /// Notes restore rebuilds the index; `domain=secrets` entries are
    /// authoritative files that never enter the index, so their restore reuses
    /// the same intent/trash path with no index step (design D2).
    pub fn restore_trash(&self, id: &str) -> Result<()> {
        let Some(entry) = self.authority.trash(id)? else {
            return Err(GrainError::not_found(format!("回收站条目不存在：{id}"))
                .with_reason("trash_not_found"));
        };
        let path = match entry.domain {
            Domain::Notes => self.validate_note_path(&entry.path)?,
            Domain::Secrets => crate::secrets::aad::normalize_entry_path(&entry.path)?,
        };
        // Conflict check precedes every side effect (no overwrite, no auto-suffix).
        if self.target_occupied(&path)? {
            return Err(
                GrainError::conflict(format!("恢复目标路径已被占用：{path}")).with_context(
                    ErrorContext {
                        path: Some(path),
                        ..Default::default()
                    },
                ),
            );
        }
        // The restore source is the authoritative object; verify it first.
        let bytes = self.read_object(&entry.sha256)?;
        let sha256 = sha256_hex(&bytes);
        if sha256 != entry.sha256 {
            return Err(GrainError::io_reason(
                "object_integrity",
                "回收站对象哈希不匹配，拒绝恢复",
            ));
        }

        // §10.2: pre-check before the restore intent (conflict/integrity checks
        // above are read-only and stay the first reported failures).
        self.ensure_write_space()?;

        let intent =
            self.insert_write_intent(intent_kind::RESTORE, &path, None, Some(&sha256), None)?;
        if let Err(error) = self.write_note_file(&path, &bytes) {
            return Err(self
                .abort_file_write(&intent.id, || self.remove_file(&path), error)
                .0);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = self.remove_file(&path);
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }
        let record = FileRecord {
            path: path.clone(),
            domain: entry.domain,
            sha256: sha256.clone(),
            size: bytes.len() as u64,
            written_by: written_by::RESTORE.to_string(),
            written_at: now_rfc3339(),
        };
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = self.remove_file(&path);
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }

        // Notes restore rebuilds the index before the trash row disappears; a
        // secrets restore has no index step at all (`§5.6`).
        let index_ok = if entry.domain == Domain::Notes {
            self.sync_index_after_commit(&[path.as_str()], &[])
        } else {
            true
        };
        if index_ok {
            self.authority.delete_trash(&entry.id)?;
            self.clear_intent(&intent.id);
        }
        Ok(())
    }

    /// Effective settings snapshot (`{values:{...}}`) or one key's value.
    pub fn settings_get(&self, key: Option<&str>) -> Result<Value> {
        let settings = self.current_settings()?;
        match key {
            Some(key) => Ok(settings.effective(key)),
            None => Ok(json!({ "values": json_values(&settings) })),
        }
    }

    /// Validate, persist atomically and return the effective settings snapshot.
    pub fn settings_set(&self, key: &str, value: Value) -> Result<Value> {
        if key.trim().is_empty() {
            return Err(GrainError::invalid_field("key", "设置键不能为空"));
        }
        let path = self.data_dir.settings_path();
        let mut settings = self.current_settings()?;
        settings.set(key, value)?;
        settings.save(&path)?;
        Ok(json!({
            "ok": true,
            "values": json_values(&settings),
        }))
    }
}

// --- shared write-path helpers --------------------------------------------

impl Engine {
    /// The path is authoritative input from a client: normalize then validate.
    fn validate_note_path(&self, path: &str) -> Result<String> {
        let normalized = notes::normalize_path(path)?;
        notes::validate_note_path(&normalized)?;
        Ok(normalized)
    }

    /// Resolve the content-write target path, auto-suffixing `-2`..`-999`.
    fn resolve_store_path(&self, project: &str, title: &str) -> Result<String> {
        let base = notes::note_rel_path(project, title);
        if !self.target_occupied(&base)? {
            return Ok(base);
        }
        for suffix in 2..=MAX_SLUG_SUFFIX {
            let candidate = notes::with_suffix(&base, suffix);
            if !self.target_occupied(&candidate)? {
                return Ok(candidate);
            }
        }
        Err(GrainError::conflict(format!(
            "同一 project 下同名文件已用尽 -2…-{MAX_SLUG_SUFFIX} 后缀：{base}"
        )))
    }

    /// True when a note path is already claimed by the authority or the disk.
    ///
    /// Path collisions are judged by NFC + Unicode casefold (§5.2) so Windows
    /// and Linux behave identically. Unregistered on-disk files also count as
    /// occupied: a content write must never clobber an external addition.
    fn target_occupied(&self, path: &str) -> Result<bool> {
        let key = notes::collision_key(path);
        if let Some((directory, _)) = path.rsplit_once('/') {
            let prefix = format!("{directory}/");
            for record in self.authority.files_under(&prefix)? {
                if notes::collision_key(&record.path) == key {
                    return Ok(true);
                }
            }
        }
        Ok(self.disk_target_taken(path))
    }

    /// Filesystem-level occupancy check that also catches case/NFC variants.
    pub(crate) fn disk_target_taken(&self, path: &str) -> bool {
        let absolute = self.data_dir.absolute(path);
        if absolute.exists() {
            return true;
        }
        let (Some(parent), Some(file_name)) = (absolute.parent(), absolute.file_name()) else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return false;
        };
        let folded = notes::fold_case(&file_name.to_string_lossy());
        entries
            .flatten()
            .any(|entry| notes::fold_case(&entry.file_name().to_string_lossy()) == folded)
    }

    /// `§10.2` write pre-check: refuse a content write with `E_IO
    /// context.reason=disk_full` **before** any intent/file/object/authority
    /// mutation when `available_space(data_dir) < storage.minFreeBytes`.
    ///
    /// Callers are the content-write entry points (`store_note`, `update_note`,
    /// `rename_note`, `restore_trash`, `secret_set`), which the daemon invokes on
    /// the single writer thread, so the check runs under the write lock and
    /// concurrent writes cannot bypass it. `backup import`/`share merge` (other
    /// changes) must call this same reusable method after acquiring the write
    /// lock and before their first write.
    ///
    /// `minFreeBytes=0` skips the check entirely; a failed probe logs the
    /// structured [`DISK_SPACE_UNKNOWN_EVENT`] and lets the OS `ENOSPC` path
    /// decide instead of treating "unknown" as "low".
    pub(crate) fn ensure_write_space(&self) -> Result<()> {
        let min_free = self.effective_settings().storage_min_free_bytes();
        if min_free == 0 {
            return Ok(());
        }
        self.ensure_write_space_with(min_free, fs2::available_space(self.data_dir.root()))
    }

    /// Decision core shared by the public pre-check and its unit tests (which
    /// inject a failing probe without depending on OS-specific volume errors).
    fn ensure_write_space_with(&self, min_free: u64, probe: std::io::Result<u64>) -> Result<()> {
        match check_write_space(probe, min_free) {
            WriteSpace::Enough => Ok(()),
            WriteSpace::Short { free, min_free } => Err(GrainError::io_reason(
                DISK_FULL_REASON,
                format!(
                    "磁盘剩余空间不足：可用 {free} 字节 < storage.minFreeBytes={min_free} 字节；\
                     请释放磁盘空间或调低 storage.minFreeBytes（grain settings set storage.minFreeBytes）"
                ),
            )),
            WriteSpace::Unknown => {
                self.log_disk_space_unknown("write");
                Ok(())
            }
        }
    }

    /// Structured `disk_space.unknown` log event (`§10.2`); never contains paths.
    pub(crate) fn log_disk_space_unknown(&self, source: &str) {
        let line = json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": DISK_SPACE_UNKNOWN_EVENT,
            "source": source,
            "reason": "available_space",
        });
        self.emit_log_line(&line.to_string());
    }

    /// Insert one intent row in the `prepared` state.
    pub(crate) fn insert_write_intent(
        &self,
        kind: &str,
        path: &str,
        target_path: Option<&str>,
        new_sha256: Option<&str>,
        old_sha256: Option<&str>,
    ) -> Result<IntentRecord> {
        self.insert_write_intent_as(
            kind,
            path,
            target_path,
            new_sha256,
            old_sha256,
            written_by::AI,
        )
    }

    /// [`Self::insert_write_intent`] with an explicit `written_by` (§5.4: the
    /// intent writer is decided when the intent is created and carried forward
    /// into `files.written_by`; `backup import` records `import`).
    pub(crate) fn insert_write_intent_as(
        &self,
        kind: &str,
        path: &str,
        target_path: Option<&str>,
        new_sha256: Option<&str>,
        old_sha256: Option<&str>,
        writer: &str,
    ) -> Result<IntentRecord> {
        // §10.3: a stuck sync window freezes business writes (E_BUSY) until the
        // window converges; every note/secret mutation starts here.
        self.ensure_sync_window_writable()?;
        let timestamp = now_rfc3339();
        let intent = IntentRecord {
            id: new_id(),
            kind: kind.to_string(),
            source: intent_source::OBJECT.to_string(),
            path: path.to_string(),
            target_path: target_path.map(str::to_string),
            new_sha256: new_sha256.map(str::to_string),
            old_sha256: old_sha256.map(str::to_string),
            written_by: writer.to_string(),
            state: intent_state::PREPARED.to_string(),
            reason: None,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        self.authority.insert_intent(&intent)?;
        Ok(intent)
    }

    /// Build a `files` row stamped now by the current writer.
    pub(crate) fn new_file_record(
        &self,
        path: &str,
        sha256: &str,
        size: u64,
        writer: &str,
    ) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            domain: Domain::Notes,
            sha256: sha256.to_string(),
            size,
            written_by: writer.to_string(),
            written_at: now_rfc3339(),
        }
    }

    /// Create the user skeleton on the first write, then atomically write bytes.
    pub(crate) fn write_note_file(&self, path: &str, bytes: &[u8]) -> Result<()> {
        if !self.data_dir.has_user_skeleton() {
            self.data_dir.ensure_user_skeleton()?;
        }
        let absolute = self.data_dir.absolute(path);
        platform::atomic_write(&absolute, bytes)?;
        // Plaintext password entries live under `secrets/` and must never be
        // group/world-readable (§8.3/§11.1). Generic note files keep their
        // existing mode; only the secret domain is re-hardened after the atomic
        // rename (new files would otherwise inherit 0644 on Linux).
        if path.starts_with("secrets/") {
            platform::set_private_perms(&absolute, false)?;
            platform::verify_private(&absolute, false)?;
        }
        Ok(())
    }

    pub(crate) fn remove_file(&self, path: &str) -> Result<()> {
        platform::remove_file_retry(&self.data_dir.absolute(path))
    }

    /// Restore `old_sha256` bytes (or delete the file when there is no old
    /// version) after a failed step. Used before the authority commit only.
    pub(crate) fn rollback_file(&self, path: &str, old_sha256: Option<&str>) -> Result<()> {
        match old_sha256 {
            Some(sha256) => {
                let bytes = self.read_object(sha256)?;
                let absolute = self.data_dir.absolute(path);
                platform::atomic_write(&absolute, &bytes)?;
                if path.starts_with("secrets/") {
                    platform::set_private_perms(&absolute, false)?;
                    platform::verify_private(&absolute, false)?;
                }
                Ok(())
            }
            None => self.remove_file(path),
        }
    }

    /// Roll back and clean up after a failed step before the authority commit.
    ///
    /// When the rollback itself fails the intent is deliberately kept in
    /// `file_written` so startup recovery finishes forward/backward (`§6.13`).
    pub(crate) fn abort_after_file_change(
        &self,
        intent_id: &str,
        rollback: Result<()>,
        reason: &str,
        error: GrainError,
    ) -> GrainError {
        if rollback.is_ok() {
            self.fail_intent(intent_id, reason);
        }
        error
    }

    /// Handle a step-④ (atomic file write) failure.
    ///
    /// A normal file-write failure means no bytes were published: drop the
    /// intent as before and report the error. `dir_fsync_failed` is different —
    /// the rename already published the new bytes and only the directory
    /// durability failed (`docs/architecture.md` §5.11/D7) — so the write MUST
    /// be rolled back like any post-change failure and MUST NOT be reported as
    /// success. If the rollback itself fails, keep the intent for recovery and
    /// mark the engine degraded.
    ///
    /// Returns the error to surface and whether the caller may clean up a trash
    /// row it registered before the write: `true` when no bytes were published
    /// or the rollback succeeded; `false` when the failed rollback left the
    /// intent (and therefore the trash reference) for recovery.
    pub(crate) fn abort_file_write(
        &self,
        intent_id: &str,
        rollback: impl FnOnce() -> Result<()>,
        error: GrainError,
    ) -> (GrainError, bool) {
        if error.reason() != Some(platform::DIR_FSYNC_FAILED_REASON) {
            self.fail_intent(intent_id, "file_write");
            return (error, true);
        }
        let rollback = rollback();
        let rolled_back = rollback.is_ok();
        if !rolled_back {
            self.mark_degraded("dir_fsync_failed_rollback");
        }
        (
            self.abort_after_file_change(intent_id, rollback, "file_write", error),
            rolled_back,
        )
    }

    /// Record a failure then drop the intent (failed intents are not retained;
    /// the daemon logs an `intent.failed` event from the returned error).
    pub(crate) fn fail_intent(&self, intent_id: &str, reason: &str) {
        let _ = self
            .authority
            .update_intent_state(intent_id, intent_state::FAILED, Some(reason));
        let _ = self.authority.delete_intent(intent_id);
    }

    pub(crate) fn clear_intent(&self, intent_id: &str) {
        let _ = self.authority.delete_intent(intent_id);
    }

    /// Register the previous version in the trash before an overwrite (§6.2).
    /// Returns `(trash id, was newly inserted)`; an existing idempotent row is
    /// reused so retries never duplicate trash entries.
    pub(crate) fn register_overwrite_trash(
        &self,
        old: &FileRecord,
    ) -> Result<(Option<String>, bool)> {
        self.register_overwrite_trash_as(old, written_by::AI)
    }

    /// [`Self::register_overwrite_trash`] with an explicit `written_by` (the
    /// trash row records who overwrote the previous version; `backup import`
    /// uses `import`).
    pub(crate) fn register_overwrite_trash_as(
        &self,
        old: &FileRecord,
        writer: &str,
    ) -> Result<(Option<String>, bool)> {
        let record = TrashRecord {
            id: new_id(),
            path: old.path.clone(),
            domain: old.domain,
            sha256: old.sha256.clone(),
            size: old.size,
            deleted_at: now_rfc3339(),
            written_by: Some(writer.to_string()),
            reason: Some(trash_reason::OVERWRITE.to_string()),
        };
        let inserted = self.authority.register_trash(&record)?;
        if inserted {
            Ok((Some(record.id), true))
        } else {
            let existing = self
                .authority
                .find_trash_by_path_sha(&old.path, &old.sha256)?
                .map(|entry| entry.id);
            Ok((existing, false))
        }
    }

    pub(crate) fn cleanup_trash(&self, was_inserted: bool, id: Option<&str>) {
        if was_inserted {
            if let Some(id) = id {
                let _ = self.authority.delete_trash(id);
            }
        }
    }

    /// Batch step ⑥ for import-style writes (`§6.1` ⑥: 批量导入/合并按批提交):
    /// upsert every note doc (`Tantivy` delete-by-path + add) + its `notes_scan`
    /// row, then commit once and reload the reader.
    ///
    /// Mirrors [`Self::sync_index_after_commit`]: an index failure never fails
    /// the authoritative write; the caller keeps the `authority_committed`
    /// intents so startup recovery repairs the index (`§6.13`).
    pub(crate) fn sync_index_after_commit_batch(&self, upserts: &[String]) -> bool {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            for path in upserts {
                let record = self.authority.file(path)?.ok_or_else(|| {
                    GrainError::io_reason("index", format!("索引补写时权威记录缺失：{path}"))
                })?;
                let bytes = self.objects.get(&record.sha256)?;
                let document = search::index_doc_for(path, &bytes, &self.settings)?;
                self.index.upsert_document(&document)?;
            }
            self.index.commit_and_reload()
        }));
        match outcome {
            Ok(Ok(())) => {
                let payload = serde_json::json!({
                    "commitMs": self.index.last_commit_ms(),
                    "docs": upserts.len(),
                });
                self.emit_log_line(&format!("index.commit.timing {payload}"));
                true
            }
            Ok(Err(_)) | Err(_) => false,
        }
    }

    /// Publish one authoritative content entry with an explicit writer
    /// (`backup import`): intent(prepared) → overwrite trash → atomic file →
    /// object → authority commit (leaving the intent `authority_committed`).
    ///
    /// The caller owns the index step and therefore the decision to clear the
    /// returned intent: on batch-index success it clears it, on failure it
    /// leaves it so startup recovery converges (`§6.13`).
    pub(crate) fn commit_authoritative_write(
        &self,
        spec: AuthoritativeWrite<'_>,
    ) -> Result<String> {
        let sha256 = sha256_hex(spec.bytes);
        let old_sha = spec.old.map(|record| record.sha256.as_str());
        // §5.4: the intent writer decides `files.written_by` on forward roll.
        let intent = self.insert_write_intent_as(
            intent_kind::WRITE,
            spec.path,
            None,
            Some(&sha256),
            old_sha,
            spec.written_by,
        )?;
        // An overwrite keeps the previous version recoverable (§6.2/§6.8).
        let (trash_id, trash_inserted) = match spec.old {
            Some(old) => match self.register_overwrite_trash_as(old, spec.written_by) {
                Ok(result) => result,
                Err(error) => {
                    self.fail_intent(&intent.id, "trash_register");
                    return Err(error);
                }
            },
            None => (None, false),
        };
        if let Err(error) = self.write_note_file(spec.path, spec.bytes) {
            let (error, cleanup_allowed) = self.abort_file_write(
                &intent.id,
                || match spec.old {
                    Some(old) => self.rollback_file(spec.path, Some(&old.sha256)),
                    None => self.remove_file(spec.path),
                },
                error,
            );
            if cleanup_allowed {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(error);
        }
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = match spec.old {
                Some(old) => self.rollback_file(spec.path, Some(&old.sha256)),
                None => self.remove_file(spec.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }
        if let Err(error) = self.objects.put(spec.bytes) {
            let rollback = match spec.old {
                Some(old) => self.rollback_file(spec.path, Some(&old.sha256)),
                None => self.remove_file(spec.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "object_write", error));
        }
        let record = FileRecord {
            path: spec.path.to_string(),
            domain: spec.domain,
            sha256,
            size: spec.bytes.len() as u64,
            written_by: spec.written_by.to_string(),
            written_at: now_rfc3339(),
        };
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = match spec.old {
                Some(old) => self.rollback_file(spec.path, Some(&old.sha256)),
                None => self.remove_file(spec.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }
        Ok(intent.id)
    }

    /// Read the authoritative bytes of a registered note and parse them.
    fn read_authoritative_note(&self, record: &FileRecord) -> Result<(Frontmatter, String)> {
        let bytes = self.read_object(&record.sha256)?;
        let parsed = notes::parse_note(&bytes);
        let Some(frontmatter) = parsed.frontmatter else {
            return Err(GrainError::io_reason(
                "note_unparseable",
                format!("权威内容缺少可解析的 frontmatter：{}", record.path),
            ));
        };
        Ok((frontmatter, parsed.body))
    }

    /// Object read that marks the engine degraded on integrity failures (§5.5).
    pub(crate) fn read_object(&self, sha256: &str) -> Result<Vec<u8>> {
        match self.objects.get(sha256) {
            Ok(bytes) => Ok(bytes),
            Err(error) => {
                if error.reason() == Some("object_integrity") {
                    self.mark_degraded("object_integrity");
                }
                Err(error)
            }
        }
    }

    /// Fill missing title/project from the path so a hand-damaged frontmatter
    /// does not make update/rename fail without an actionable error.
    fn ensure_frontmatter_identity(&self, frontmatter: &mut Frontmatter, path: &str) {
        if frontmatter.project.is_empty() {
            if let Some(project) = path.split('/').nth(1) {
                frontmatter.project = project.to_string();
            }
        }
        if frontmatter.title.is_empty() {
            if let Some(file) = path.rsplit('/').next() {
                frontmatter.title = file.trim_end_matches(".md").to_string();
            }
        }
    }

    fn require_note(&self, path: &str) -> Result<FileRecord> {
        match self.authority.file(path)? {
            Some(record) => Ok(record),
            None => Err(
                GrainError::not_found(format!("笔记不存在：{path}")).with_context(ErrorContext {
                    path: Some(path.to_string()),
                    ..Default::default()
                }),
            ),
        }
    }

    /// Push the authoritative version into the index.
    ///
    /// The index is a rebuildable cache: neither an `Err` nor a panic in the
    /// index layer may fail a write whose file+authority commit already
    /// happened. The intent stays `authority_committed` so recovery can finish.
    fn sync_index_after_commit(&self, upserts: &[&str], deletes: &[&str]) -> bool {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            for path in deletes {
                self.index.delete_document(path)?;
            }
            for path in upserts {
                let record = self.authority.file(path)?.ok_or_else(|| {
                    GrainError::io_reason("index", format!("索引补写时权威记录缺失：{path}"))
                })?;
                let bytes = self.objects.get(&record.sha256)?;
                let document = search::index_doc_for(path, &bytes, &self.settings)?;
                self.index.upsert_document(&document)?;
            }
            self.index.commit_and_reload()
        }));
        match outcome {
            Ok(Ok(())) => {
                let payload = serde_json::json!({
                    "commitMs": self.index.last_commit_ms(),
                    "docs": upserts.len(),
                });
                self.emit_log_line(&format!("index.commit.timing {payload}"));
                true
            }
            Ok(Err(_)) | Err(_) => false,
        }
    }

    /// Settings currently persisted on disk (falling back to the in-memory copy
    /// when `settings.json` does not exist yet).
    fn current_settings(&self) -> Result<Settings> {
        let path = self.data_dir.settings_path();
        if path.is_file() {
            Settings::load(&path)
        } else {
            Ok(self.settings.clone())
        }
    }
}

/// `Some(true)` mirrors the wire contract for an index that needs repair.
fn index_stale(ok: bool) -> Option<bool> {
    if ok {
        None
    } else {
        Some(true)
    }
}

fn json_values(settings: &Settings) -> serde_json::Map<String, Value> {
    let mut values = serde_json::Map::new();
    for (key, value) in settings.effective_values() {
        values.insert(key, value);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{
        intent_kind, intent_source, intent_state, written_by, FileRecord, IntentRecord,
    };
    use crate::config::Settings;
    use crate::layout::{now_rfc3339, today_utc, DataDir};
    use crate::notes;
    use crate::objects::sha256_hex;
    use crate::types::{Domain, HealthState};
    use serde_json::json;
    use tempfile::tempdir;

    struct Harness {
        _dir: tempfile::TempDir,
        engine: Engine,
    }

    fn engine() -> Harness {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
        engine.set_lifecycle(HealthState::Ready);
        Harness { _dir: dir, engine }
    }

    /// Engine opened with a persisted `settings.json` (the write pre-check reads
    /// the effective settings, so tests can force the low-space branch without
    /// filling a real disk).
    fn engine_with_settings(mutate: impl FnOnce(&mut Settings)) -> Harness {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        // Create `.grain/` with private permissions before `Settings::save`
        // (a plain `create_dir_all` would leave it 0755 on Linux and the engine
        // correctly refuses to open a non-private data directory).
        data.ensure_runtime().unwrap();
        let mut settings = Settings::new();
        mutate(&mut settings);
        settings.save(&data.settings_path()).unwrap();
        let engine = Engine::open(data).unwrap();
        engine.set_lifecycle(HealthState::Ready);
        Harness { _dir: dir, engine }
    }

    /// 1 TiB is the documented maximum of `storage.minFreeBytes`, far above any
    /// temporary-volume free space: the pre-check fails deterministically without
    /// creating a full disk (real ENOSPC is ❌ not simulated).
    fn block_all_writes(engine: &Engine) {
        let mut settings =
            Settings::load(&engine.data_dir().settings_path()).unwrap_or_else(|_| Settings::new());
        settings
            .set("storage.minFreeBytes", json!(1024u64 * 1024 * 1024 * 1024))
            .unwrap();
        settings.save(&engine.data_dir().settings_path()).unwrap();
    }

    fn count_files(dir: &std::path::Path) -> usize {
        let mut stack = vec![dir.to_path_buf()];
        let mut count = 0usize;
        while let Some(current) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else {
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

    /// A rejected pre-check must leave no file/object/authority row/intent and
    /// must not create the `notes/`/`secrets/` skeleton.
    fn assert_no_content_residue(engine: &Engine, what: &str) {
        assert!(
            engine.authority.files().unwrap().is_empty(),
            "{what}: authority files rows"
        );
        assert!(
            engine.authority.intents().unwrap().is_empty(),
            "{what}: intents"
        );
        assert!(
            !engine.data_dir().notes_dir().exists(),
            "{what}: notes/ skeleton"
        );
        assert!(
            !engine.data_dir().secrets_dir().exists(),
            "{what}: secrets/ skeleton"
        );
        assert_eq!(
            count_files(&engine.data_dir().objects_dir()),
            0,
            "{what}: objects"
        );
    }

    fn assert_disk_full(error: &GrainError, what: &str) {
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{what}: {error}");
        assert_eq!(error.reason(), Some("disk_full"), "{what}: {error}");
        assert_eq!(error.exit_code(), 3, "{what}: E_IO exits 3");
        assert!(
            error.message.contains("storage.minFreeBytes"),
            "{what}: message must be actionable: {}",
            error.message
        );
    }

    #[test]
    fn write_precheck_rejects_store_with_e_io_disk_full_and_no_residue() {
        let harness = engine_with_settings(|settings| {
            settings
                .set("storage.minFreeBytes", json!(1024u64 * 1024 * 1024 * 1024))
                .unwrap();
        });
        let engine = &harness.engine;
        let error = engine
            .store_note(store_input("空间不足", "body"))
            .unwrap_err();
        assert_disk_full(&error, "store rejected");
        assert_no_content_residue(engine, "store rejection");
        // Machine-readable evidence line for the preflight collector
        // (preflight/p2-disk-quota/collect-evidence.ps1, `--nocapture`).
        println!(
            "DISK_QUOTA_EVIDENCE store code={} reason={} files={} intents={} notesSkeleton={} objects={}",
            error.code.as_str(),
            error.reason().unwrap_or("<none>"),
            engine.authority.files().unwrap().len(),
            engine.authority.intents().unwrap().len(),
            engine.data_dir().notes_dir().exists(),
            count_files(&engine.data_dir().objects_dir()),
        );
        // Reads stay available and unaffected.
        let list = engine
            .list_notes(&crate::types::ListQuery::default())
            .unwrap();
        assert_eq!(list.total, 0);
    }

    #[test]
    fn write_precheck_rejects_update_rename_restore_without_side_effects() {
        let harness = engine();
        let engine = &harness.engine;
        engine.rebuild_index(false).unwrap();
        let kept = engine
            .store_note(store_input("保留标题", "保留正文"))
            .unwrap()
            .path;
        let trashed = engine
            .store_note(store_input("待恢复标题", "待恢复正文"))
            .unwrap();
        let trash_id = engine.delete_note(&trashed.path).unwrap().trash_id;
        block_all_writes(engine);

        let bytes_before = std::fs::read(engine.data_dir().absolute(&kept)).unwrap();
        let files_before = engine.authority.files().unwrap().len();
        let trash_before = engine.authority.trash_count().unwrap();

        let update_error = engine
            .update_note(UpdateInput {
                path: kept.clone(),
                body: Some("新正文".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_disk_full(&update_error, "update rejected");
        assert_eq!(
            std::fs::read(engine.data_dir().absolute(&kept)).unwrap(),
            bytes_before,
            "update must not rewrite the file"
        );
        assert_eq!(engine.authority.files().unwrap().len(), files_before);

        let rename_error = engine
            .rename_note(RenameInput {
                path: kept.clone(),
                title: Some("改名标题".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_disk_full(&rename_error, "rename rejected");
        assert!(engine.data_dir().absolute(&kept).is_file());
        assert!(
            !engine
                .data_dir()
                .absolute("notes/grain/改名标题.md")
                .exists(),
            "rename must not create the target"
        );
        assert_eq!(engine.authority.files().unwrap().len(), files_before);

        let restore_error = engine.restore_trash(&trash_id).unwrap_err();
        assert_disk_full(&restore_error, "restore rejected");
        assert_eq!(engine.authority.trash_count().unwrap(), trash_before);
        assert!(
            !engine.data_dir().absolute(&trashed.path).exists(),
            "restore must not recreate the file"
        );
        assert!(
            engine.authority.intents().unwrap().is_empty(),
            "no intent may be created by a rejected write"
        );
    }

    #[test]
    fn zero_min_free_bytes_skips_the_precheck() {
        let harness = engine_with_settings(|settings| {
            settings.set("storage.minFreeBytes", json!(0)).unwrap();
        });
        let outcome = harness
            .engine
            .store_note(store_input("零值设置", "body"))
            .unwrap();
        assert_eq!(outcome.action, StoreAction::Created);
        assert!(harness.engine.data_dir().absolute(&outcome.path).is_file());
    }

    /// Two concurrent content writes under a low threshold are both rejected and
    /// neither leaves a partial intent/file (§10.2 concurrency scenario).
    #[test]
    fn concurrent_writes_are_all_rejected_without_residue() {
        let harness = engine_with_settings(|settings| {
            settings
                .set("storage.minFreeBytes", json!(1024u64 * 1024 * 1024 * 1024))
                .unwrap();
        });
        let engine = &harness.engine;
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| engine.store_note(store_input("并发A", "a")));
            let second = scope.spawn(|| engine.store_note(store_input("并发B", "b")));
            (first.join().unwrap(), second.join().unwrap())
        });
        for result in [results.0, results.1] {
            let error = result.unwrap_err();
            assert_disk_full(&error, "concurrent rejection");
        }
        assert_no_content_residue(engine, "concurrent rejection");
    }

    /// A failing `available_space` probe must not turn into "permanently
    /// read-only": the write is allowed through and `disk_space.unknown` is
    /// logged (§10.2). The probe result is injected so the decision is testable
    /// on both platforms (Windows `fs2` queries the volume and rarely fails for
    /// an existing path; Linux statvfs can return ENOENT).
    #[test]
    fn write_precheck_probe_failure_is_logged_and_allowed() {
        let harness = engine_with_settings(|settings| {
            settings.set("storage.minFreeBytes", json!(1)).unwrap();
        });
        harness
            .engine
            .ensure_write_space_with(
                1,
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            )
            .expect("unknown free space must not block the write");
        let log = std::fs::read_to_string(harness.engine.data_dir().daemon_log_path()).unwrap();
        assert!(
            log.contains("\"event\":\"disk_space.unknown\""),
            "missing disk_space.unknown event: {log}"
        );
        assert!(log.contains("\"source\":\"write\""));
    }

    fn store_input(title: &str, body: &str) -> StoreInput {
        StoreInput {
            title: title.to_string(),
            project: "grain".to_string(),
            keywords: vec!["demo".to_string()],
            body: body.to_string(),
            ..Default::default()
        }
    }

    /// Read back through the authoritative record + object (the read path is
    /// owned by another workstream; this asserts the write side end-to-end).
    fn read_note(engine: &Engine, path: &str) -> (Frontmatter, String) {
        let record = engine.authority.file(path).unwrap().unwrap();
        let bytes = engine.objects.get(&record.sha256).unwrap();
        let parsed = notes::parse_note(&bytes);
        (parsed.frontmatter.unwrap(), parsed.body)
    }

    #[test]
    fn store_emits_commit_timing_event() {
        let harness = engine();
        harness.engine.rebuild_index(false).unwrap();
        harness
            .engine
            .store_note(store_input("Timing", "small body"))
            .unwrap();
        let log = std::fs::read_to_string(harness.engine.data_dir().daemon_log_path()).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("index.commit.timing"))
            .expect("commit timing event");
        let payload = line
            .split_once("index.commit.timing ")
            .expect("event marker")
            .1;
        let value: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert!(value["commitMs"].as_f64().unwrap() >= 0.0);
        assert_eq!(value["docs"], 1);
        assert!(!line.contains("small body"), "body must not be logged");
    }

    #[test]
    fn store_then_read_back_returns_original_content() {
        let harness = engine();
        let outcome = harness
            .engine
            .store_note(StoreInput {
                title: "GORM 连接池泄漏排查".to_string(),
                project: "Grain".to_string(),
                keywords: vec![
                    "Connection Pool Leak".to_string(),
                    "连接耗尽".to_string(),
                    "connection pool leak".to_string(),
                ],
                note_type: Some("Experience".to_string()),
                tags: vec!["GORM".to_string()],
                body: "正文 Markdown。\n第二行".to_string(),
                created: Some("2026-12-04".to_string()),
            })
            .unwrap();
        assert_eq!(outcome.action, StoreAction::Created);
        assert_eq!(outcome.path, "notes/grain/GORM 连接池泄漏排查.md");
        assert!(harness.engine.data_dir().absolute(&outcome.path).is_file());

        let (frontmatter, body) = read_note(&harness.engine, &outcome.path);
        assert_eq!(frontmatter.title, "GORM 连接池泄漏排查");
        assert_eq!(frontmatter.project, "grain");
        assert_eq!(frontmatter.note_type.as_deref(), Some("Experience"));
        assert_eq!(frontmatter.tags, vec!["gorm"]);
        // Keywords keep their original spelling/case (`§5.6` keywords_display);
        // only tags/project are NFKC+lowercased.
        assert_eq!(
            frontmatter.keywords,
            vec!["Connection Pool Leak", "连接耗尽", "connection pool leak"]
        );
        assert_eq!(frontmatter.created, "2026-12-04");
        assert_eq!(frontmatter.updated, today_utc());
        assert_eq!(body, "正文 Markdown。\n第二行");
        // User skeleton is created by the first write.
        assert!(harness.engine.data_dir().has_user_skeleton());
    }

    #[test]
    fn keywords_keep_original_case_while_tags_are_normalized() {
        // `§5.6`: tags/project are NFKC+lowercased, keywords_display is the
        // original text; `kb_get` must return the original keywords too.
        let harness = engine();
        let stored = harness
            .engine
            .store_note(StoreInput {
                title: "Demo".to_string(),
                project: "Grain".to_string(),
                keywords: vec![
                    "  MaxOpenConns ".to_string(),
                    "connection pool leak".to_string(),
                    "MaxOpenConns".to_string(),
                ],
                tags: vec!["GORM".to_string()],
                ..Default::default()
            })
            .unwrap();
        let note = harness.engine.get_note(&stored.path).unwrap();
        assert_eq!(
            note.keywords,
            vec!["MaxOpenConns", "connection pool leak"],
            "keywords are trimmed/deduped but keep case"
        );
        assert_eq!(note.tags, vec!["gorm"]);
        assert_eq!(note.project, "grain");

        let updated = harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                keywords: Some(vec!["Tantivy".to_string(), "索引".to_string()]),
                ..Default::default()
            })
            .unwrap();
        let note = harness.engine.get_note(&updated.path).unwrap();
        assert_eq!(note.keywords, vec!["Tantivy", "索引"]);
    }

    #[test]
    fn store_auto_suffixes_case_and_nfc_collisions() {
        let harness = engine();
        let first = harness
            .engine
            .store_note(store_input("Demo", "one"))
            .unwrap();
        assert_eq!(first.path, "notes/grain/Demo.md");
        let second = harness
            .engine
            .store_note(store_input("demo", "two"))
            .unwrap();
        assert_eq!(second.path, "notes/grain/demo-2.md");
        let third = harness
            .engine
            .store_note(store_input("DEMO", "three"))
            .unwrap();
        assert_eq!(third.path, "notes/grain/DEMO-3.md");
        assert_eq!(harness.engine.authority.file_count().unwrap(), 3);
    }

    #[test]
    fn store_invalid_input_has_no_side_effects() {
        let harness = engine();
        let mut input = store_input("Demo", "body");
        input.body = "bad\u{0001}body".to_string();
        let error = harness.engine.store_note(input).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid);
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(!harness.engine.data_dir().notes_dir().exists());

        let mut input = store_input("Demo", "body");
        input.keywords.clear();
        assert!(harness.engine.store_note(input).is_err());
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
    }

    #[test]
    fn oversized_body_is_rejected_without_side_effects() {
        let harness = engine();
        let mut input = store_input("Demo", "");
        input.body = "a".repeat(crate::constants::MAX_BODY_BYTES + 1);
        let error = harness.engine.store_note(input).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid);
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("body")
        );
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
    }

    #[test]
    fn update_changes_title_body_and_refreshes_updated_without_moving_path() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Old Title", "old body"))
            .unwrap();
        let outcome = harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                title: Some("New Title".to_string()),
                body: Some("new body".to_string()),
                tags: Some(vec!["Rust".to_string()]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(outcome.action, StoreAction::Updated);
        assert_eq!(outcome.path, stored.path);
        let (frontmatter, body) = read_note(&harness.engine, &outcome.path);
        assert_eq!(frontmatter.title, "New Title");
        assert_eq!(frontmatter.tags, vec!["rust"]);
        assert_eq!(frontmatter.updated, today_utc());
        assert_eq!(body, "new body");
        // The title change alone must not move the file.
        assert!(harness.engine.data_dir().absolute(&stored.path).is_file());
    }

    #[test]
    fn update_preserves_unknown_frontmatter_keys() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        // Simulate a note that carried unknown frontmatter keys by rewriting the
        // authoritative bytes and record.
        let record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .unwrap();
        let (mut frontmatter, body) = read_note(&harness.engine, &stored.path);
        frontmatter.unknown = vec![
            ("custom_field".to_string(), json!("kept")),
            ("rating".to_string(), json!(5)),
        ];
        let bytes = notes::render_note(&frontmatter, &body);
        let sha256 = sha256_hex(&bytes);
        harness.engine.objects.put(&bytes).unwrap();
        harness
            .engine
            .authority
            .upsert_file(&FileRecord {
                path: stored.path.clone(),
                domain: Domain::Notes,
                sha256: sha256.clone(),
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: record.written_at,
            })
            .unwrap();

        harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                body: Some("updated body".to_string()),
                ..Default::default()
            })
            .unwrap();
        let (updated, body) = read_note(&harness.engine, &stored.path);
        assert_eq!(body, "updated body");
        assert_eq!(updated.unknown, frontmatter.unknown);
    }

    #[test]
    fn update_missing_note_returns_not_found_and_invalid_body_is_rejected() {
        let harness = engine();
        let error = harness
            .engine
            .update_note(UpdateInput {
                path: "notes/grain/missing.md".to_string(),
                body: Some("x".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);

        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        let (before, _) = read_note(&harness.engine, &stored.path);
        let error = harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                body: Some("bad\u{0007}".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid);
        // Existing note unchanged (authority record and file bytes untouched).
        let (after, _) = read_note(&harness.engine, &stored.path);
        assert_eq!(before, after);
    }

    #[test]
    fn rename_moves_path_rewrites_frontmatter_and_removes_old_file() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(StoreInput {
                title: "Old".to_string(),
                project: "grain".to_string(),
                keywords: vec!["demo".to_string()],
                ..Default::default()
            })
            .unwrap();
        let outcome = harness
            .engine
            .rename_note(RenameInput {
                path: stored.path.clone(),
                title: Some("New".to_string()),
                project: Some("OtherProject".to_string()),
            })
            .unwrap();
        assert_eq!(outcome.action, StoreAction::Renamed);
        assert_eq!(outcome.path, "notes/otherproject/New.md");

        assert!(harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .is_none());
        assert!(harness
            .engine
            .authority
            .file(&outcome.path)
            .unwrap()
            .is_some());
        assert!(!harness.engine.data_dir().absolute(&stored.path).exists());
        assert!(harness.engine.data_dir().absolute(&outcome.path).is_file());

        let (frontmatter, _) = read_note(&harness.engine, &outcome.path);
        assert_eq!(frontmatter.title, "New");
        assert_eq!(frontmatter.project, "otherproject");
        assert_eq!(frontmatter.updated, today_utc());
    }

    #[test]
    fn rename_target_conflict_returns_conflict_without_auto_suffix() {
        let harness = engine();
        let first = harness
            .engine
            .store_note(store_input("Taken", "one"))
            .unwrap();
        let second = harness
            .engine
            .store_note(store_input("Source", "two"))
            .unwrap();
        let error = harness
            .engine
            .rename_note(RenameInput {
                path: second.path.clone(),
                title: Some("taken".to_string()),
                project: None,
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        // Both notes stay where they were; no suffix file was created.
        assert!(harness
            .engine
            .authority
            .file(&first.path)
            .unwrap()
            .is_some());
        assert!(harness
            .engine
            .authority
            .file(&second.path)
            .unwrap()
            .is_some());
        assert_eq!(harness.engine.authority.file_count().unwrap(), 2);
    }

    #[test]
    fn rename_missing_source_returns_not_found() {
        let harness = engine();
        let error = harness
            .engine
            .rename_note(RenameInput {
                path: "notes/grain/missing.md".to_string(),
                title: Some("New".to_string()),
                project: None,
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
    }

    #[test]
    fn rename_that_keeps_the_slug_rewrites_the_same_path() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        let outcome = harness
            .engine
            .rename_note(RenameInput {
                path: stored.path.clone(),
                title: Some("demo".to_string()),
                project: None,
            })
            .unwrap();
        // Case/NFC-only rename is the same physical path; frontmatter still changes.
        assert_eq!(outcome.path, stored.path);
        let (frontmatter, _) = read_note(&harness.engine, &outcome.path);
        assert_eq!(frontmatter.title, "demo");
        assert_eq!(harness.engine.authority.file_count().unwrap(), 1);
    }

    #[test]
    fn delete_moves_to_trash_and_restore_brings_it_back() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body text"))
            .unwrap();
        let deleted = harness.engine.delete_note(&stored.path).unwrap();
        assert_eq!(deleted.action, "deleted");
        assert_eq!(deleted.path, stored.path);
        assert!(harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .is_none());
        assert!(!harness.engine.data_dir().absolute(&stored.path).exists());
        assert!(harness
            .engine
            .authority
            .trash(&deleted.trash_id)
            .unwrap()
            .is_some());

        // The object is retained by the trash row, so restore can read it.
        let entry = harness
            .engine
            .authority
            .trash(&deleted.trash_id)
            .unwrap()
            .unwrap();
        assert!(harness.engine.objects.has(&entry.sha256));

        harness.engine.restore_trash(&deleted.trash_id).unwrap();
        assert!(harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .is_some());
        assert!(harness.engine.data_dir().absolute(&stored.path).is_file());
        // The trash row is removed only after the index update succeeded; when
        // the index is still pending it stays for recovery to clear (§6.2).
        if harness
            .engine
            .authority
            .trash(&deleted.trash_id)
            .unwrap()
            .is_some()
        {
            assert!(harness
                .engine
                .authority
                .intents()
                .unwrap()
                .iter()
                .any(|intent| intent.kind == intent_kind::RESTORE));
        }
        let (frontmatter, body) = read_note(&harness.engine, &stored.path);
        assert_eq!(frontmatter.title, "Demo");
        assert_eq!(body, "body text");
    }

    #[test]
    fn restore_conflicts_when_target_is_occupied() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        let deleted = harness.engine.delete_note(&stored.path).unwrap();
        // Recreate a different note at the same path.
        harness
            .engine
            .store_note(store_input("Demo", "other body"))
            .unwrap();
        let error = harness.engine.restore_trash(&deleted.trash_id).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Conflict);
        // Conflict has no side effects: the replacement note is intact.
        let (_, body) = read_note(&harness.engine, &stored.path);
        assert_eq!(body, "other body");
        assert!(harness
            .engine
            .authority
            .trash(&deleted.trash_id)
            .unwrap()
            .is_some());
    }

    #[test]
    fn delete_missing_and_restore_unknown_return_not_found() {
        let harness = engine();
        let error = harness
            .engine
            .delete_note("notes/grain/missing.md")
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::NotFound);
        assert!(harness.engine.restore_trash("unknown-id").is_err());
    }

    #[test]
    fn delete_removes_only_the_target_file_and_keeps_siblings() {
        let harness = engine();
        let first = harness
            .engine
            .store_note(store_input("First", "a"))
            .unwrap();
        let second = harness
            .engine
            .store_note(store_input("Second", "b"))
            .unwrap();
        harness.engine.delete_note(&first.path).unwrap();
        assert!(harness
            .engine
            .authority
            .file(&second.path)
            .unwrap()
            .is_some());
        assert!(harness.engine.data_dir().absolute(&second.path).is_file());
    }

    #[test]
    fn settings_round_trip_and_validation() {
        let harness = engine();
        let snapshot = harness.engine.settings_get(None).unwrap();
        assert_eq!(snapshot["values"]["daemon.port"], json!(47821));

        let updated = harness
            .engine
            .settings_set("daemon.port", json!(47900))
            .unwrap();
        assert_eq!(updated["ok"], json!(true));
        assert_eq!(updated["values"]["daemon.port"], json!(47900));
        assert_eq!(
            harness.engine.settings_get(Some("daemon.port")).unwrap(),
            json!(47900)
        );
        // Persisted to settings.json.
        assert!(harness.engine.data_dir().settings_path().is_file());

        let error = harness
            .engine
            .settings_set("daemon.port", json!(0))
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid);
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("daemon.port")
        );

        // Unknown keys are preserved and round-trip through the file.
        harness
            .engine
            .settings_set("custom.flag", json!(true))
            .unwrap();
        assert_eq!(
            harness.engine.settings_get(Some("custom.flag")).unwrap(),
            json!(true)
        );
    }

    #[test]
    fn write_path_intents_are_cleared_or_left_only_for_index_repair() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        let renamed = harness
            .engine
            .rename_note(RenameInput {
                path: stored.path,
                title: Some("Renamed".to_string()),
                project: None,
            })
            .unwrap();
        // When the index is usable the write clears its intent; otherwise the
        // intent stays `authority_committed` so recovery can finish the index.
        let intents = harness.engine.authority.intents().unwrap();
        if renamed.index_stale.is_none() {
            assert!(intents.is_empty(), "{intents:?}");
        } else {
            assert!(!intents.is_empty());
            assert!(intents
                .iter()
                .all(|intent| intent.state == intent_state::AUTHORITY_COMMITTED));
        }
    }

    #[test]
    fn pending_intent_from_authority_committed_is_left_for_recovery() {
        // Simulate a crash after the authority commit but before the index was
        // consistent: the intent must stay visible to recovery and must not
        // corrupt the file/authority state.
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        harness
            .engine
            .authority
            .insert_intent(&IntentRecord {
                id: "crash-intent".to_string(),
                kind: intent_kind::WRITE.to_string(),
                source: intent_source::OBJECT.to_string(),
                path: stored.path.clone(),
                target_path: None,
                new_sha256: Some("a".repeat(64)),
                old_sha256: None,
                written_by: written_by::AI.to_string(),
                state: intent_state::AUTHORITY_COMMITTED.to_string(),
                reason: None,
                created_at: now_rfc3339(),
                updated_at: now_rfc3339(),
            })
            .unwrap();
        let record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .unwrap();
        assert!(harness.engine.objects.has(&record.sha256));
        let intents = harness.engine.authority.intents().unwrap();
        let crash = intents
            .iter()
            .find(|intent| intent.id == "crash-intent")
            .unwrap();
        assert_eq!(crash.state, intent_state::AUTHORITY_COMMITTED);
        assert!(intents
            .iter()
            .filter(|intent| intent.id != "crash-intent")
            .all(|intent| intent.state == intent_state::AUTHORITY_COMMITTED));
    }

    #[test]
    fn body_crlf_is_normalized_and_bom_is_not_emitted() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "line1\r\nline2\rend"))
            .unwrap();
        let record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .unwrap();
        let bytes = harness.engine.objects.get(&record.sha256).unwrap();
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains('\r'));
        let (_, body) = read_note(&harness.engine, &stored.path);
        assert_eq!(body, "line1\nline2\nend");
    }

    #[test]
    fn store_does_not_clobber_unregistered_external_file() {
        let harness = engine();
        harness.engine.data_dir().ensure_user_skeleton().unwrap();
        let external = harness.engine.data_dir().absolute("notes/grain/Demo.md");
        std::fs::create_dir_all(external.parent().unwrap()).unwrap();
        std::fs::write(&external, b"external bytes").unwrap();

        let stored = harness
            .engine
            .store_note(store_input("Demo", "mine"))
            .unwrap();
        assert_eq!(stored.path, "notes/grain/Demo-2.md");
        assert_eq!(std::fs::read(&external).unwrap(), b"external bytes");
    }

    #[test]
    fn index_failure_keeps_the_write_and_reports_stale() {
        // A fresh data directory has no index generation yet, so the index step
        // cannot succeed: the write must still be durable and report indexStale.
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        assert_eq!(stored.index_stale, Some(true));
        assert!(harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .is_some());
        assert!(harness.engine.data_dir().absolute(&stored.path).is_file());
        // The intent stays `authority_committed` so recovery re-indexes it.
        let intents = harness.engine.authority.intents().unwrap();
        assert_eq!(intents.len(), 1);
        assert_eq!(intents[0].state, intent_state::AUTHORITY_COMMITTED);
        assert_eq!(intents[0].path, stored.path);
    }

    #[test]
    fn failed_file_write_leaves_no_side_effects() {
        // Step ④ failure (atomic write): the intent is cleared and neither the
        // authority nor the object store changed.
        let harness = engine();
        harness.engine.data_dir().ensure_user_skeleton().unwrap();
        let project_dir = harness.engine.data_dir().absolute("notes/grain");
        std::fs::write(&project_dir, b"blocker").unwrap();

        let error = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(!harness
            .engine
            .data_dir()
            .absolute("notes/grain/Demo.md")
            .exists());
    }

    #[test]
    fn failed_object_write_rolls_the_file_back() {
        // Step ⑤ failure (object write after the file landed): the new file is
        // rolled back, the intent is cleared and no authority row is created, so
        // the write is all-or-nothing for the caller.
        let harness = engine();
        let created = today_utc();
        let updated = today_utc();
        let frontmatter = Frontmatter {
            title: "Demo".to_string(),
            project: "grain".to_string(),
            note_type: None,
            tags: vec![],
            keywords: vec!["demo".to_string()],
            created,
            updated,
            unknown: vec![],
        };
        let bytes = notes::render_note(&frontmatter, "");
        let sha256 = sha256_hex(&bytes);
        // A directory at the object path makes the atomic rename fail.
        let object_path = harness
            .engine
            .data_dir()
            .objects_dir()
            .join(&sha256[..2])
            .join(&sha256);
        std::fs::create_dir_all(&object_path).unwrap();

        let error = harness
            .engine
            .store_note(store_input("Demo", ""))
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert!(!harness
            .engine
            .data_dir()
            .absolute("notes/grain/Demo.md")
            .exists());
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert_eq!(harness.engine.objects.total_bytes().unwrap(), 0);
    }

    #[test]
    fn engine_and_authority_reopen_without_acl_damage() {
        // Regression for the Windows recursive-DACL bug: reopening must be able
        // to read the existing authority.db and keep writing.
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        {
            let engine = Engine::open_with_settings(data.clone(), Settings::new()).unwrap();
            engine.store_note(store_input("Demo", "body")).unwrap();
        }
        let reopened = Engine::open_with_settings(data.clone(), Settings::new()).unwrap();
        assert_eq!(reopened.authority.file_count().unwrap(), 1);
        let second = reopened
            .store_note(store_input("After Reopen", "more"))
            .unwrap();
        assert!(reopened.data_dir().absolute(&second.path).is_file());
        drop(reopened);

        let authority = crate::authority::Authority::open(&data).unwrap();
        assert_eq!(authority.file_count().unwrap(), 2);
        authority.integrity_check().unwrap();
    }

    // --- Linux dir-fsync failure semantics (§5.11/D7) -----------------------
    //
    // The platform-level fault injection publishes the renamed bytes and then
    // fails the parent-directory fsync, exactly like a real EIO on the fsync.
    // The write path must not report success; it must roll back to the previous
    // authoritative state (or keep the intent + degrade when that fails).

    #[cfg(target_os = "linux")]
    #[test]
    fn store_dir_fsync_failure_rolls_back_and_reports_e_io() {
        let harness = engine();
        // The first write creates the user skeleton (another atomic write);
        // create it up front so the injected failure hits the note file.
        harness.engine.data_dir().ensure_user_skeleton().unwrap();
        crate::platform::fail_next_dir_fsync();

        let error = harness
            .engine
            .store_note(store_input("Fsync Fail", "body"))
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(
            error.reason(),
            Some(crate::platform::DIR_FSYNC_FAILED_REASON)
        );
        // No success: no authority row / object reference / intent / file.
        assert_eq!(harness.engine.authority.file_count().unwrap(), 0);
        assert!(harness.engine.authority.intents().unwrap().is_empty());
        assert!(!harness
            .engine
            .data_dir()
            .absolute("notes/grain/Fsync Fail.md")
            .exists());
        assert!(!harness.engine.is_degraded());

        // A retry without injection converges and the note is usable.
        let outcome = harness
            .engine
            .store_note(store_input("Fsync Fail", "body"))
            .unwrap();
        assert_eq!(outcome.action, StoreAction::Created);
        assert!(harness.engine.data_dir().absolute(&outcome.path).is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn update_dir_fsync_failure_restores_old_bytes_and_authority() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "old body"))
            .unwrap();
        let absolute = harness.engine.data_dir().absolute(&stored.path);
        let old_bytes = std::fs::read(&absolute).unwrap();
        let old_record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .expect("stored note is authoritative");
        crate::platform::fail_next_dir_fsync();

        let error = harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                body: Some("new body".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(
            error.reason(),
            Some(crate::platform::DIR_FSYNC_FAILED_REASON)
        );
        // The published bytes are rolled back to the old authoritative object.
        assert_eq!(std::fs::read(&absolute).unwrap(), old_bytes);
        let record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .expect("authority row kept");
        assert_eq!(record.sha256, old_record.sha256);
        // The initial store may leave an `authority_committed` intent for index
        // repair (this unit harness has no index generation); the failed step ④
        // must not add a prepared/file_written/failed intent.
        assert!(
            harness
                .engine
                .authority
                .intents()
                .unwrap()
                .iter()
                .all(|intent| intent.state == crate::authority::intent_state::AUTHORITY_COMMITTED),
            "the fsync failure must not leave a write intent"
        );
        assert!(!harness.engine.is_degraded());

        // A retry succeeds and applies the update.
        harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                body: Some("new body".to_string()),
                ..Default::default()
            })
            .unwrap();
        let (_, body) = read_note(&harness.engine, &stored.path);
        assert_eq!(body, "new body");
    }

    /// Design D8 / task 7.2: the double-fault branch. The directory fsync of the
    /// new bytes fails (E_IO `dir_fsync_failed`) and the rollback `atomic_write`
    /// fails as well, so the engine must:
    /// - never report success,
    /// - keep the write intent for recovery (no `failed` cleanup),
    /// - mark the engine degraded (`dir_fsync_failed_rollback`), per
    ///   `§6.1`/`§6.13` and design D8.
    #[cfg(target_os = "linux")]
    #[test]
    fn update_dir_fsync_and_rollback_failure_keeps_intent_and_degrades() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "old body"))
            .unwrap();
        let absolute = harness.engine.data_dir().absolute(&stored.path);
        let old_bytes = std::fs::read(&absolute).unwrap();
        let old_record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .expect("stored note is authoritative");

        // Two injected faults: ① the note file's directory fsync (bytes already
        // published), ② the rollback `atomic_write` directory fsync. The
        // rollback failure is what this test covers (`dir_fsync_failed_rollback`).
        crate::platform::fail_next_dir_fsync_n(2);

        let error = harness
            .engine
            .update_note(UpdateInput {
                path: stored.path.clone(),
                body: Some("new body".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(
            error.reason(),
            Some(crate::platform::DIR_FSYNC_FAILED_REASON),
            "the caller must see the documented E_IO dir_fsync_failed, never success"
        );

        // The authoritative record was never committed: it still points at the
        // old object even though the working-tree bytes may be the new ones (the
        // failed rollback leaves the recovery site as-is).
        let record = harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .expect("authority row kept");
        assert_eq!(record.sha256, old_record.sha256);
        assert_eq!(harness.engine.authority.file_count().unwrap(), 1);

        // The write intent is retained in its pre-change state so startup
        // recovery converges (`§5.11`/`§6.13`); its trash row is retained too.
        let intents = harness.engine.authority.intents().unwrap();
        let prepared: Vec<&IntentRecord> = intents
            .iter()
            .filter(|intent| {
                intent.path == stored.path
                    && intent.kind == intent_kind::WRITE
                    && intent.state == intent_state::PREPARED
            })
            .collect();
        assert_eq!(
            prepared.len(),
            1,
            "rollback failure must retain exactly the prepared write intent: {intents:?}"
        );
        assert_eq!(
            prepared[0].old_sha256.as_deref(),
            Some(old_record.sha256.as_str()),
            "retained intent must reference the old bytes for recovery"
        );
        assert!(
            harness.engine.authority.trash_count().unwrap() >= 1,
            "the overwrite trash row must be kept when the rollback failed"
        );

        // Degraded state is recorded (repair/restart hint surfaces it); no
        // success outcome was returned by the failed update.
        assert!(harness.engine.is_degraded());
        assert!(
            harness
                .engine
                .degraded_reasons()
                .contains(&"dir_fsync_failed_rollback".to_string()),
            "degraded reasons: {:?}",
            harness.engine.degraded_reasons()
        );

        // Crash-site evidence: the rollback `atomic_write` publishes the old
        // bytes via rename before its own directory fsync fails, so the working
        // tree is already back to the old bytes while the durability step (and
        // the intent cleanup that depends on it) failed. The contract assertions
        // above are what matter: error surfaced, intent retained, degraded.
        assert_eq!(
            std::fs::read(&absolute).unwrap(),
            old_bytes,
            "the rollback rename restores the old bytes before its fsync failure"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rename_dir_fsync_failure_removes_new_target_and_keeps_old_path() {
        let harness = engine();
        let stored = harness
            .engine
            .store_note(store_input("Demo", "body"))
            .unwrap();
        let old_absolute = harness.engine.data_dir().absolute(&stored.path);
        crate::platform::fail_next_dir_fsync();

        let error = harness
            .engine
            .rename_note(RenameInput {
                path: stored.path.clone(),
                title: Some("Renamed".to_string()),
                project: None,
            })
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(
            error.reason(),
            Some(crate::platform::DIR_FSYNC_FAILED_REASON)
        );
        // The new path was rolled back; the old working-tree file and authority
        // row are untouched.
        let new_absolute = harness.engine.data_dir().absolute("notes/grain/Renamed.md");
        assert!(!new_absolute.exists());
        assert!(old_absolute.is_file());
        assert!(harness
            .engine
            .authority
            .file(&stored.path)
            .unwrap()
            .is_some());
        // As above: only the initial store's index-repair intent may remain; the
        // failed step ④ must not leave its own intent behind.
        assert!(
            harness
                .engine
                .authority
                .intents()
                .unwrap()
                .iter()
                .all(|intent| intent.state == crate::authority::intent_state::AUTHORITY_COMMITTED),
            "the fsync failure must not leave a write intent"
        );
        assert!(!harness.engine.is_degraded());

        let renamed = harness
            .engine
            .rename_note(RenameInput {
                path: stored.path.clone(),
                title: Some("Renamed".to_string()),
                project: None,
            })
            .unwrap();
        assert_eq!(renamed.path, "notes/grain/Renamed.md");
        assert!(harness.engine.data_dir().absolute(&renamed.path).is_file());
        assert!(!old_absolute.exists());
    }
}
