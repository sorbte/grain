# Spec Delta

## ADDED Requirements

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
