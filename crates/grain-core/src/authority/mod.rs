//! Authority layer: SQLite `authority.db` (files/intents/trash/meta), intent
//! state machine records and the content-addressed object store references
//! (`docs/architecture.md` §5.4/§5.5/§6.13).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use parking_lot::Mutex;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};

use crate::constants::{AUTHORITY_SCHEMA_VERSION, FORMAT_VERSION};
use crate::error::{GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::types::Domain;

/// Read pool size (§5.4: default 4, up to 8 on demand).
const READ_POOL_SIZE: usize = 4;
const BUSY_TIMEOUT_MS: u64 = 5000;

/// Schema v1 (`§5.4`). Extra indexes are internal and do not change the table
/// contract.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS files(
  path       TEXT PRIMARY KEY,
  domain     TEXT NOT NULL,
  sha256     TEXT NOT NULL,
  size       INTEGER NOT NULL,
  written_by TEXT NOT NULL,
  written_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS intents(
  id          TEXT PRIMARY KEY,
  kind        TEXT NOT NULL,
  source      TEXT NOT NULL,
  path        TEXT NOT NULL,
  target_path TEXT,
  new_sha256  TEXT,
  old_sha256  TEXT,
  written_by  TEXT NOT NULL,
  state       TEXT NOT NULL,
  reason      TEXT,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS trash(
  id         TEXT PRIMARY KEY,
  path       TEXT NOT NULL,
  domain     TEXT NOT NULL,
  sha256     TEXT NOT NULL,
  size       INTEGER NOT NULL,
  deleted_at TEXT NOT NULL,
  written_by TEXT,
  reason     TEXT
);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE UNIQUE INDEX IF NOT EXISTS ux_trash_path_sha256 ON trash(path, sha256);
CREATE INDEX IF NOT EXISTS ix_trash_deleted_at ON trash(deleted_at);
CREATE INDEX IF NOT EXISTS ix_intents_created_at ON intents(created_at);
CREATE INDEX IF NOT EXISTS ix_files_sha256 ON files(sha256);
"#;

/// A row of the `files` table (only currently existing entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub path: String,
    pub domain: Domain,
    pub sha256: String,
    pub size: u64,
    pub written_by: String,
    pub written_at: String,
}

/// A row of the `intents` table. `state` is `prepared|file_written|authority_committed|failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentRecord {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub path: String,
    pub target_path: Option<String>,
    pub new_sha256: Option<String>,
    pub old_sha256: Option<String>,
    pub written_by: String,
    pub state: String,
    pub reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A row of the `trash` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashRecord {
    pub id: String,
    pub path: String,
    pub domain: Domain,
    pub sha256: String,
    pub size: u64,
    pub deleted_at: String,
    pub written_by: Option<String>,
    pub reason: Option<String>,
}

/// Intent kinds (`§5.4`).
pub mod intent_kind {
    pub const WRITE: &str = "write";
    pub const DELETE: &str = "delete";
    pub const RENAME: &str = "rename";
    pub const RESTORE: &str = "restore";
    pub const ACCEPT_EXTERNAL: &str = "accept-external";
}

/// Intent states (`§5.4`).
pub mod intent_state {
    pub const PREPARED: &str = "prepared";
    pub const FILE_WRITTEN: &str = "file_written";
    pub const AUTHORITY_COMMITTED: &str = "authority_committed";
    pub const FAILED: &str = "failed";
}

/// Intent sources (`§5.4`).
pub mod intent_source {
    pub const OBJECT: &str = "object";
    pub const EXTERNAL: &str = "external";
}

/// Writers recorded in `files.written_by` / `intents.written_by` (`§5.4`).
pub mod written_by {
    pub const AI: &str = "ai";
    pub const IMPORT: &str = "import";
    pub const MERGE: &str = "merge";
    pub const SYNC: &str = "sync";
    pub const ACCEPT_EXTERNAL: &str = "accept-external";
    pub const RESTORE: &str = "restore";
}

/// Trash reasons (`§5.4`).
pub mod trash_reason {
    pub const USER_DELETE: &str = "user_delete";
    pub const OVERWRITE: &str = "overwrite";
    pub const REPLACE: &str = "replace";
    pub const CLEANUP: &str = "cleanup";
    pub const EXTERNAL_DELETE: &str = "external_delete";
}

/// `authority.db` handle. One writer connection plus a small read pool
/// (`§5.4` connection policy).
pub struct Authority {
    db_path: PathBuf,
    write: Mutex<Connection>,
    reads: Mutex<Vec<Connection>>,
}

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority")
            .field("db_path", &self.db_path)
            .finish()
    }
}

