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
