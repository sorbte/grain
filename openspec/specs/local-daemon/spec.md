# local-daemon Specification

## Purpose

Defines the observable contract for the local daemon runtime: data directory/configuration, single-instance enforcement, startup/exit readiness, local IPC/HTTP surfaces, authentication, and maintenance/write coordination on Windows and Linux.

## Requirements

### Requirement: Data directory and configuration
The daemon SHALL resolve the data directory from `--data-dir`, `GRAIN_HOME` or the documented default; on first run it MUST create only `.grain/` with restricted permissions and MUST NOT create the `notes/`/`secrets/` skeleton. Sensitive paths SHALL be restricted to the current user or startup SHALL fail with an actionable `E_IO`.
#### Scenario: First start
- **WHEN** the daemon starts against an empty data directory
- **THEN** it creates `.grain/` with restricted permissions, does not create note/secret directories, and starts with defaults

#### Scenario: Permission cannot be enforced
- **WHEN** the daemon cannot enforce the required data-directory permissions
- **THEN** startup fails with `E_IO` and an actionable message; it does not run with widened permissions

### Requirement: Single instance
The daemon MUST enforce one live instance per data directory using an OS-level exclusive lock on `daemon.lock`, with Windows and Linux implementations that auto-release on crash and work across sessions. On contention it SHALL return `E_LOCKED` with the running process id (readable without acquiring the lock) and MUST NOT start a second writer. A stale lock/socket residue MUST be detected and cleaned safely. A named mutex/port MAY be used only as a fast hint, never as the authoritative lock.

#### Scenario: Concurrent start
- **WHEN** two daemon processes start against the same data directory, including across Windows sessions
- **THEN** exactly one acquires the lock and the other returns `E_LOCKED` with the holder's pid

#### Scenario: Crash residue
- **WHEN** a previous process crashed and left a lock/socket file
- **THEN** the next start detects and cleans the residue without stealing a live instance

### Requirement: Startup and shutdown readiness
Startup SHALL follow the documented order and MUST report `ready` separately from `indexReady`; shutdown SHALL stop new work, drain the writer queue, close stores and release the lock. `daemon start/ensure` SHALL wait up to `daemon.startTimeoutSeconds` and report an actionable timeout.
#### Scenario: Normal start
- **WHEN** the daemon starts with an existing usable index
- **THEN** `/health.ready` becomes true within the normal startup budget and `indexReady` becomes true after reconciliation

#### Scenario: Start with long recovery
- **WHEN** startup must rebuild a 50k index or complete recovery
- **THEN** `daemon start` waits up to `daemon.startTimeoutSeconds` (default 120 s) and reports success or an actionable timeout

#### Scenario: Shutdown with queued writes
- **WHEN** a stop request arrives while writes are queued
- **THEN** in-flight writes drain within the bound, the daemon exits cleanly, and any timeout is recorded for recovery

### Requirement: Local IPC and HTTP surfaces
Surfaces SHALL bind only to loopback/local IPC: `/health` unauthenticated, `/mcp` bearer-protected with a rotateable permission-restricted token. IPC SHALL be line-delimited JSON-RPC with documented limits; unknown methods SHALL return `E_UNSUPPORTED` and malformed input `E_INVALID` without crashing.
#### Scenario: Loopback-only
- **WHEN** the daemon starts normally
- **THEN** it binds only to loopback/local IPC and does not accept remote network connections

#### Scenario: Missing bearer
- **WHEN** an HTTP `/mcp` request has no or a wrong bearer token
- **THEN** it is rejected with `E_AUTH`/401; `/health` remains accessible

### Requirement: Write lock, maintenance gate and health
Writes SHALL serialize through a single writer; long maintenance SHALL block business writes with `E_BUSY` while allowing documented reads. `/health` and `daemon.json` SHALL expose state, `ready`, `indexReady`, protocol version and pid/host/port, and degraded operation MUST NOT report success.
#### Scenario: Write during rebuild
- **WHEN** an index rebuild holds the maintenance gate
- **THEN** business writes return `E_BUSY`, reads keep working from the current state, and health reports the maintenance state