impl Authority {
    /// Open (or initialize schema v1) the authority database.
    pub fn open(data_dir: &DataDir) -> Result<Self> {
        let db_path = data_dir.authority_db_path();
        if let Some(parent) = db_path.parent() {
            // Ensures `.grain/authority/` exists with restricted permissions. The
            // platform layer only touches directory ACLs (never recursive file
            // ACLs), so reopening an existing authority database is safe.
            crate::platform::ensure_private_dir(parent)?;
        }
        let write = open_write_connection(&db_path)?;
        init_schema(&write)?;
        Ok(Self {
            db_path,
            write: Mutex::new(write),
            reads: Mutex::new(Vec::new()),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    // --- read helpers -----------------------------------------------------

    fn with_read<T>(&self, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self.reads.lock().pop();
        let connection = match connection {
            Some(connection) => connection,
            None => open_read_connection(&self.db_path)?,
        };
        let result = read(&connection);
        let mut pool = self.reads.lock();
        if pool.len() < READ_POOL_SIZE {
            pool.push(connection);
        }
        result
    }

    // --- files ------------------------------------------------------------

    /// Look up one `files` row.
    pub fn file(&self, path: &str) -> Result<Option<FileRecord>> {
        self.with_read(|connection| {
            let raw = connection
                .query_row(
                    "SELECT path, domain, sha256, size, written_by, written_at \
                     FROM files WHERE path = ?1",
                    params![path],
                    raw_file_row,
                )
                .optional()?;
            raw.map(finish_file).transpose()
        })
    }

    /// All `files` rows ordered by path (streaming-friendly for rebuilds).
    pub fn files(&self) -> Result<Vec<FileRecord>> {
        self.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT path, domain, sha256, size, written_by, written_at \
                 FROM files ORDER BY path",
            )?;
            let rows = statement.query_map([], raw_file_row)?;
            let mut records = Vec::new();
            for row in rows {
                records.push(finish_file(row?)?);
            }
            Ok(records)
        })
    }

