# Spec Delta

## ADDED Requirements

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