#### Scenario: Degraded health
- **WHEN** recovery or index repair fails
- **THEN** health is `degraded`, writes return `E_BUSY`, and status/doctor names the repair action

### Requirement: Startup reconciliation watchdog
If startup recovery/reconciliation cannot complete within `daemon.startTimeoutSeconds`, the daemon SHALL transition to `degraded` with `ready=false` and `indexReady=false`, reject business writes with `E_BUSY` while serving documented reads from the previous state, and expose an actionable repair command through health/status/doctor. It MUST NOT remain `ready` indefinitely while reconciliation is stuck.

#### Scenario: Stuck startup reconciliation
- **WHEN** startup reconciliation does not finish within `daemon.startTimeoutSeconds`
- **THEN** `/health` reports `state=degraded` with `ready=false`/`indexReady=false`, business writes return `E_BUSY`, and `doctor` names the repair action
- **AND** no second writer is started and already-running reads keep serving the previous state

#### Scenario: Reconciliation completes within budget
- **WHEN** startup reconciliation completes before the timeout
- **THEN** the daemon remains ready with `indexReady=true` and writes are accepted normally

### Requirement: Windows local IPC transport
On Windows, local IPC SHALL use loopback TCP authenticated with the permission-restricted token from `.grain/token`; AF_UNIX is not part of the P0 Windows contract. On Linux, local IPC SHALL use a `0600` AF_UNIX socket with same-uid peer identity. The active transport SHALL be recorded in `daemon.json.ipcMode`, and unauthenticated or unknown IPC requests SHALL fail with `E_AUTH`/`E_UNSUPPORTED` without executing business work.

#### Scenario: Windows IPC
- **WHEN** a Windows daemon starts normally
- **THEN** `daemon.json.ipcMode=http` is recorded and CLI read/write/management calls work over loopback TCP with the token
- **AND** a connection without the correct token cannot execute any IPC method and receives `E_AUTH`

#### Scenario: Linux IPC
- **WHEN** a Linux daemon starts normally
- **THEN** `.grain/ipc.sock` has `0600` permissions, requests from a different uid are rejected, and CLI calls work over the socket

### Requirement: Startup budget measurement
The 50k warm-start budget SHALL be measured inside the daemon process from the start of daemon initialization to `/health.ready`, identically on Windows and Linux. The expected threshold is §9.1's 300 ms until calibration records an actual threshold; parent-process/CLI startup time MAY be recorded as auxiliary and MUST NOT be compared with the internal budget.

#### Scenario: Internal startup measurement
- **WHEN** a 50k warm-start measurement is produced on either platform
- **THEN** the evidence reports the daemon-internal `start`→`/health.ready` duration, platform, binary identity and sampling method, and the §9.1 comparison uses that duration

#### Scenario: CLI-observed time is auxiliary
- **WHEN** `daemon start` is timed from the CLI parent process
- **THEN** the result is recorded as auxiliary and is not used to claim the internal startup budget passed or failed

### Requirement: Vault metadata opened read-only at startup
Daemon startup SHALL open vault metadata read-only after opening the index and MUST NOT interactively unlock, create `secrets/`/`secrets/.vault/`, or restore a keyring session eagerly. A missing vault SHALL be a normal `exists=false` state that does not block readiness; corrupt or unsupported metadata MUST NOT be overwritten and MUST surface `E_IO`/`E_UNSUPPORTED` on vault operations and through doctor.

#### Scenario: Startup without a vault
- **WHEN** the daemon starts against a data directory without `secrets/.vault/meta.json`
- **THEN** startup succeeds without creating `secrets/` or `secrets/.vault/`, `/health.ready` semantics are unchanged, and `vault status` reports `exists=false`

#### Scenario: Corrupt vault metadata is not overwritten
- **WHEN** the daemon starts with a corrupt `meta.json` or a wrap with `v>1`
- **THEN** startup does not overwrite the files, notes/index operations are unaffected, and vault operations plus `doctor` report the actionable `E_IO`/`E_UNSUPPORTED` condition

