# crash-recovery Specification

## Purpose

Defines the observable contract for the single crash-recovery state machine: intent lifecycle, forward/rollback convergence, recovery ordering, idempotency, failure reporting, and degraded operation after a crash or interrupted operation.

## Requirements

### Requirement: Intent lifecycle and transaction boundary
Every content write, rename, delete, restore or accepted-external file SHALL create an intent with kind, source, path, target fields, hashes, writer identity and state. Authority changes and intent state SHALL commit atomically; filesystem steps SHALL converge by hash and be idempotent.
#### Scenario: Write interrupted after file write
- **WHEN** an intent is `file_written` and the file hash matches the recorded new hash
- **THEN** recovery writes the object, commits the authority record, updates the index, and clears the intent exactly once

#### Scenario: Delete interrupted before authority commit
- **WHEN** a delete intent exists and the trashed file/object and authority rows disagree
- **THEN** recovery idempotently registers the trash entry, removes the authority row and index entry, and clears the intent

### Requirement: Recovery ordering on startup
`recovery.run` SHALL execute in the documented fixed order and MUST complete or explicitly degrade before the daemon becomes ready, listens, or starts watching. P2/P3 extension points SHALL be skipped in P0 without fabricated success.
#### Scenario: Intent recovery runs before watch
- **WHEN** the daemon starts with unfinished intents
- **THEN** recovery converges them before the watch starts, so the watch cannot mistake recovery writes for external edits

#### Scenario: Extension point absent
- **WHEN** no P2/P3 sites exist
- **THEN** recovery skips the extension points without error or fabricated success, and health reports ready

### Requirement: Failed intent reporting and no silent success
If convergence cannot be completed safely, the daemon SHALL record a stable failure reason, keep the site for later recovery/doctor, and expose a degraded state rather than reporting success. Failed intents SHALL be logged (kind/path/reason, no plaintext) and removed only after logging; `doctor` SHALL be able to surface recent failures and the required repair action.

#### Scenario: Unrecoverable hash mismatch
- **WHEN** a `write`/`file_written` recovery site has a target file whose hash matches neither the recorded new nor old hash
- **THEN** it does not accept that target as the new version: it restores the recorded old object bytes (or removes the file when no old bytes exist, per the §6.13 rollback rule), records a stable failure reason, keeps the site for inspection, and does not report the operation as successful
- **AND** recovery never silently overwrites unrelated external bytes that do not belong to a recorded intent site

#### Scenario: Doctor reports failures
- **WHEN** recent failed intents exist
- **THEN** `doctor check` reports the stable reason and an actionable next step without leaking note contents

### Requirement: Index and object repair
After intent convergence, recovery SHALL repair pending index and scan-sidecar entries from authoritative records and SHALL sample authoritative/object hashes. Missing or mismatched objects SHALL mark the daemon degraded and MUST NOT be silently treated as healthy; index rebuild SHALL be the explicit repair path.

#### Scenario: Index lags after crash
- **WHEN** authority records exist but the index or scan sidecar is missing entries
- **THEN** recovery adds the missing entries without duplicating existing ones and health reflects the repair

#### Scenario: Object hash mismatch
- **WHEN** a referenced object fails its hash check
- **THEN** health becomes degraded, reads return `E_IO`/`object_integrity`, and doctor recommends rebuild/restore rather than hiding the problem

### Requirement: Locking and concurrency during recovery
Recovery SHALL run under the write lock and maintenance gate with the listener paused (or not yet started), and MUST hold those protections for its whole duration. Concurrent writers and write commands SHALL be rejected with `E_BUSY`; read-only commands MAY continue with old generations/records. Recovery SHALL NOT be triggered concurrently by multiple entry points.

#### Scenario: Write attempts during recovery
- **WHEN** a business write arrives while recovery holds the maintenance gate
- **THEN** it returns `E_BUSY` and is not queued as if it had succeeded

#### Scenario: Duplicate recovery requests
- **WHEN** two recovery triggers fire at the same time
- **THEN** only one runs; the other observes the protected state and does not start a second recovery

### Requirement: Sync window convergence during startup recovery
Recovery SHALL converge a persisted `syncWindow` before the watcher starts and before the daemon becomes ready to serve writes, following the fixed recovery order. If `syncWindow.preHead` equals the current `HEAD`, recovery SHALL clear the window without changing authority/index/`notes_scan`. Otherwise it SHALL converge each affected path from the workspace: existing paths are re-registered from their bytes (`written_by=sync`, index and `notes_scan` upserted), missing paths are removed from authority/Tantivy/`notes_scan` and MUST NOT be restored or written to the trash, and renames are handled as "old path missing" plus "new path existing". The window SHALL be cleared only after convergence; convergence SHALL be idempotent across repeated crashes. If the git repository is unavailable the window SHALL remain with a stuck marker, `doctor` SHALL report `sync.window_stuck`, and business writes SHALL return `E_BUSY` rather than claim success.

#### Scenario: Sync window is converged before watch starts
- **WHEN** the daemon starts with a persisted `syncWindow` after a crashed pull
- **THEN** backlogged intents are converged first, then the sync window is converged per path, then the index is repaired, all before the watcher starts

#### Scenario: Window not yet effective
- **WHEN** a persisted window's `preHead` equals the current `HEAD` at startup
- **THEN** recovery clears the window and changes no authority, index or `notes_scan` row

#### Scenario: Window with pulled changes
- **WHEN** the pull already changed `HEAD` and the work tree before the crash
- **THEN** existing paths match the pulled bytes, missing paths disappear from authority/index/`notes_scan` without restore or trash entries, and the window is cleared once

#### Scenario: Git unavailable keeps the window and blocks writes
- **WHEN** the git repository cannot be read during recovery
- **THEN** the window is kept with a stuck marker, `doctor` reports `sync.window_stuck`, and business writes return `E_BUSY`

### Requirement: Backup restore site convergence during startup recovery
Recovery SHALL scan `backup-restore/*/journal.json` and `backup-restore/*/curation-pending.json` before the daemon becomes ready to serve writes. A `curation-pending.json` site SHALL be treated as a valid pending scene and left intact. A journal SHALL be converged by phase: `staging`/`validated`/`completed`/`rolled-back` → clean residual state; `moving-aside`/`applying`/`rolling-back` → roll back (move old `notes/`/`secrets/` back, delete new data); `rebuilding-index` → roll forward (rebuild the index from the restored files and complete); unknown or corrupt phase → change no data, keep the site and report it. Convergence SHALL be idempotent and MUST NOT report a failed or incomplete import as successful.

#### Scenario: Rollback after a crash during applying
- **WHEN** the daemon starts after a replace crashed while applying new data
- **THEN** the old directories are moved back, the new data removed, the journal marked rolled back, and the daemon continues startup with the pre-import data

#### Scenario: Roll forward after a crash during index rebuild
- **WHEN** the daemon starts after a replace crashed with phase `rebuilding-index`
- **THEN** the index is rebuilt from the restored files, the journal is completed, and no second copy of the data is produced

#### Scenario: Pending curation is preserved
- **WHEN** the daemon starts with a `curation-pending.json` site
- **THEN** recovery leaves the site untouched, does not clean it as a failed import, and `doctor` can point at the pending curation

#### Scenario: Corrupt journal is reported, not guessed
- **WHEN** a journal is corrupt or has an unknown phase
- **THEN** recovery keeps the site and all data unchanged, exposes the condition through doctor/logs, and does not report the import as complete