    /// `files` rows whose path starts with `prefix` (SQL LIKE, ASCII case
    /// insensitive; callers fold-compare the results).
    pub fn files_under(&self, prefix: &str) -> Result<Vec<FileRecord>> {
        let pattern = format!("{}%", escape_like(prefix));
        self.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT path, domain, sha256, size, written_by, written_at \
                 FROM files WHERE path LIKE ?1 ESCAPE '\\' ORDER BY path",
            )?;
            let rows = statement.query_map(params![pattern], raw_file_row)?;
            let mut records = Vec::new();
            for row in rows {
                records.push(finish_file(row?)?);
            }
            Ok(records)
        })
    }

    /// Paths of the notes-domain files, ordered by path.
    ///
    /// Startup index-repair only needs the note paths for its completeness check;
    /// reading full [`FileRecord`] rows (and the scan sidecar's `norm_text`) for
    /// 50k notes is measurable startup work that the check never uses (design D3).
    pub fn note_paths(&self) -> Result<Vec<String>> {
        self.with_read(|connection| {
            let mut statement = connection
                .prepare("SELECT path FROM files WHERE domain = 'notes' ORDER BY path")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut paths = Vec::new();
            for row in rows {
                paths.push(row?);
            }
            Ok(paths)
        })
    }

    /// `(path, sha256)` for the given row offsets in `ORDER BY path` order.
    ///
    /// Recovery samples a fixed number of objects; loading every `FileRecord`
    /// row just to pick 32 of them is avoidable startup work (design D3). Each
    /// offset is one indexed lookup; a missing offset yields `None`.
    pub fn file_samples(&self, offsets: &[usize]) -> Result<Vec<Option<(String, String)>>> {
        self.with_read(|connection| {
            let mut statement = connection
                .prepare("SELECT path, sha256 FROM files ORDER BY path LIMIT 1 OFFSET ?1")?;
            let mut out = Vec::with_capacity(offsets.len());
            for offset in offsets {
                let row = statement
                    .query_row(params![*offset as i64], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()?;
                out.push(row);
            }
            Ok(out)
        })
    }

    /// Number of rows in `files`.
    pub fn file_count(&self) -> Result<usize> {
        self.with_read(|connection| {
            let count: i64 =
                connection.query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
            Ok(count.max(0) as usize)
        })
    }

    /// Insert or replace one `files` row.
    pub fn upsert_file(&self, record: &FileRecord) -> Result<()> {
        let connection = self.write.lock();
        upsert_file_on(&connection, record)
    }

    /// Delete one `files` row.
    pub fn delete_file(&self, path: &str) -> Result<()> {
        let connection = self.write.lock();
        connection.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Replace the whole `files` table with `records` in one transaction
    /// (`§5.4` transaction boundary; `backup import --mode replace` authority
    /// rebuild, design D4 step 4).
    ///
    /// `trash`, `intents`, `meta` and the audit/index state are untouched by
    /// design: replace rebuilds the authoritative rows from the restored files
    /// while the recycle-bin history stays recoverable. The transaction makes
    /// the swap all-or-nothing, so a crash either keeps the previous rows (the
    /// restore-site journal then rolls back) or has the fully rebuilt set.
    ///
    /// The caller is the single writer (maintenance gate/write lock, `§10.4`)
    /// and owns the journal phase semantics; this method only commits the rows.
    pub fn replace_files(&self, records: &[FileRecord]) -> Result<()> {
        let mut connection = self.write.lock();
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM files", [])?;
        for record in records {
            upsert_file_on(&transaction, record)?;
        }
        transaction.commit()?;
        Ok(())
    }

    // --- intents ----------------------------------------------------------

    /// Insert an intent row.
    pub fn insert_intent(&self, intent: &IntentRecord) -> Result<()> {
        let connection = self.write.lock();
        insert_intent_on(&connection, intent)
    }

    /// Update an intent's state (and optional failure reason).
    pub fn update_intent_state(&self, id: &str, state: &str, reason: Option<&str>) -> Result<()> {
        let connection = self.write.lock();
        update_intent_state_on(&connection, id, state, reason)
    }

    /// Atomically commit `files` rows + intent state in one transaction
    /// (transaction boundary from §5.4).
    pub fn commit_write(
        &self,
        upserts: &[FileRecord],
        deletes: &[String],
        intent_id: &str,
        state: &str,
    ) -> Result<()> {
        let mut connection = self.write.lock();
        let transaction = connection.transaction()?;
        for record in upserts {
            upsert_file_on(&transaction, record)?;
        }
        for path in deletes {
            transaction.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        }
        update_intent_state_on(&transaction, intent_id, state, None)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn intent(&self, id: &str) -> Result<Option<IntentRecord>> {
        self.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, kind, source, path, target_path, new_sha256, old_sha256, \
                            written_by, state, reason, created_at, updated_at \
                     FROM intents WHERE id = ?1",
                    params![id],
                    raw_intent_row,
                )
                .optional()?)
        })
    }

    /// All intents ordered by `created_at` ascending.
    pub fn intents(&self) -> Result<Vec<IntentRecord>> {
        self.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, kind, source, path, target_path, new_sha256, old_sha256, \
                        written_by, state, reason, created_at, updated_at \
                 FROM intents ORDER BY created_at ASC, id ASC",
            )?;
            let rows = statement.query_map([], raw_intent_row)?;
            let mut records = Vec::new();
            for row in rows {
                records.push(row?);
            }
            Ok(records)
        })
    }

    pub fn delete_intent(&self, id: &str) -> Result<()> {
        let connection = self.write.lock();
        connection.execute("DELETE FROM intents WHERE id = ?1", params![id])?;
        Ok(())
    }

    // --- trash ------------------------------------------------------------

    /// Idempotently register a trash row (judged by `(path, sha256)`).
    /// Returns `true` when a new row was inserted.
    pub fn register_trash(&self, record: &TrashRecord) -> Result<bool> {
        let connection = self.write.lock();
        Ok(insert_trash_on(&connection, record)? > 0)
    }

    /// Look up the trash row for a `(path, sha256)` pair (idempotent delete
    /// retries reuse it instead of creating a duplicate).
    pub fn find_trash_by_path_sha(&self, path: &str, sha256: &str) -> Result<Option<TrashRecord>> {
        self.with_read(|connection| {
            connection
                .query_row(
                    "SELECT id, path, domain, sha256, size, deleted_at, written_by, reason \
                     FROM trash WHERE path = ?1 AND sha256 = ?2",
                    params![path, sha256],
                    raw_trash_row,
                )
                .optional()?
                .map(finish_trash)
                .transpose()
        })
    }

    /// Idempotently register a trash row and delete the `files` row in the
    /// fixed two-step order (§5.4).
    pub fn trash_and_remove_file(&self, record: &TrashRecord, intent_id: &str) -> Result<()> {
        // Step 1: its own transaction; the object stays referenced by trash even
        // if the process dies before step 2.
        self.register_trash(record)?;
        // Step 2: delete the `files` row and mark the intent committed atomically.
        let mut connection = self.write.lock();
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM files WHERE path = ?1", params![record.path])?;
        update_intent_state_on(
            &transaction,
            intent_id,
            intent_state::AUTHORITY_COMMITTED,
            None,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn trash(&self, id: &str) -> Result<Option<TrashRecord>> {
        self.with_read(|connection| {
            connection
                .query_row(
                    "SELECT id, path, domain, sha256, size, deleted_at, written_by, reason \
                     FROM trash WHERE id = ?1",
                    params![id],
                    raw_trash_row,
                )
                .optional()?
                .map(finish_trash)
                .transpose()
        })
    }

    /// Page of trash rows ordered by `deleted_at` descending plus the total.
    pub fn list_trash(&self, limit: usize, offset: usize) -> Result<(Vec<TrashRecord>, usize)> {
        self.with_read(|connection| {
            let total: i64 =
                connection.query_row("SELECT COUNT(*) FROM trash", [], |row| row.get(0))?;
            let mut statement = connection.prepare(
                "SELECT id, path, domain, sha256, size, deleted_at, written_by, reason \
                 FROM trash ORDER BY deleted_at DESC, id ASC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement.query_map(params![limit as i64, offset as i64], raw_trash_row)?;
            let mut records = Vec::new();
            for row in rows {
                records.push(finish_trash(row?)?);
            }
            Ok((records, total.max(0) as usize))
        })
    }

    pub fn delete_trash(&self, id: &str) -> Result<()> {
        let connection = self.write.lock();
        connection.execute("DELETE FROM trash WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Remove trash rows older than the RFC3339 cutoff. Returns removed count.
    pub fn purge_trash_before(&self, cutoff: &str) -> Result<usize> {
        let connection = self.write.lock();
        let removed =
            connection.execute("DELETE FROM trash WHERE deleted_at < ?1", params![cutoff])?;
        Ok(removed)
    }

    pub fn trash_count(&self) -> Result<usize> {
        self.with_read(|connection| {
            let count: i64 =
                connection.query_row("SELECT COUNT(*) FROM trash", [], |row| row.get(0))?;
            Ok(count.max(0) as usize)
        })
    }

    // --- meta -------------------------------------------------------------

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.with_read(|connection| read_meta(connection, key))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let connection = self.write.lock();
        write_meta_on(&connection, key, value)
    }

    /// Run `PRAGMA integrity_check` and baseline table checks.
    pub fn integrity_check(&self) -> Result<()> {
        self.with_read(|connection| {
            let mut statement = connection.prepare("PRAGMA integrity_check")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let line = row?;
                if line != "ok" {
                    return Err(GrainError::io_reason(
                        "authority_integrity",
                        format!("权威库完整性检查失败：{line}"),
                    ));
                }
            }
            let mut required: HashSet<String> =
                ["files", "intents", "trash", "meta"].into_iter().map(str::to_string).collect();
            let mut tables = connection.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )?;
            let rows = tables.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                required.remove(&row?);
            }
            if !required.is_empty() {
                return Err(GrainError::io_reason(
                    "authority_schema",
                    format!("权威库缺少表：{}", required.into_iter().collect::<Vec<_>>().join(",")),
                ));
            }
            let schema_version = read_meta(connection, "schema_version")?;
            if schema_version.as_ref() != Some(&AUTHORITY_SCHEMA_VERSION.to_string()) {
                return Err(GrainError::io_reason(
                    "authority_schema",
                    format!(
                        "schema_version 不匹配：期望 {AUTHORITY_SCHEMA_VERSION}，实际 {schema_version:?}"
                    ),
                ));
            }
            let format_version = read_meta(connection, "format_version")?;
            if format_version.as_ref() != Some(&FORMAT_VERSION.to_string()) {
                return Err(GrainError::io_reason(
                    "authority_schema",
                    format!(
                        "format_version 不匹配：期望 {FORMAT_VERSION}，实际 {format_version:?}"
                    ),
                ));
            }
            Ok(())
        })
    }
}