#### Scenario: Startup does not create a vault skeleton
- **WHEN** the daemon starts with an existing empty data directory
- **THEN** it creates only the documented `.grain/` runtime paths and never `notes/`, `secrets/` or `secrets/.vault/`

### Requirement: Lock pending and lazy session restore
When `vault-state.json` reports `lockPending=true` (or the pending state is missing or unreadable) daemon startup MUST skip any keyring restore. Keyring sessions MAY be restored only lazily on first secrets access and never eagerly at startup. On shutdown the daemon SHALL clear the in-memory DEK without deleting the keyring entry.

#### Scenario: Startup with lockPending
- **WHEN** the daemon starts while `vault-state.json` says `lockPending=true` and the keyring holds a valid cache entry
- **THEN** the daemon reports the vault locked, performs no keyring restore, and an explicit `vault unlock` is required and clears the pending state

#### Scenario: Session is restored lazily, not at startup
- **WHEN** the daemon starts with a valid non-expired keyring cache entry and `lockPending=false`
- **THEN** startup creates no session and the session restore happens only on the first secrets access path

#### Scenario: Shutdown clears memory and preserves the keyring cache
- **WHEN** the daemon shuts down with an active session
- **THEN** the in-memory DEK is cleared, the keyring entry is not deleted by shutdown, and a later explicit unlock or lazy restore follows the documented rules

### Requirement: Audit repair before readiness

Before publishing `ready`, startup SHALL open the secret audit log and repair an incomplete trailing line (truncate only the partial tail, fsync, record an `audit.repair` event); complete lines MUST NOT be dropped and the repair MUST be idempotent. When repair would be unsafe, startup MUST NOT truncate or delete data, MUST keep audit fail-closed, and MUST let `doctor` report the actionable repair instead of claiming health.

#### Scenario: Audit repair happens before ready

- **WHEN** startup finds an incomplete trailing audit line
- **THEN** it truncates only the partial tail, records an `audit.repair` event, and only then publishes `ready` with the chain intact

#### Scenario: Unsafe audit repair is not silently accepted

- **WHEN** startup discovers audit damage that cannot be safely repaired
- **THEN** it does not truncate or delete data, keeps audit fail-closed so plaintext reads fail, and `doctor` reports an actionable repair instead of claiming the audit log is healthy

### Requirement: Sync scheduler runs inside the daemon
The daemon SHALL own the only sync scheduler for the data directory. When the backend is `git`, startup SHALL attempt `sync.pullOnStart` asynchronously without delaying `/health.ready`; the quiet-commit and interval tasks SHALL run under the single-writer/serialized model so that at most one git operation executes at a time. Shutdown SHALL stop scheduling new sync work, wait for an in-flight operation within the documented budget, and MUST NOT leave the window in a state that requires manual repair for a clean stop.

#### Scenario: Scheduled sync does not block readiness
- **WHEN** the daemon starts with a configured git backend and a slow remote
- **THEN** `ready` and `indexReady` are published without waiting for the pull, and the pull result appears in `daemon.json`/logs/`sync status`

#### Scenario: One operation at a time
- **WHEN** a quiet commit is pending and the interval task fires
- **THEN** the tasks serialize, only one git subprocess runs at a time, and the second task observes the first instead of starting a concurrent pull

#### Scenario: Clean shutdown leaves no window
- **WHEN** the daemon is stopped while no pull is in flight
- **THEN** no `syncWindow` remains in `sync-state.json`, and the next start needs no manual repair

### Requirement: Writes are frozen while the sync window is stuck
When a persisted `syncWindow` cannot be converged for any reason (git unavailable, path-list bound exceeded, I/O or integrity failure), the daemon SHALL report degraded sync state, reject business writes (notes, index rebuild, import, share merge and other documented write commands) with `E_BUSY` until it is resolved, and continue serving documented reads from the current authority/old index generation. `sync status` SHALL expose `pending.stuck=true` with the window's `pathCount` and bounded path sample, and `sync doctor` SHALL report `sync.window_stuck` whenever a persisted window remains unconverged. It MUST NOT silently accept writes while the window is unresolved.

