//! Tantivy index management: design schema, generation directories, atomic
//! current pointer, incremental writes, rebuild and health (`§5.6`, §6.5).
//!
//! The index is a rebuildable cache. `body`/`title`/`keywords` are indexed with
//! positions but not stored; display text lives in `title_display`/
//! `keywords_display`. The scan sidecar `notes_scan(path, norm_text)` lives in
//! the generation's `meta.db`.
//!
//! Layout (`§5.6`/§5.13):
//! `index/<12-digit gen>/tantivy/` (Tantivy index),
//! `index/<12-digit gen>/meta.db` (scan sidecar + build metadata),
//! `index/<12-digit gen>/health.json`, and the plain-text `index/current`
//! pointer. A rebuild builds a complete new generation and only then switches
//! the pointer; the previous generation stays on disk (`§5.6`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use tantivy::collector::{Count, DocSetCollector, TopDocs};
use tantivy::query::Query;
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TantivyDocument, TextFieldIndexing, TextOptions, Value,
    STORED, STRING,
};
use tantivy::{DocAddress, Index, IndexReader, IndexWriter, Searcher, Term};

use crate::config::Settings;
use crate::constants::{
    HEALTH_SAMPLE_CAP, INDEX_CURRENT_NAME, INDEX_HEALTH_NAME, INDEX_META_DB_NAME,
    INDEX_META_FORMAT_VERSION,
};
use crate::error::{GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::platform;
use crate::types::IndexHealthState;

/// Subdirectory of one generation that holds the Tantivy index (`§5.6`).
const TANTIVY_DIR_NAME: &str = "tantivy";
/// Resident incremental writer memory budget (`§9.2`: 50 MB).
const INCREMENTAL_WRITER_BUDGET: usize = 50 * 1024 * 1024;
/// One-shot rebuild writer memory budget (`§9.2`: 200 MB).
const REBUILD_WRITER_BUDGET: usize = 200 * 1024 * 1024;
/// Maximum number of generations kept on disk (current + previous, `§5.13`).
const GENERATIONS_KEPT: usize = 2;

/// Text-preprocessing configuration baked into an index generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltWith {
    pub nfkc: bool,
    pub ascii_identifier_split: bool,
}

impl BuiltWith {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            nfkc: settings.search_nfkc(),
            ascii_identifier_split: settings.search_ascii_identifier_split(),
        }
    }
}

/// Health snapshot persisted as `index/<gen>/health.json` (§5.13).
///
/// `pending`/`unindexed` hold at most [`HEALTH_SAMPLE_CAP`] sample paths; the
/// totals are `pending_count`/`unindexed_count` (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexHealth {
    pub state: IndexHealthState,
    pub reason: Option<String>,
    pub pending: Vec<String>,
    pub pending_count: usize,
    pub unindexed: Vec<String>,
    pub unindexed_count: usize,
    pub drift_count: usize,
    pub drift_last_at: Option<String>,
    pub last_rebuild_at: Option<String>,
    pub last_rebuild_result: Option<String>,
    pub last_rebuild_duration_ms: Option<u64>,
    pub built_with: BuiltWith,
    pub segments: usize,
    pub doc_count: usize,
    pub updated_at: String,
}

impl IndexHealth {
    pub fn empty(built_with: BuiltWith) -> Self {
        Self {
            state: IndexHealthState::Pending,
            reason: None,
            pending: Vec::new(),
            pending_count: 0,
            unindexed: Vec::new(),
            unindexed_count: 0,
            drift_count: 0,
            drift_last_at: None,
            last_rebuild_at: None,
            last_rebuild_result: None,
            last_rebuild_duration_ms: None,
            built_with,
            segments: 0,
            doc_count: 0,
            updated_at: now_rfc3339(),
        }
    }

    /// Trim the diagnostic samples to the documented cap (`§5.13`).
    fn normalized(mut self) -> Self {
        self.pending_count = self.pending_count.max(self.pending.len());
        self.unindexed_count = self.unindexed_count.max(self.unindexed.len());
        if self.pending.len() > HEALTH_SAMPLE_CAP {
            self.pending.truncate(HEALTH_SAMPLE_CAP);
        }
        if self.unindexed.len() > HEALTH_SAMPLE_CAP {
            self.unindexed.truncate(HEALTH_SAMPLE_CAP);
        }
        self
    }

    /// Serialize to the §5.13 `health.json` field set (fixed field order).
    pub fn to_json(&self) -> serde_json::Value {
        let last_rebuild = match (&self.last_rebuild_at, &self.last_rebuild_result) {
            (Some(at), result) => serde_json::json!({
                "at": at,
                "result": result.clone().unwrap_or_else(|| "ok".to_string()),
                "durationMs": self.last_rebuild_duration_ms.unwrap_or(0),
            }),
            (None, _) => serde_json::Value::Null,
        };
        serde_json::json!({
            "v": 1,
            "state": self.state.as_str(),
            "reason": self.reason,
            "pending": self.pending,
            "pendingCount": self.pending_count,
            "unindexed": self.unindexed,
            "unindexedCount": self.unindexed_count,
            "drift": {"count": self.drift_count, "lastAt": self.drift_last_at},
            "lastRebuild": last_rebuild,
            "builtWith": {
                "nfkc": self.built_with.nfkc,
                "asciiIdentifierSplit": self.built_with.ascii_identifier_split,
            },
            "segments": self.segments,
            "docCount": self.doc_count,
            "updatedAt": self.updated_at,
        })
    }