// --- connection setup ------------------------------------------------------

fn open_write_connection(path: &Path) -> Result<Connection> {
    let connection =
        Connection::open(crate::platform::path_for_external_library(path)).map_err(|error| {
            GrainError::io_reason(
                "sqlite",
                format!("打开权威库失败 {}: {error}", path.display()),
            )
        })?;
    connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    // page_size only takes effect on a fresh database; harmless otherwise.
    connection.execute_batch(
        "PRAGMA page_size=4096;\n\
         PRAGMA synchronous=NORMAL;\n\
         PRAGMA foreign_keys=ON;",
    )?;
    let mode: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(GrainError::io_reason(
            "sqlite_wal",
            format!("权威库无法启用 WAL（当前 {mode}）：{}", path.display()),
        ));
    }
    Ok(connection)
}

fn open_read_connection(path: &Path) -> Result<Connection> {
    let connection =
        Connection::open(crate::platform::path_for_external_library(path)).map_err(|error| {
            GrainError::io_reason(
                "sqlite",
                format!("打开权威库只读连接失败 {}: {error}", path.display()),
            )
        })?;
    connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    // Same-process read pool: keep the connection read-only at the SQL layer so
    // WAL shared-memory handling stays simple on Windows.
    connection.execute_batch("PRAGMA query_only=ON;")?;
    Ok(connection)
}

