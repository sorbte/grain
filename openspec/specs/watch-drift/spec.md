# watch-drift Specification

## Purpose

Defines the observable contract for local file watching and drift handling: recursive monitoring, external-change evidence/restoration, unregistered/missing/corrupt files, and index health/reconciliation on Windows and Linux.

## Requirements

### Requirement: Recursive watching and reconciliation
The daemon SHALL watch `notes/` recursively on Windows and Linux, including new directories, with event debouncing and documented ignore rules (`.git/`, `.grain/`, temporary/editor files, non-Markdown, symlinks). It MUST NOT rely on watch events as the only source of truth: startup and periodic reconciliation scans SHALL detect events missed by the platform. If the platform watch limit is exceeded, the daemon MUST degrade to periodic polling/reconciliation and MUST NOT silently drop events.

#### Scenario: Recursive create
- **WHEN** a Markdown file is created in a newly created subdirectory under `notes/`
- **THEN** the daemon observes the event (or the next reconciliation detects it) and reconciles it against the authority

#### Scenario: Watch limit
- **WHEN** the OS reports an inotify/watch limit error
- **THEN** the daemon switches to the documented polling fallback, records the degradation, and keeps reconciling periodically

### Requirement: Drift classification
Detected changes SHALL be classified by authority record and hash: unchanged, external modification, missing, unregistered or corrupt. Differing registered files SHALL be evidenced then restored; missing SHALL be restored; unregistered SHALL remain unindexed; corrupt objects SHALL prevent restore and degrade health.
#### Scenario: External modification is restored
- **WHEN** a registered note file's bytes differ from the authoritative hash
- **THEN** the daemon copies the external version to drift evidence, restores the authoritative bytes atomically, and logs the event

#### Scenario: External file is not adopted
- **WHEN** an unregistered Markdown file appears under `notes/`
- **THEN** it is not silently added to the knowledge base or indexed; it is reported as unindexed and requires an explicit `index rebuild --accept-external`

### Requirement: Drift evidence retention
Drift evidence SHALL be stored under `.grain/drift/<ts>/` preserving relative paths, MUST NOT enter the index/git/backup/share packages, and SHALL be listable/restorable/purgeable under the documented retention policy.
#### Scenario: Evidence view
- **WHEN** an operator lists drift evidence
- **THEN** timestamp, affected paths and sizes are visible, and restore can write a chosen evidence version back

#### Scenario: Retention
- **WHEN** evidence exceeds the configured age or size policy
- **THEN** only eligible evidence is removed; an incomplete evidence scan MUST NOT delete evidence

### Requirement: Restore atomicity and conflict handling
Drift restoration MUST write through a temporary file, flush, and atomically replace the target, with bounded retries when Windows reports a sharing violation. If restoration cannot complete, the daemon MUST retain the recovery intent, report a degraded/actionable state, and retry on a later recovery run; it MUST NOT report success and MUST NOT silently lose the authoritative bytes.

#### Scenario: Target held open on Windows
- **WHEN** the target file is held open without delete sharing and the atomic replace fails
- **THEN** the daemon retries within the documented bound, retains the intent on failure, and reports an actionable error

#### Scenario: Restore conflict
- **WHEN** an operator explicitly restores drift evidence to a path that now exists
- **THEN** the operation returns `E_CONFLICT` and does not overwrite the current file

### Requirement: Index reconciliation and health
After startup reconciliation and drift handling, the daemon SHALL publish `indexReady`, `indexStale`, pending/unindexed counts and drift counts in the health/status surface. Writes during reconciliation SHALL be serialized by the single-writer maintenance gate and MUST NOT be treated as external changes. A stuck reconciliation MUST leave the daemon in a degraded state with writes rejected as `E_BUSY` rather than claiming readiness.

#### Scenario: Unindexed file visibility
- **WHEN** an unregistered file remains after reconciliation
- **THEN** health/status reports it as unindexed and search/list marks the index state as stale where relevant

#### Scenario: Reconciliation stuck
- **WHEN** startup reconciliation cannot complete
- **THEN** `/health` reports degraded/not ready, writes return `E_BUSY`, and doctor gives a repair command

### Requirement: Watcher pauses drift classification during a sync window
While a persisted `syncWindow` exists in `sync-state.json`, the watcher MUST NOT classify events under the window's paths (or anywhere in `notes/`/`secrets/` while the window covers the whole work tree) as external drift, MUST NOT create drift evidence, and MUST NOT restore previous bytes. Events observed during the window SHALL be dropped or quarantined and, after the window is cleared, the watcher SHALL reconcile the affected paths against the authority so that a pulled, deleted or renamed file converges without a false drift record.

#### Scenario: Pull rewriting a note creates no drift evidence
- **WHEN** a pull rewrites `notes/grain/a.md` during a persisted window
- **THEN** no drift entry is written for that path, and after the window clears the authority/index match the pulled bytes

#### Scenario: Pull deleting a note creates no drift record
- **WHEN** a pull deletes `notes/grain/b.md` during a persisted window
- **THEN** no drift entry is written and the authority/Tantivy/`notes_scan` rows are removed by the sync-window convergence, not by a drift restore

#### Scenario: Watcher behaves normally after the window clears
- **WHEN** an external editor modifies a note after the sync window has been cleared
- **THEN** the change is detected as drift and the documented evidence/restore flow runs as before