    /// Parse the §5.13 `health.json` shape. Unknown fields are ignored and a
    /// `v` above 1 is rejected (the caller records a corrupt/pending state).
    pub fn from_json(value: &serde_json::Value) -> std::result::Result<Self, String> {
        let version = value.get("v").and_then(|v| v.as_u64()).unwrap_or(0);
        if version > 1 {
            return Err(format!("health.json v{version} 不受支持"));
        }
        let state = match value.get("state").and_then(|v| v.as_str()) {
            Some("ok") => IndexHealthState::Ok,
            Some("pending") => IndexHealthState::Pending,
            Some("degraded") => IndexHealthState::Degraded,
            Some("corrupt") => IndexHealthState::Corrupt,
            None => IndexHealthState::Pending,
            Some(other) => return Err(format!("health.json state 非法：{other}")),
        };
        let strings = |key: &str| -> Vec<String> {
            value
                .get(key)
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let built_with = value.get("builtWith");
        Ok(Self {
            state,
            reason: value
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            pending: strings("pending"),
            pending_count: value
                .get("pendingCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            unindexed: strings("unindexed"),
            unindexed_count: value
                .get("unindexedCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            drift_count: value
                .get("drift")
                .and_then(|v| v.get("count"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            drift_last_at: value
                .get("drift")
                .and_then(|v| v.get("lastAt"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            last_rebuild_at: value
                .get("lastRebuild")
                .and_then(|v| v.get("at"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            last_rebuild_result: value
                .get("lastRebuild")
                .and_then(|v| v.get("result"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            last_rebuild_duration_ms: value
                .get("lastRebuild")
                .and_then(|v| v.get("durationMs"))
                .and_then(|v| v.as_u64()),
            built_with: BuiltWith {
                nfkc: built_with
                    .and_then(|v| v.get("nfkc"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                ascii_identifier_split: built_with
                    .and_then(|v| v.get("asciiIdentifierSplit"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            },
            segments: value.get("segments").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            doc_count: value.get("docCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            updated_at: value
                .get("updatedAt")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(now_rfc3339),
        })
    }

    fn mark(mut self, state: IndexHealthState, reason: Option<&str>) -> Self {
        self.state = state;
        self.reason = reason.map(str::to_string);
        self.updated_at = now_rfc3339();
        self
    }
}

/// The 11-field design schema of `§5.6` (8 STRING+STORED, 3 TEXT with
/// frequencies and positions but not stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexFields {
    pub path: Field,
    pub project: Field,
    pub tags: Field,
    pub title_display: Field,
    pub keywords_display: Field,
    pub created: Field,
    pub updated: Field,
    pub note_type: Field,
    pub title: Field,
    pub keywords: Field,
    pub body: Field,
}

/// Build the `§5.6` design schema. Creation uses this; opening resolves fields
/// from the stored schema by name via [`IndexFields::from_schema`].
pub fn design_schema() -> (Schema, IndexFields) {
    let mut builder = Schema::builder();
    let path = builder.add_text_field("path", STRING | STORED);
    let project = builder.add_text_field("project", STRING | STORED);
    let tags = builder.add_text_field("tags", STRING | STORED);
    let title_display = builder.add_text_field("title_display", STRING | STORED);
    let keywords_display = builder.add_text_field("keywords_display", STRING | STORED);
    let created = builder.add_text_field("created", STRING | STORED);
    let updated = builder.add_text_field("updated", STRING | STORED);
    let note_type = builder.add_text_field("type", STRING | STORED);
    let title = builder.add_text_field("title", positions_text());
    let keywords = builder.add_text_field("keywords", positions_text());
    let body = builder.add_text_field("body", positions_text());
    (
        builder.build(),
        IndexFields {
            path,
            project,
            tags,
            title_display,
            keywords_display,
            created,
            updated,
            note_type,
            title,
            keywords,
            body,
        },
    )
}

fn positions_text() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("whitespace")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    )
}

impl IndexFields {
    /// Resolve the eleven design fields from an existing schema by name.
    pub fn from_schema(schema: &Schema) -> std::result::Result<Self, String> {
        let get = |name: &str| {
            schema
                .get_field(name)
                .map_err(|_| format!("索引 schema 缺少字段 `{name}`"))
        };
        Ok(Self {
            path: get("path")?,
            project: get("project")?,
            tags: get("tags")?,
            title_display: get("title_display")?,
            keywords_display: get("keywords_display")?,
            created: get("created")?,
            updated: get("updated")?,
            note_type: get("type")?,
            title: get("title")?,
            keywords: get("keywords")?,
            body: get("body")?,
        })
    }
}

/// Assert the schema is exactly the `§5.6` design schema (11 fields, STORED set,
/// positions enabled). Used as a startup self-check and by unit tests.
pub fn verify_design_schema(schema: &Schema) -> std::result::Result<(), String> {
    if schema.num_fields() != 11 {
        return Err(format!(
            "设计 schema 必须有 11 个字段，实际 {} 个",
            schema.num_fields()
        ));
    }
    let fields = IndexFields::from_schema(schema)?;
    let stored: [(Field, &str); 8] = [
        (fields.path, "path"),
        (fields.project, "project"),
        (fields.tags, "tags"),
        (fields.title_display, "title_display"),
        (fields.keywords_display, "keywords_display"),
        (fields.created, "created"),
        (fields.updated, "updated"),
        (fields.note_type, "type"),
    ];
    let mut stored_names: Vec<&str> = Vec::with_capacity(stored.len());
    for (field, name) in stored {
        let entry = schema.get_field_entry(field);
        if !entry.is_stored() {
            return Err(format!("字段 `{name}` 必须 STORED"));
        }
        if !entry.is_indexed() {
            return Err(format!("字段 `{name}` 必须可索引（STRING）"));
        }
        if entry.is_fast() {
            return Err(format!(
                "字段 `{name}` 不应是 FAST（设计 schema 无 fast 字段）"
            ));
        }
        stored_names.push(name);
    }
    let texts: [(Field, &str); 3] = [
        (fields.title, "title"),
        (fields.keywords, "keywords"),
        (fields.body, "body"),
    ];
    for (field, name) in texts {
        let entry = schema.get_field_entry(field);
        if entry.is_stored() {
            return Err(format!("字段 `{name}` 不能 STORED（展示读 display 字段）"));
        }
        let tantivy::schema::FieldType::Str(options) = entry.field_type() else {
            return Err(format!("字段 `{name}` 必须是 TEXT"));
        };
        let Some(indexing) = options.get_indexing_options() else {
            return Err(format!("字段 `{name}` 必须可索引"));
        };
        if indexing.tokenizer() != "whitespace" {
            return Err(format!(
                "字段 `{name}` 必须使用 whitespace tokenizer，实际 {}",
                indexing.tokenizer()
            ));
        }
        if !matches!(
            indexing.index_option(),
            IndexRecordOption::WithFreqsAndPositions
        ) {
            return Err(format!(
                "字段 `{name}` 必须开启 WithFreqsAndPositions（PhraseQuery 需要）"
            ));
        }
    }
    // The remaining check: every one of the eleven names is present exactly.
    let expected: HashSet<&str> = [
        "path",
        "project",
        "tags",
        "title_display",
        "keywords_display",
        "created",
        "updated",
        "type",
        "title",
        "keywords",
        "body",
    ]
    .into_iter()
    .collect();
    let actual: HashSet<&str> = schema.fields().map(|(_, entry)| entry.name()).collect();
    if actual != expected {
        return Err(format!(
            "schema 字段集合与设计不符：多 {:?}，少 {:?}",
            actual.difference(&expected).collect::<Vec<_>>(),
            expected.difference(&actual).collect::<Vec<_>>()
        ));
    }
    Ok(())
}

/// One index document. `*_tokens` are already preprocessed by `search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDoc {
    pub path: String,
    pub project: String,
    pub tags: Vec<String>,
    pub title_display: String,
    pub keywords_display: String,
    pub created: String,
    pub updated: String,
    pub note_type: Option<String>,
    pub title_tokens: String,
    pub keywords_tokens: String,
    pub body_tokens: String,
    /// Normalized literal text for `notes_scan.norm_text` (`§5.6`); written by
    /// `search::index_doc_for` from the same parsed note.
    pub scan_text: String,
}

/// Result of building one index generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationInfo {
    pub generation: u64,
    pub doc_count: usize,
    pub segments: usize,
    pub duration_ms: u64,
}

/// Stored (`§5.6`) fields read back from one index document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredNote {
    pub path: String,
    pub project: String,
    pub tags: Vec<String>,
    pub title_display: String,
    pub keywords_display: String,
    pub created: String,
    pub updated: String,
    pub note_type: Option<String>,
}

impl StoredNote {
    /// Keywords as a list (display field is `\n`-separated, `§5.6`).
    pub fn keywords(&self) -> Vec<String> {
        self.keywords_display
            .split('\n')
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()
    }
}

/// One open generation: Tantivy index + writer + reader + scan sidecar.
struct Generation {
    number: u64,
    dir: PathBuf,
    index: Index,
    reader: IndexReader,
    writer: IndexWriter,
    meta: Connection,
}

impl std::fmt::Debug for Generation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Generation")
            .field("number", &self.number)
            .finish()
    }
}

struct ManagerState {
    current: Option<Generation>,
    health: IndexHealth,
    corrupt: bool,
}

/// Index manager: current generation directory + Tantivy writer/reader + sidecar.
pub struct IndexManager {
    root: PathBuf,
    fields: IndexFields,
    state: Mutex<ManagerState>,
    /// Wall-clock duration of the last successful `commit_and_reload`, in
    /// microseconds. Sampled by the daemon benchmark harness; never persisted.
    last_commit_us: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for IndexManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexManager")
            .field("root", &self.root)
            .field("generation", &self.current_generation())
            .finish()
    }
}

impl IndexManager {
    /// Open the current generation if usable; otherwise mark the index pending.
    ///
    /// A corrupt generation (unreadable Tantivy index, non-design schema,
    /// broken pointer) yields a manager whose `health().state == corrupt`;
    /// list/search then return `E_IO` instead of partial results (`§6.4`).
    pub fn open(data_dir: &DataDir, settings: &Settings) -> Result<Self> {
        let root = data_dir.index_dir();
        let built_with = BuiltWith::from_settings(settings);
        let (schema, design_fields) = design_schema();
        // The design schema must be exactly what §5.6 specifies; a mismatch is a
        // programming error, not user data corruption.
        verify_design_schema(&schema)
            .map_err(|error| GrainError::io_reason("index_schema", error))?;

        let mut state = ManagerState {
            current: None,
            health: IndexHealth::empty(built_with),
            corrupt: false,
        };
        let mut fields = design_fields;

        let pointer = match read_current_pointer(&root) {
            Ok(pointer) => pointer,
            Err(error) => {
                // A malformed pointer is corruption, not "no index yet": the
                // daemon still starts, but list/search must return `E_IO`
                // instead of partial results (`§6.4`).
                let reason = error.reason().unwrap_or("index_pointer").to_string();
                state.corrupt = true;
                state.health = state.health.mark(IndexHealthState::Corrupt, Some(&reason));
                None
            }
        };
        match pointer {
            None => {
                if !state.corrupt {
                    // No usable generation yet: the daemon rebuilds on startup
                    // recovery; until then the state is `pending`.
                    state.health.reason = Some("not_initialized".to_string());
                }
            }
            Some(number) => match open_generation(&root, number) {
                Ok(generation) => {
                    fields = IndexFields::from_schema(&generation.index.schema())
                        .map_err(|error| GrainError::io_reason("index_corrupt", error))?;
                    let health = read_health_file(&generation.dir).unwrap_or_else(|| {
                        IndexHealth::empty(built_with)
                            .mark(IndexHealthState::Pending, Some("health_missing"))
                    });
                    state.health = apply_runtime_health(&generation, &health);
                    if health.built_with != built_with && state.health.state == IndexHealthState::Ok
                    {
                        // `§5.6.1`: tokenizer settings are baked into the index;
                        // a mismatch means a rebuild is required.
                        state.health = state.health.mark(
                            IndexHealthState::Pending,
                            Some("tokenizer_settings_changed"),
                        );
                    }
                    state.current = Some(generation);
                }
                Err(reason) => {
                    state.corrupt = true;
                    state.health = state.health.mark(IndexHealthState::Corrupt, Some(&reason));
                }
            },
        }

        let manager = Self {
            root,
            fields,
            state: Mutex::new(state),
            last_commit_us: std::sync::atomic::AtomicU64::new(0),
        };
        manager.prune_generations();
        Ok(manager)
    }

    /// Index directory root (`.../.grain/index`).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Duration of the last successful `commit_and_reload`, in milliseconds.
    ///
    /// The value is measured inside the daemon process (Tantivy commit + reader
    /// reload) and is used by the commit-p95 harness; it is not a client
    /// round-trip proxy. `0.0` means no successful commit has been observed yet.
    pub fn last_commit_ms(&self) -> f64 {
        self.last_commit_us
            .load(std::sync::atomic::Ordering::Relaxed) as f64
            / 1000.0
    }

    pub fn fields(&self) -> &IndexFields {
        &self.fields
    }

    pub fn current_generation(&self) -> Option<u64> {
        self.state.lock().current.as_ref().map(|gen| gen.number)
    }

    /// True when the current generation cannot be used and list/search must
    /// return `E_IO` (`§6.4`).
    pub fn is_corrupt(&self) -> bool {
        self.state.lock().corrupt
    }

    pub fn doc_count(&self) -> usize {
        let state = self.state.lock();
        match state.current.as_ref() {
            Some(generation) => generation.reader.searcher().num_docs() as usize,
            None => state.health.doc_count,
        }
    }

    pub fn segments(&self) -> usize {
        let state = self.state.lock();
        match state.current.as_ref() {
            Some(generation) => generation.reader.searcher().segment_readers().len(),
            None => state.health.segments,
        }
    }

    pub fn health(&self) -> IndexHealth {
        self.state.lock().health.clone()
    }

    pub fn built_with(&self) -> BuiltWith {
        self.state.lock().health.built_with
    }

    /// Persist a health snapshot into the current generation directory.
    pub fn save_health(&self, health: &IndexHealth) -> Result<()> {
        let mut state = self.state.lock();
        state.health = health.clone().normalized();
        if let Some(generation) = state.current.as_ref() {
            write_health_file(&generation.dir, &state.health)?;
        }
        Ok(())
    }

    /// Update the in-memory state/reason and persist it (`§5.13`).
    pub fn mark_health(&self, new_state: IndexHealthState, reason: Option<&str>) -> Result<()> {
        let health = self.health().mark(new_state, reason);
        self.save_health(&health)
    }

    /// Delete-by-path + add new doc + `notes_scan` upsert, without committing.
    pub fn upsert_document(&self, doc: &IndexDoc) -> Result<()> {
        let mut state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        let fields = self.fields;
        let Some(generation) = state.current.as_mut() else {
            return Err(GrainError::busy("索引尚未初始化，请先重建索引"));
        };
        generation
            .writer
            .delete_term(Term::from_field_text(fields.path, &doc.path));
        generation
            .writer
            .add_document(to_tantivy_doc(&fields, doc))
            .map_err(|error| tantivy_error("索引增量写入失败", error))?;
        generation.meta.execute(
            "INSERT INTO notes_scan(path, norm_text) VALUES (?1, ?2) \
             ON CONFLICT(path) DO UPDATE SET norm_text = excluded.norm_text",
            params![doc.path, doc.scan_text],
        )?;
        Ok(())
    }

    /// Delete a document and its scan row, without committing.
    pub fn delete_document(&self, path: &str) -> Result<()> {
        let mut state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        let fields = self.fields;
        let Some(generation) = state.current.as_mut() else {
            return Err(GrainError::busy("索引尚未初始化，请先重建索引"));
        };
        generation
            .writer
            .delete_term(Term::from_field_text(fields.path, path));
        generation
            .meta
            .execute("DELETE FROM notes_scan WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Commit pending index operations and reload the reader (read-your-writes).
    pub fn commit_and_reload(&self) -> Result<()> {
        let mut state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        let Some(generation) = state.current.as_mut() else {
            return Err(GrainError::busy("索引尚未初始化，请先重建索引"));
        };
        let started = std::time::Instant::now();
        generation
            .writer
            .commit()
            .map_err(|error| tantivy_error("索引 commit 失败", error))?;
        generation
            .reader
            .reload()
            .map_err(|error| tantivy_error("索引 reader reload 失败", error))?;
        let elapsed_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.last_commit_us
            .store(elapsed_us, std::sync::atomic::Ordering::Relaxed);
        let doc_count = generation.reader.searcher().num_docs() as usize;
        let segments = generation.reader.searcher().segment_readers().len();
        state.health.doc_count = doc_count;
        state.health.segments = segments;
        state.health.updated_at = now_rfc3339();
        Ok(())
    }

    /// Look up the normalized scan text for one path.
    pub fn scan_text(&self, path: &str) -> Result<Option<String>> {
        self.with_meta(|meta| {
            Ok(meta
                .query_row(
                    "SELECT norm_text FROM notes_scan WHERE path = ?1",
                    params![path],
                    |row| row.get::<_, String>(0),
                )
                .optional()?)
        })
    }

    /// Read all scan rows (bounded by caller).
    pub fn scan_rows(&self) -> Result<Vec<(String, String)>> {
        self.with_meta(|meta| {
            let mut statement =
                meta.prepare("SELECT path, norm_text FROM notes_scan ORDER BY path")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Read only the scan paths (startup repair/health checks): avoids loading
    /// the `norm_text` column, which for a 50k corpus is tens of MiB of data the
    /// completeness check never looks at (design D3 startup candidate).
    pub fn scan_paths(&self) -> Result<Vec<String>> {
        self.with_meta(|meta| {
            let mut statement = meta.prepare("SELECT path FROM notes_scan ORDER BY path")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn scan_count(&self) -> Result<usize> {
        self.with_meta(|meta| {
            let count: i64 =
                meta.query_row("SELECT COUNT(*) FROM notes_scan", [], |row| row.get(0))?;
            Ok(count.max(0) as usize)
        })
    }

    /// Substring scan over `notes_scan.norm_text`, bounded by `budget_ms`
    /// (`§6.4`). Returns matching paths in path order and whether the scan was
    /// truncated by the budget.
    pub fn scan_substring_paths(
        &self,
        needle: &str,
        budget_ms: u64,
    ) -> Result<(Vec<String>, bool)> {
        if needle.is_empty() {
            return Ok((Vec::new(), false));
        }
        self.with_meta(|meta| {
            let started = Instant::now();
            let mut statement = meta.prepare(
                "SELECT path FROM notes_scan WHERE instr(norm_text, ?1) > 0 ORDER BY path",
            )?;
            let mut rows = statement.query(params![needle])?;
            let mut paths = Vec::new();
            let mut truncated = false;
            while let Some(row) = rows.next()? {
                paths.push(row.get::<_, String>(0)?);
                if started.elapsed().as_millis() as u64 >= budget_ms {
                    truncated = true;
                    break;
                }
            }
            Ok((paths, truncated))
        })
    }

    /// Build a complete new generation in `index/<gen>/` without switching the
    /// current pointer. `IndexDoc::scan_text` is written to the sidecar in the
    /// same pass; the whole generation is discarded on error.
    pub fn build_generation(
        &self,
        generation: u64,
        docs: Vec<IndexDoc>,
        built_with: BuiltWith,
        settings: &Settings,
    ) -> Result<GenerationInfo> {
        self.build_generation_streaming(generation, built_with, settings, docs.into_iter().map(Ok))
    }

    /// Streaming variant of [`Self::build_generation`] (`§6.5` step 4): docs are
    /// consumed one at a time so 50k rebuilds do not hold the corpus in memory.
    pub fn build_generation_streaming<I>(
        &self,
        generation: u64,
        built_with: BuiltWith,
        settings: &Settings,
        docs: I,
    ) -> Result<GenerationInfo>
    where
        I: IntoIterator<Item = Result<IndexDoc>>,
    {
        let _ = settings;
        if generation == 0 {
            return Err(GrainError::invalid("索引代际必须从 1 开始"));
        }
        if let Some(current) = self.current_generation() {
            if generation <= current {
                return Err(GrainError::invalid(format!(
                    "新代际 {generation} 必须大于当前代际 {current}"
                )));
            }
        }
        let dir = self.root.join(generation_name(generation));
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|error| {
                GrainError::io_reason(
                    "index_generation_cleanup",
                    format!("清理残留代际目录失败 {}: {error}", dir.display()),
                )
            })?;
        }
        let outcome = self.build_generation_inner(generation, &dir, built_with, docs);
        if outcome.is_err() {
            // Never leave a partial generation behind (`§6.5` failure contract).
            let _ = fs::remove_dir_all(&dir);
        }
        outcome
    }

    fn build_generation_inner<I>(
        &self,
        generation: u64,
        dir: &Path,
        built_with: BuiltWith,
        docs: I,
    ) -> Result<GenerationInfo>
    where
        I: IntoIterator<Item = Result<IndexDoc>>,
    {
        let started = Instant::now();
        let tantivy_dir = dir.join(TANTIVY_DIR_NAME);
        fs::create_dir_all(&tantivy_dir)?;
        let (schema, fields) = design_schema();
        let index = Index::create_in_dir(&tantivy_dir, schema)
            .map_err(|error| tantivy_error("创建代际 Tantivy 索引失败", error))?;
        let mut writer: IndexWriter = index
            .writer_with_num_threads(1, REBUILD_WRITER_BUDGET)
            .map_err(|error| tantivy_error("创建重建 writer 失败", error))?;
        let mut meta = Connection::open(crate::platform::path_for_external_library(
            &dir.join(INDEX_META_DB_NAME),
        ))?;
        init_scan_schema(&meta)?;

        let mut doc_count: usize = 0;
        {
            let transaction = meta.transaction()?;
            for doc in docs {
                let doc = doc?;
                writer
                    .add_document(to_tantivy_doc(&fields, &doc))
                    .map_err(|error| tantivy_error("重建写入文档失败", error))?;
                transaction.execute(
                    "INSERT INTO notes_scan(path, norm_text) VALUES (?1, ?2) \
                     ON CONFLICT(path) DO UPDATE SET norm_text = excluded.norm_text",
                    params![doc.path, doc.scan_text],
                )?;
                doc_count += 1;
            }
            transaction.commit()?;
        }
        writer
            .commit()
            .map_err(|error| tantivy_error("重建 commit 失败", error))?;

        // Rebuild prefers a single segment (`§6.5` step 5). If the arena flushed
        // multiple segments, merge them explicitly before publishing.
        let segment_ids = index
            .searchable_segment_ids()
            .map_err(|error| tantivy_error("读取索引段列表失败", error))?;
        if segment_ids.len() > 1 {
            writer
                .merge(&segment_ids)
                .wait()
                .map_err(|error| tantivy_error("重建段合并失败", error))?;
            writer
                .commit()
                .map_err(|error| tantivy_error("重建合并后 commit 失败", error))?;
        }
        let segments = index
            .searchable_segment_ids()
            .map_err(|error| tantivy_error("读取索引段列表失败", error))?
            .len();
        drop(writer);

        let indexed = index
            .reader()
            .map_err(|error| tantivy_error("重建后打开 reader 失败", error))?
            .searcher()
            .num_docs() as usize;
        if indexed != doc_count {
            return Err(GrainError::io_reason(
                "index_rebuild_verify",
                format!("新代际文档数校验失败：写入 {doc_count}，索引 {indexed}"),
            ));
        }
        let (scan_count, _) = scan_count_of(&meta)?;
        if scan_count != doc_count {
            return Err(GrainError::io_reason(
                "index_rebuild_verify",
                format!("新代际 notes_scan 校验失败：文档 {doc_count}，侧车 {scan_count}"),
            ));
        }
        set_meta(
            &meta,
            "format_version",
            &INDEX_META_FORMAT_VERSION.to_string(),
        )?;
        set_meta(
            &meta,
            "builtWith",
            &serde_json::to_string(&built_with).unwrap_or_else(|_| "{}".to_string()),
        )?;
        set_meta(&meta, "doc_count", &doc_count.to_string())?;
        set_meta(&meta, "created_at", &now_rfc3339())?;
        drop(meta);

        Ok(GenerationInfo {
            generation,
            doc_count,
            segments,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Atomically switch `index/current` to `generation` after verification and
    /// publish the new reader; the previous generation stays readable on disk.
    pub fn activate_generation(&self, info: &GenerationInfo, health: &IndexHealth) -> Result<()> {
        let generation = open_generation(&self.root, info.generation).map_err(|reason| {
            GrainError::io_reason(
                "index_activate",
                format!("打开新代际 {} 失败：{reason}", info.generation),
            )
        })?;
        let searcher = generation.reader.searcher();
        let indexed = searcher.num_docs() as usize;
        if indexed != info.doc_count {
            return Err(GrainError::io_reason(
                "index_rebuild_verify",
                format!(
                    "代际 {} 文档数校验失败：期望 {}，实际 {indexed}",
                    info.generation, info.doc_count
                ),
            ));
        }
        let (scan_count, _) = scan_count_of(&generation.meta)?;
        if scan_count != info.doc_count {
            return Err(GrainError::io_reason(
                "index_rebuild_verify",
                format!(
                    "代际 {} notes_scan 行数校验失败：期望 {}，实际 {scan_count}",
                    info.generation, info.doc_count
                ),
            ));
        }
        let mut health = health.clone().normalized();
        health.doc_count = indexed;
        health.segments = searcher.segment_readers().len();
        health.updated_at = now_rfc3339();
        write_health_file(&generation.dir, &health)?;

        // Only after the new generation is complete and verified do we switch
        // the pointer (`§6.5` step 7).
        let pointer = self.root.join(INDEX_CURRENT_NAME);
        platform::atomic_write(
            &pointer,
            format!("{}\n", generation_name(info.generation)).as_bytes(),
        )?;

        {
            let mut state = self.state.lock();
            state.corrupt = false;
            let previous = state.current.replace(generation);
            state.health = health;
            // Dropping the previous writer stops its merge threads; the old
            // generation directory itself is kept as the previous generation.
            drop(previous);
        }
        self.prune_generations();
        Ok(())
    }

    /// Remove an unactivated generation directory (best effort).
    pub fn discard_generation(&self, generation: u64) {
        if self.current_generation() == Some(generation) {
            return;
        }
        let _ = fs::remove_dir_all(self.root.join(generation_name(generation)));
    }

    /// Merge segments when above `index.maxSegments` (`§5.6`). Returns the
    /// resulting segment count.
    pub fn maybe_merge_segments(&self, max_segments: usize) -> Result<usize> {
        let mut state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        let Some(generation) = state.current.as_mut() else {
            return Ok(0);
        };
        let segment_ids = generation
            .index
            .searchable_segment_ids()
            .map_err(|error| tantivy_error("读取索引段列表失败", error))?;
        if segment_ids.len() <= max_segments.max(1) {
            return Ok(segment_ids.len());
        }
        generation
            .writer
            .merge(&segment_ids)
            .wait()
            .map_err(|error| tantivy_error("段合并失败", error))?;
        generation
            .writer
            .commit()
            .map_err(|error| tantivy_error("合并后 commit 失败", error))?;
        generation
            .reader
            .reload()
            .map_err(|error| tantivy_error("合并后 reader reload 失败", error))?;
        let segments = generation
            .index
            .searchable_segment_ids()
            .map_err(|error| tantivy_error("读取索引段列表失败", error))?
            .len();
        state.health.segments = segments;
        state.health.updated_at = now_rfc3339();
        Ok(segments)
    }

    /// Count + BM25 top-k plus stored fields of every returned hit.
    pub fn query_search(
        &self,
        query: &dyn Query,
        limit: usize,
    ) -> Result<(usize, Vec<(f32, StoredNote)>)> {
        let searcher = self.require_searcher()?;
        let total = searcher
            .search(query, &Count)
            .map_err(|error| tantivy_error("索引检索失败", error))?;
        let top = searcher
            .search(query, &TopDocs::with_limit(limit.max(1)).order_by_score())
            .map_err(|error| tantivy_error("索引检索失败", error))?;
        let mut hits = Vec::with_capacity(top.len());
        for (score, address) in top {
            hits.push((score, read_stored_note(&searcher, &self.fields, address)?));
        }
        Ok((total, hits))
    }

    /// All matching documents with stored fields (no scoring; used by list).
    pub fn collect_stored_notes(&self, query: &dyn Query) -> Result<Vec<StoredNote>> {
        let searcher = self.require_searcher()?;
        let addresses: HashSet<DocAddress> = searcher
            .search(query, &DocSetCollector)
            .map_err(|error| tantivy_error("索引列表检索失败", error))?;
        let mut notes = Vec::with_capacity(addresses.len());
        for address in addresses {
            notes.push(read_stored_note(&searcher, &self.fields, address)?);
        }
        Ok(notes)
    }

    fn require_searcher(&self) -> Result<Searcher> {
        let state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        match state.current.as_ref() {
            Some(generation) => Ok(generation.reader.searcher()),
            None => Err(GrainError::busy("索引尚未初始化，请先重建索引")),
        }
    }

    fn with_meta<R>(&self, function: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let state = self.state.lock();
        if state.corrupt {
            return Err(index_corrupt_error());
        }
        match state.current.as_ref() {
            Some(generation) => function(&generation.meta),
            None => Err(GrainError::busy("索引尚未初始化，请先重建索引")),
        }
    }

    /// Keep the current and the previous generation; remove older ones (§5.13).
    fn prune_generations(&self) {
        let current = self.current_generation();
        let generations = list_generations(&self.root);
        let mut keep: HashSet<u64> = HashSet::new();
        if let Some(current) = current {
            keep.insert(current);
            // Keep exactly one previous generation.
            if let Some(previous) = generations.iter().copied().filter(|&g| g < current).max() {
                keep.insert(previous);
            }
        } else if let Some(latest) = generations.iter().copied().max() {
            // Orphan generation from an interrupted build: keep nothing but the
            // newest so an in-progress publish is not deleted underneath us.
            keep.insert(latest);
        }
        let mut kept = 0usize;
        for generation in generations.into_iter().rev() {
            if keep.contains(&generation) && kept < GENERATIONS_KEPT {
                kept += 1;
                continue;
            }
            let _ = fs::remove_dir_all(self.root.join(generation_name(generation)));
        }
    }
}

/// Open one generation by number (`§5.6` layout).
fn open_generation(root: &Path, number: u64) -> std::result::Result<Generation, String> {
    let dir = root.join(generation_name(number));
    if !dir.is_dir() {
        return Err(format!("代际目录不存在：{}", dir.display()));
    }
    let index = Index::open_in_dir(dir.join(TANTIVY_DIR_NAME))
        .map_err(|error| format!("打开 Tantivy 索引失败：{error}"))?;
    verify_design_schema(&index.schema())?;
    let reader = index
        .reader()
        .map_err(|error| format!("创建索引 reader 失败：{error}"))?;
    let writer = index
        .writer_with_num_threads(1, INCREMENTAL_WRITER_BUDGET)
        .map_err(|error| format!("创建索引 writer 失败：{error}"))?;
    let meta_path = dir.join(INDEX_META_DB_NAME);
    let meta = Connection::open(crate::platform::path_for_external_library(&meta_path))
        .map_err(|error| format!("打开 notes_scan 侧车失败 {}: {error}", meta_path.display()))?;
    init_scan_schema(&meta).map_err(|error| format!("初始化 notes_scan 侧车失败：{error}"))?;
    Ok(Generation {
        number,
        dir,
        index,
        reader,
        writer,
        meta,
    })
}

/// Read `index/current`; a malformed pointer is corruption, not "pending".
fn read_current_pointer(root: &Path) -> Result<Option<u64>> {
    let path = root.join(INDEX_CURRENT_NAME);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(GrainError::io_reason(
                "index_pointer",
                format!("读取索引代际指针失败 {}: {error}", path.display()),
            ))
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<u64>().map(Some).map_err(|_| {
        GrainError::io_reason("index_corrupt", format!("索引代际指针非法：{trimmed:?}"))
    })
}

fn list_generations(root: &Path) -> Vec<u64> {
    let mut generations = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return generations;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 12 && name.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(number) = name.parse::<u64>() {
                if entry.path().is_dir() {
                    generations.push(number);
                }
            }
        }
    }
    generations.sort_unstable();
    generations
}

fn generation_name(generation: u64) -> String {
    format!("{generation:012}")
}

fn index_corrupt_error() -> GrainError {
    GrainError::io_reason("index_corrupt", "索引损坏，请运行 grain index rebuild 重建")
}

/// Tantivy errors are internal I/O/schema failures; surface them as `E_IO`
/// without exposing the Tantivy error type in the public API.
fn tantivy_error(context: &str, error: tantivy::TantivyError) -> GrainError {
    GrainError::io_reason("index", format!("{context}: {error}"))
}

fn init_scan_schema(meta: &Connection) -> Result<()> {
    meta.execute_batch(
        "CREATE TABLE IF NOT EXISTS notes_scan (\
             path TEXT PRIMARY KEY, \
             norm_text TEXT NOT NULL\
         );\
         CREATE TABLE IF NOT EXISTS meta (\
             key TEXT PRIMARY KEY, \
             value TEXT NOT NULL\
         );",
    )?;
    Ok(())
}

fn scan_count_of(meta: &Connection) -> Result<(usize, u64)> {
    let count: i64 = meta.query_row("SELECT COUNT(*) FROM notes_scan", [], |row| row.get(0))?;
    let size: i64 = meta.query_row(
        "SELECT COALESCE(SUM(length(norm_text)), 0) FROM notes_scan",
        [],
        |row| row.get(0),
    )?;
    Ok((count.max(0) as usize, size.max(0) as u64))
}

fn set_meta(meta: &Connection, key: &str, value: &str) -> Result<()> {
    meta.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Read one `meta(key,value)` row from a generation sidecar (used by doctor).
pub fn read_generation_meta(dir: &Path, key: &str) -> Result<Option<String>> {
    let meta_path = dir.join(INDEX_META_DB_NAME);
    if !meta_path.is_file() {
        return Ok(None);
    }
    let meta = Connection::open(crate::platform::path_for_external_library(&meta_path))?;
    Ok(meta
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

fn read_health_file(dir: &Path) -> Option<IndexHealth> {
    let bytes = fs::read(dir.join(INDEX_HEALTH_NAME)).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    IndexHealth::from_json(&value).ok()
}

fn write_health_file(dir: &Path, health: &IndexHealth) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&health.to_json()).map_err(|error| {
        GrainError::io_reason("index_health", format!("序列化 health.json 失败：{error}"))
    })?;
    let path = dir.join(INDEX_HEALTH_NAME);
    platform::atomic_write(&path, &bytes)?;
    Ok(())
}

/// Reconcile a persisted health snapshot with the live generation.
fn apply_runtime_health(generation: &Generation, health: &IndexHealth) -> IndexHealth {
    let searcher = generation.reader.searcher();
    let mut health = health.clone();
    health.doc_count = searcher.num_docs() as usize;
    health.segments = searcher.segment_readers().len();
    health
}

fn to_tantivy_doc(fields: &IndexFields, doc: &IndexDoc) -> TantivyDocument {
    let mut document = TantivyDocument::new();
    document.add_text(fields.path, &doc.path);
    document.add_text(fields.project, &doc.project);
    for tag in &doc.tags {
        if !tag.is_empty() {
            document.add_text(fields.tags, tag);
        }
    }
    document.add_text(fields.title_display, &doc.title_display);
    document.add_text(fields.keywords_display, &doc.keywords_display);
    document.add_text(fields.created, &doc.created);
    document.add_text(fields.updated, &doc.updated);
    if let Some(note_type) = &doc.note_type {
        if !note_type.is_empty() {
            document.add_text(fields.note_type, note_type);
        }
    }
    if !doc.title_tokens.is_empty() {
        document.add_text(fields.title, &doc.title_tokens);
    }
    if !doc.keywords_tokens.is_empty() {
        document.add_text(fields.keywords, &doc.keywords_tokens);
    }
    if !doc.body_tokens.is_empty() {
        document.add_text(fields.body, &doc.body_tokens);
    }
    document
}

fn read_stored_note(
    searcher: &Searcher,
    fields: &IndexFields,
    address: DocAddress,
) -> Result<StoredNote> {
    let document: TantivyDocument = searcher
        .doc(address)
        .map_err(|error| tantivy_error("读取索引 stored 字段失败", error))?;
    let text = |field: Field| -> String {
        document
            .get_first(field)
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let tags = document
        .get_all(fields.tags)
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    let note_type = {
        let value = text(fields.note_type);
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    };
    Ok(StoredNote {
        path: text(fields.path),
        project: text(fields.project),
        tags,
        title_display: text(fields.title_display),
        keywords_display: text(fields.keywords_display),
        created: text(fields.created),
        updated: text(fields.updated),
        note_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::DataDir;
    use tempfile::TempDir;

    fn test_manager() -> (TempDir, IndexManager) {
        let dir = tempdir();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let manager = IndexManager::open(&data, &Settings::new()).unwrap();
        (dir, manager)
    }

    fn tempdir() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn doc(path: &str, title_tokens: &str, body_tokens: &str) -> IndexDoc {
        IndexDoc {
            path: path.to_string(),
            project: "grain".to_string(),
            tags: vec!["rust".to_string()],
            title_display: title_tokens.to_string(),
            keywords_display: "关键词".to_string(),
            created: "2026-01-01".to_string(),
            updated: "2026-01-02".to_string(),
            note_type: Some("note".to_string()),
            title_tokens: title_tokens.to_string(),
            keywords_tokens: String::new(),
            body_tokens: body_tokens.to_string(),
            scan_text: format!("{title_tokens} {body_tokens}"),
        }
    }

    fn term_query(field: Field, token: &str) -> Box<dyn Query> {
        Box::new(tantivy::query::TermQuery::new(
            Term::from_field_text(field, token),
            IndexRecordOption::WithFreqsAndPositions,
        ))
    }

    fn activate(
        manager: &mut IndexManager,
        generation: u64,
        docs: Vec<IndexDoc>,
    ) -> GenerationInfo {
        let settings = Settings::new();
        let info = manager
            .build_generation(
                generation,
                docs,
                BuiltWith::from_settings(&settings),
                &settings,
            )
            .unwrap();
        let mut health = IndexHealth::empty(BuiltWith::from_settings(&settings));
        health.state = IndexHealthState::Ok;
        health.doc_count = info.doc_count;
        health.segments = info.segments;
        health.last_rebuild_at = Some(now_rfc3339());
        health.last_rebuild_result = Some("ok".to_string());
        manager.activate_generation(&info, &health).unwrap();
        info
    }

    #[test]
    fn index_schema_matches_design() {
        let (schema, fields) = design_schema();
        verify_design_schema(&schema).unwrap();
        assert_eq!(verify_design_schema(&schema), Ok(()));
        assert_eq!(schema.num_fields(), 11);
        assert_eq!(
            schema.get_field_name(fields.path),
            "path",
            "field handles must line up with names"
        );
        assert_eq!(schema.get_field_name(fields.note_type), "type");
        assert_eq!(schema.get_field_name(fields.body), "body");
        // A schema with a stored `body` must be rejected: display fields are the
        // only stored text (`§5.6`).
        let mut builder = Schema::builder();
        for name in [
            "path",
            "project",
            "tags",
            "title_display",
            "keywords_display",
            "created",
            "updated",
            "type",
        ] {
            builder.add_text_field(name, STRING | STORED);
        }
        builder.add_text_field("title", positions_text());
        builder.add_text_field("keywords", positions_text());
        builder.add_text_field("body", STRING | STORED);
        assert!(
            verify_design_schema(&builder.build()).is_err(),
            "schema with stored body must fail verification"
        );

        // A schema without positions (PhraseQuery would fail at runtime) must be
        // rejected as well.
        let mut builder = Schema::builder();
        for name in [
            "path",
            "project",
            "tags",
            "title_display",
            "keywords_display",
            "created",
            "updated",
            "type",
        ] {
            builder.add_text_field(name, STRING | STORED);
        }
        let no_positions = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("whitespace")
                .set_index_option(IndexRecordOption::Basic),
        );
        for name in ["title", "keywords", "body"] {
            builder.add_text_field(name, no_positions.clone());
        }
        assert!(verify_design_schema(&builder.build()).is_err());
    }

    #[test]
    fn initial_open_is_pending_and_current_is_none() {
        let (_dir, manager) = test_manager();
        assert_eq!(manager.current_generation(), None);
        assert!(!manager.is_corrupt());
        assert_eq!(manager.health().state, IndexHealthState::Pending);
        assert_eq!(manager.doc_count(), 0);
    }

    #[test]
    fn generation_build_activate_and_pointer() {
        let (dir, mut manager) = test_manager();
        let info = activate(
            &mut manager,
            1,
            vec![
                doc("notes/grain/a.md", "连接", "数据库连接"),
                doc("notes/grain/b.md", "缓存", "缓存穿透"),
            ],
        );
        assert_eq!(info.doc_count, 2);
        assert_eq!(manager.current_generation(), Some(1));
        assert_eq!(manager.doc_count(), 2);
        assert_eq!(manager.health().state, IndexHealthState::Ok);
        let pointer = std::fs::read_to_string(dir.path().join(".grain/index/current")).unwrap();
        assert_eq!(pointer.trim(), "000000000001");
        assert!(dir
            .path()
            .join(".grain/index/000000000001/tantivy/meta.json")
            .is_file());
        assert!(dir
            .path()
            .join(".grain/index/000000000001/meta.db")
            .is_file());
        assert!(dir
            .path()
            .join(".grain/index/000000000001/health.json")
            .is_file());
        assert_eq!(manager.scan_count().unwrap(), 2);

        let (total, hits) = manager
            .query_search(&term_query(manager.fields().title, "连接"), 10)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1.path, "notes/grain/a.md");
        assert_eq!(hits[0].1.tags, vec!["rust".to_string()]);
        assert_eq!(hits[0].1.keywords(), vec!["关键词".to_string()]);
    }

    #[test]
    fn incremental_upsert_is_immediately_searchable_without_duplicates() {
        let (_dir, mut manager) = test_manager();
        activate(&mut manager, 1, vec![doc("notes/grain/a.md", "连接", "")]);
        let mut updated = doc("notes/grain/a.md", "缓存", "缓存穿透");
        updated.title_display = "缓存".to_string();
        manager.upsert_document(&updated).unwrap();
        manager.commit_and_reload().unwrap();

        let (old_total, _) = manager
            .query_search(&term_query(manager.fields().title, "连接"), 10)
            .unwrap();
        assert_eq!(old_total, 0, "old title token must be gone");
        let (new_total, hits) = manager
            .query_search(&term_query(manager.fields().title, "缓存"), 10)
            .unwrap();
        assert_eq!(new_total, 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1.path, "notes/grain/a.md");
        assert_eq!(manager.doc_count(), 1, "no duplicate document for the path");
        assert_eq!(
            manager.scan_text("notes/grain/a.md").unwrap().as_deref(),
            Some("缓存 缓存穿透")
        );
        assert_eq!(manager.scan_count().unwrap(), 1);
    }

    #[test]
    fn delete_document_removes_doc_and_scan_row() {
        let (_dir, mut manager) = test_manager();
        activate(
            &mut manager,
            1,
            vec![
                doc("notes/grain/a.md", "连接", ""),
                doc("notes/grain/b.md", "缓存", ""),
            ],
        );
        manager.delete_document("notes/grain/a.md").unwrap();
        manager.commit_and_reload().unwrap();
        assert_eq!(manager.doc_count(), 1);
        assert_eq!(manager.scan_count().unwrap(), 1);
        let (total, _) = manager
            .query_search(&term_query(manager.fields().title, "连接"), 10)
            .unwrap();
        assert_eq!(total, 0);
        assert_eq!(manager.scan_text("notes/grain/a.md").unwrap(), None);
    }

    #[test]
    fn failed_activation_keeps_previous_generation() {
        let (_dir, mut manager) = test_manager();
        activate(&mut manager, 1, vec![doc("notes/grain/a.md", "连接", "")]);
        let settings = Settings::new();
        let info = manager
            .build_generation(
                2,
                vec![doc("notes/grain/b.md", "缓存", "")],
                BuiltWith::from_settings(&settings),
                &settings,
            )
            .unwrap();
        // A wrong expected document count must abort activation.
        let bad = GenerationInfo {
            doc_count: info.doc_count + 1,
            ..info.clone()
        };
        let error = manager
            .activate_generation(
                &bad,
                &IndexHealth::empty(BuiltWith::from_settings(&settings)),
            )
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Io);
        assert_eq!(manager.current_generation(), Some(1));
        assert_eq!(manager.health().state, IndexHealthState::Ok);
        manager.discard_generation(2);
        assert_eq!(manager.current_generation(), Some(1));
        let (total, _) = manager
            .query_search(&term_query(manager.fields().title, "连接"), 10)
            .unwrap();
        assert_eq!(total, 1, "previous generation stays usable");
    }

    #[test]
    fn previous_generation_is_kept_and_older_ones_pruned() {
        let (dir, mut manager) = test_manager();
        activate(&mut manager, 1, vec![doc("notes/grain/a.md", "连接", "")]);
        manager.discard_generation(1);
        activate(&mut manager, 2, vec![doc("notes/grain/b.md", "缓存", "")]);
        activate(&mut manager, 3, vec![doc("notes/grain/c.md", "穿透", "")]);
        let root = dir.path().join(".grain/index");
        assert!(root.join("000000000003").is_dir());
        assert!(root.join("000000000002").is_dir());
        assert!(
            !root.join("000000000001").exists(),
            "only current + previous are kept (§5.13)"
        );
    }

    #[test]
    fn scan_sidecar_substring_and_budget() {
        let (_dir, mut manager) = test_manager();
        let mut first = doc("notes/grain/a.md", "连接", "数据库连接池");
        first.scan_text = "连接池 数据库连接".to_string();
        let mut second = doc("notes/grain/b.md", "缓存", "缓存穿透");
        second.scan_text = "缓存穿透 链路追踪".to_string();
        activate(&mut manager, 1, vec![first, second]);
        let (paths, truncated) = manager.scan_substring_paths("数据", 5_000).unwrap();
        assert_eq!(paths, vec!["notes/grain/a.md".to_string()]);
        assert!(!truncated);
        let (all_paths, _) = manager.scan_substring_paths("穿", 5_000).unwrap();
        assert_eq!(
            all_paths,
            vec!["notes/grain/b.md".to_string()],
            "substring is literal, not bigram"
        );
        // Budget 0 truncates after the first matching row.
        let (first, truncated) = manager.scan_substring_paths("连接", 0).unwrap();
        assert_eq!(first, vec!["notes/grain/a.md".to_string()]);
        assert!(truncated);
        let rows = manager.scan_rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "notes/grain/a.md");
        // Startup repair reads paths only (design D3): the path list must match
        // the full scan rows exactly, without touching normalised text.
        assert_eq!(
            manager.scan_paths().unwrap(),
            rows.iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<String>>()
        );
    }

    #[test]
    fn health_json_contract_fields_round_trip() {
        let (_dir, mut manager) = test_manager();
        activate(&mut manager, 1, vec![doc("notes/grain/a.md", "连接", "")]);
        let mut health = manager.health();
        health.state = IndexHealthState::Degraded;
        health.reason = Some("rebuild_failed".to_string());
        health.pending = vec!["notes/grain/b.md".to_string()];
        health.pending_count = 3;
        health.unindexed = vec!["notes/grain/c.md".to_string()];
        health.unindexed_count = 4;
        health.drift_count = 2;
        health.drift_last_at = Some("2026-01-01T00:00:00Z".to_string());
        health.last_rebuild_at = Some("2026-01-01T00:00:01Z".to_string());
        health.last_rebuild_result = Some("ok".to_string());
        health.last_rebuild_duration_ms = Some(42);
        manager.save_health(&health).unwrap();

        let json = manager.health().to_json();
        for key in [
            "v",
            "state",
            "reason",
            "pending",
            "pendingCount",
            "unindexed",
            "unindexedCount",
            "drift",
            "lastRebuild",
            "builtWith",
            "segments",
            "docCount",
            "updatedAt",
        ] {
            assert!(json.get(key).is_some(), "health.json 缺少字段 {key}");
        }
        assert_eq!(json["v"], 1);
        assert_eq!(json["state"], "degraded");
        assert_eq!(json["pendingCount"], 3);
        assert_eq!(json["lastRebuild"]["durationMs"], 42);
        let parsed = IndexHealth::from_json(&json).unwrap();
        assert_eq!(parsed.state, IndexHealthState::Degraded);
        assert_eq!(parsed.pending_count, 3);
        assert_eq!(parsed.drift_count, 2);
        let mut unsupported = json.clone();
        unsupported["v"] = 2.into();
        assert!(IndexHealth::from_json(&unsupported).is_err());
    }

    #[test]
    fn corrupt_pointer_marks_index_corrupt() {
        let dir = tempdir();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        std::fs::write(data.index_current_path(), b"not-a-generation\n").unwrap();
        let manager = IndexManager::open(&data, &Settings::new()).unwrap();
        assert!(manager.is_corrupt());
        assert_eq!(manager.health().state, IndexHealthState::Corrupt);
        assert!(manager.scan_count().is_err());
        assert!(
            manager.health().reason.as_deref() == Some("index_pointer")
                || manager.health().reason.as_deref() == Some("index_corrupt")
        );
    }
}