#### Scenario: Stuck window rejects writes
- **WHEN** the daemon runs with an unresolved `syncWindow` after a crash
- **THEN** `kb_store` and other business writes return `E_BUSY`, reads still work, and `doctor`/`sync status` explain the required repair

#### Scenario: Non-git convergence failure also freezes writes
- **WHEN** a pull's affected-set computation or per-path convergence fails with a path-list bound or I/O error while git itself is readable
- **THEN** the window is marked stuck, business writes return `E_BUSY`, and `sync doctor` reports `sync.window_stuck` instead of claiming health

#### Scenario: Reads stay available
- **WHEN** writes are frozen because of a stuck window
- **THEN** `notes get`/`kb_search`/`kb_list` continue to serve the current state and do not claim the system is healthy

### Requirement: Backup export snapshot coordination
`backup.export` SHALL take its file-list snapshot under the write lock only for the time needed to snapshot, then release the lock before streaming, so business writes are blocked for milliseconds rather than for the whole export. During streaming the daemon SHALL serve reads and writes normally, and MUST keep snapshot-referenced objects and `secrets/.vault/**` files from being deleted by cleanup or future object GC through an explicit pin released on completion or failure. The daemon SHALL return `E_BUSY` only when the snapshot itself cannot be taken because a maintenance operation holds the writer.

#### Scenario: Long export does not block writes
- **WHEN** an export of a large data directory streams for a long time
- **THEN** a concurrent `kb_store` succeeds after the snapshot phase instead of waiting for the whole export

#### Scenario: Export failure releases the pin
- **WHEN** an export fails midway (corrupt object, disk full or cancellation)
- **THEN** the snapshot pin is released, the temporary output is removed, and later cleanup is not permanently blocked

#### Scenario: Snapshot denied during maintenance
- **WHEN** the writer is held by an index rebuild or restore maintenance operation
- **THEN** `backup.export` returns `E_BUSY` without writing an output file

### Requirement: Import holds the maintenance gate and write lock
The daemon SHALL run backup imports under the write lock and maintenance gate. Replace SHALL hold them for the whole move/write/rebuild; merge SHALL hold them for its write phase and MUST NOT block documented reads. During the blocked window, business writes (`notes.*`, `index.*`, `doctor.check`, `share.*`, `kb_*` and other documented write commands) SHALL return `E_BUSY` and MUST NOT be queued as if they succeeded; path reads MAY return `E_BUSY` only while replace is moving directories. `backup.*` SHALL remain usable. The watcher SHALL be paused while the gate is held so import writes are not mistaken for external drift.

#### Scenario: Replace blocks business writes
- **WHEN** a `kb_store` arrives during a replace import
- **THEN** it returns `E_BUSY` and does not appear as a successful write after the import

#### Scenario: Merge keeps reads available
- **WHEN** a merge imports thousands of notes
- **THEN** `kb_search`/`kb_list` keep serving from the current index generation and the watcher creates no drift records for imported files

#### Scenario: Gate is released after failure
- **WHEN** an import fails and rolls back or leaves a recoverable site
- **THEN** the maintenance gate and write lock are released and subsequent writes follow the normal path

### Requirement: Offline import takes the data-directory lock
In `--offline` mode the CLI SHALL acquire the same exclusive data-directory lock the daemon uses and SHALL hold it for the whole import. If the lock is held (daemon running or another importer), the command SHALL return `E_LOCKED` with the running pid when available and MUST NOT write. On success or handled failure it SHALL release the lock so the next daemon start needs no manual cleanup.

#### Scenario: Offline requires a free lock
- **WHEN** `backup import --offline` runs while a daemon is running
- **THEN** it returns `E_LOCKED` with the pid, writes nothing, and leaves the daemon state untouched

#### Scenario: Daemon starts after offline import
- **WHEN** an offline import succeeds and the lock is released
- **THEN** `daemon start` succeeds without a stale lock error and does not re-run the completed import