fn init_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(SCHEMA_SQL)?;
    let stored_schema = read_meta(connection, "schema_version")?;
    match stored_schema {
        None => {
            write_meta_on(
                connection,
                "schema_version",
                &AUTHORITY_SCHEMA_VERSION.to_string(),
            )?;
            write_meta_on(connection, "format_version", &FORMAT_VERSION.to_string())?;
        }
        Some(value) => {
            let version: u32 = value.parse().map_err(|_| {
                GrainError::io_reason(
                    "authority_schema",
                    format!("schema_version 非法：{value:?}"),
                )
            })?;
            if version != AUTHORITY_SCHEMA_VERSION {
                return Err(GrainError::unsupported(format!(
                    "权威库 schema_version={version} 与当前 {} 不兼容：请使用匹配版本的 Grain 或从备份恢复",
                    AUTHORITY_SCHEMA_VERSION
                ))
                .with_reason("authority_schema"));
            }
            match read_meta(connection, "format_version")? {
                None => write_meta_on(connection, "format_version", &FORMAT_VERSION.to_string())?,
                Some(format) => {
                    let format: u32 = format.parse().map_err(|_| {
                        GrainError::io_reason(
                            "authority_schema",
                            format!("format_version 非法：{format:?}"),
                        )
                    })?;
                    if format != FORMAT_VERSION {
                        return Err(GrainError::unsupported(format!(
                            "数据目录 format_version={format} 与当前 {FORMAT_VERSION} 不兼容：请先迁移或从备份恢复"
                        ))
                        .with_reason("format_version"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn read_meta(connection: &Connection, key: &str) -> Result<Option<String>> {
    Ok(connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn write_meta_on(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// --- row mapping -----------------------------------------------------------

type RawFileRow = (String, String, String, i64, String, String);

fn raw_file_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawFileRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn finish_file(raw: RawFileRow) -> Result<FileRecord> {
    Ok(FileRecord {
        path: raw.0,
        domain: parse_domain(&raw.1)?,
        sha256: raw.2,
        size: raw.3.max(0) as u64,
        written_by: raw.4,
        written_at: raw.5,
    })
}

fn raw_intent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<IntentRecord> {
    Ok(IntentRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        source: row.get(2)?,
        path: row.get(3)?,
        target_path: row.get(4)?,
        new_sha256: row.get(5)?,
        old_sha256: row.get(6)?,
        written_by: row.get(7)?,
        state: row.get(8)?,
        reason: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

type RawTrashRow = (
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
);

fn raw_trash_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTrashRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn finish_trash(raw: RawTrashRow) -> Result<TrashRecord> {
    Ok(TrashRecord {
        id: raw.0,
        path: raw.1,
        domain: parse_domain(&raw.2)?,
        sha256: raw.3,
        size: raw.4.max(0) as u64,
        deleted_at: raw.5,
        written_by: raw.6,
        reason: raw.7,
    })
}

fn parse_domain(value: &str) -> Result<Domain> {
    match value {
        "notes" => Ok(Domain::Notes),
        "secrets" => Ok(Domain::Secrets),
        other => Err(GrainError::io_reason(
            "authority_domain",
            format!("权威库包含未知 domain：{other:?}"),
        )),
    }
}

// --- statement helpers (usable inside and outside a transaction) -----------

fn upsert_file_on(connection: &Connection, record: &FileRecord) -> Result<()> {
    connection.execute(
        "INSERT INTO files(path, domain, sha256, size, written_by, written_at) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(path) DO UPDATE SET \
           domain = excluded.domain, \
           sha256 = excluded.sha256, \
           size = excluded.size, \
           written_by = excluded.written_by, \
           written_at = excluded.written_at",
        params![
            record.path,
            record.domain.as_str(),
            record.sha256,
            record.size as i64,
            record.written_by,
            record.written_at
        ],
    )?;
    Ok(())
}

fn insert_intent_on(connection: &Connection, intent: &IntentRecord) -> Result<()> {
    connection.execute(
        "INSERT INTO intents(id, kind, source, path, target_path, new_sha256, old_sha256, \
                             written_by, state, reason, created_at, updated_at) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            intent.id,
            intent.kind,
            intent.source,
            intent.path,
            intent.target_path,
            intent.new_sha256,
            intent.old_sha256,
            intent.written_by,
            intent.state,
            intent.reason,
            intent.created_at,
            intent.updated_at
        ],
    )?;
    Ok(())
}

fn update_intent_state_on(
    connection: &Connection,
    id: &str,
    state: &str,
    reason: Option<&str>,
) -> Result<()> {
    connection.execute(
        "UPDATE intents SET state = ?2, reason = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, state, reason, now_rfc3339()],
    )?;
    Ok(())
}

fn insert_trash_on(connection: &Connection, record: &TrashRecord) -> Result<usize> {
    let inserted = connection.execute(
        "INSERT OR IGNORE INTO trash(id, path, domain, sha256, size, deleted_at, written_by, reason) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            record.id,
            record.path,
            record.domain.as_str(),
            record.sha256,
            record.size as i64,
            record.deleted_at,
            record.written_by,
            record.reason
        ],
    )?;
    Ok(inserted)
}

fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// New opaque id for intents/trash rows.
pub fn new_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

#[cfg(test)]
mod tests;
