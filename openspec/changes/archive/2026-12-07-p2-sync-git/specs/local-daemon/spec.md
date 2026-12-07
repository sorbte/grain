# Spec Delta

## ADDED Requirements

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
