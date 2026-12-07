# Spec Delta

## ADDED Requirements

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
