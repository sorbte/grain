# backup-restore Specification

## Purpose

Defines backup import and disaster recovery for Grain: strict package reading and validation, restore sites with journal-based crash convergence, merge and replace modes with rollback, vault adoption, two-phase curation, offline single-writer recovery, write coordination and the observable error surface.

## Requirements

### Requirement: Package reading and strict validation
`backup import` SHALL read a single package through `manifest.json` and a split package through `backup.json`, verify every `parts[]` name/bytes/sha256 before extraction, extract into `.grain/backup-restore/<restoreId>/`, and then validate the top-level `files[]` against the extracted set. Validation SHALL enforce: `kind`/`v` (v>1 → `E_UNSUPPORTED`), sorted `files[]`, matching `counts`, path whitelist (only `notes/**` and `secrets/**`, including `secrets/.vault/**`), strict set equality between manifest and extracted content, non-overlapping parts, per-file sha256/bytes, zip-slip/symlink/absolute-path rejection, NFC+casefold duplicate rejection, and the document limits (single file ≤64 MiB, part ≤`backup.partMaxBytes`, total ≤`backup.maxBytes`, files ≤20000, parts ≤`backup.maxParts`, manifest ≤8 MiB). `authority.json` SHALL be validated as v1 with records whose `path`/`domain`/`sha256`/`size` agree with `files[]`; an inconsistent record SHALL fail with `E_INVALID` and MUST NOT be trusted to rebuild the authority. `restoreId` SHALL be derived from the manifest `backupId`. Any validation failure SHALL leave the user's `notes/`, `secrets/`, authority and index unchanged (zero change) and SHALL clean temporary extraction.

#### Scenario: Single package imports
- **WHEN** a valid single-package backup is imported
- **THEN** a restore site is created, the content set matches `manifest.json` exactly, and the operation proceeds in the selected mode

#### Scenario: Split package with a bad part
- **WHEN** one part's sha256 or byte count does not match `backup.json`
- **THEN** the command returns `E_IO`, the user's data is unchanged, and no partial import remains in `notes/`/`secrets/`

#### Scenario: Path escape is rejected
- **WHEN** an entry name contains `..`, an absolute path, a backslash escape, a symbolic link or a case/NFC duplicate
- **THEN** the import fails with `E_INVALID`, writes nothing into `notes/`/`secrets/`, and reports the offending entry

#### Scenario: Unsupported package version
- **WHEN** a manifest or `backup.json` declares `v>1`
- **THEN** the command returns `E_UNSUPPORTED` and does not modify data

### Requirement: Restore journal and crash convergence
Every replace import SHALL create a `journal.json` (`{v,restoreId,mode,phase,counts,createdAt,updatedAt}`) in the restore site and advance phases in the documented order: `staging → validated → moving-aside → applying → rebuilding-index → completed` (failure → `rolling-back → rolled-back`). Journal writes SHALL be atomic and fsynced, and phases SHALL be updated only after the corresponding filesystem step is durable. On startup recovery SHALL scan restore sites: `staging`/`validated`/`completed`/`rolled-back` → clean residual state; `moving-aside`/`applying`/`rolling-back` → roll back (move old data back, delete new data); `rebuilding-index` → roll forward (rebuild index and complete); unknown/corrupt phase → change no data, keep the site, and report it. A `curation-pending.json` site SHALL be treated as a valid pending scene and skipped by cleanup. Convergence SHALL be idempotent.

#### Scenario: Crash while moving old data aside
- **WHEN** the daemon is killed after some `notes/`/`secrets/` entries moved into `backup-<ts>/`
- **THEN** the next recovery moves the old data back, removes any new data written by the incomplete import, marks the journal rolled back, and never reports the import as completed

#### Scenario: Crash during index rebuild after replace
- **WHEN** replace has written the new data and the crash happens while rebuilding the index
- **THEN** recovery rolls forward: it rebuilds the index from the restored files and completes the import exactly once

#### Scenario: Unknown journal phase
- **WHEN** the journal is corrupt or has an unknown phase
- **THEN** recovery changes no note/secret/authority/index data, keeps the restore site, and `doctor` reports the actionable condition

### Requirement: Merge mode and conflict policy
In merge mode (default) the import SHALL compare each package path with the target before writing. Same path and same sha256 SHALL be skipped. A different existing target without `--on-conflict` SHALL return `E_CONFLICT` with the conflicting paths and perform zero writes (conflict pre-check covers the whole package before the first write). With `--on-conflict ours` the target SHALL be kept; `theirs` SHALL overwrite the target and register the previous bytes in the trash (`overwrite`); `keep-both` SHALL write the imported note under a new path using the documented `-2…-999` suffix rule (exhausted → `E_CONFLICT`). Imported new notes SHALL carry `provenance:{source:"backup",imported_at,original_path}` in frontmatter after the fixed fields. Secrets SHALL be imported as ciphertext objects without requiring unlock, and MUST NOT be decrypted or logged.

#### Scenario: Conflict without a policy writes nothing
- **WHEN** the package contains a note whose path exists with different bytes and `--on-conflict` is omitted
- **THEN** the command returns `E_CONFLICT` listing the paths and no note, secret, authority row or index entry changes

#### Scenario: Overwrite keeps the old version in trash
- **WHEN** `--on-conflict theirs` overwrites an existing note
- **THEN** the imported bytes are authoritative, the previous bytes are restorable from the trash, and the note's index entry matches the new content

#### Scenario: keep-both produces a new path
- **WHEN** `--on-conflict keep-both` meets an existing different note
- **THEN** the imported note is written under the documented suffixed path, the existing note is unchanged, and both are searchable

### Requirement: Replace mode and rollback
`--mode replace` SHALL require `--yes` and SHALL move the existing `notes/` and `secrets/` directories into `.grain/backup-<ts>/` (with `marker.json` `{v,restoreId,completedAt,counts,sourceZip}`), write the package content, rebuild the authority from the files (`written_by=import`) and fully rebuild the index. The old directories SHALL NEVER be deleted automatically. On any failure the import SHALL roll back to the exact pre-import data using the journal, or leave a documented recoverable site when rollback itself is impossible; it MUST NOT claim success. A `backup-<ts>` name collision SHALL be resolved without overwriting an existing backup directory.

#### Scenario: Replace restores a backup
- **WHEN** a valid package is imported with `--mode replace --yes` into a data directory with different notes
- **THEN** `notes/`/`secrets/` match the package, authority rows are rebuilt with `written_by=import`, the index matches, and the old data is preserved under `backup-<ts>/`

#### Scenario: Replace requires explicit confirmation
- **WHEN** `--mode replace` runs without `--yes`
- **THEN** the command exits 2 with `E_INVALID`, prints the required confirmation, and changes no data

#### Scenario: Replace failure rolls back
- **WHEN** writing the new data or rebuilding the index fails after the old directories were moved aside
- **THEN** the old `notes/`/`secrets/` are moved back, new data is removed, and the pre-import state is restorable without manual file surgery

### Requirement: Vault adoption rules
When the target has no vault, the import SHALL validate the package's `secrets/.vault/**` (versions, KDF parameter limits, required fields) and adopt it, invalidating any in-memory session. When the target vault exists with the same `vaultId`, the package's vault files SHALL be skipped and the target vault kept. When the `vaultId` differs, merge SHALL return `E_CONFLICT` with zero writes, while replace with `--yes` MAY adopt the package vault wholesale. Adopted vault files SHALL NOT be decrypted during import and MUST NOT be logged.

#### Scenario: Import into an empty data directory adopts the vault
- **WHEN** a package containing a vault is merged into a data directory without a vault
- **THEN** the vault becomes usable with the package's password, `vault status` reports the package `vaultId`, and no session from before the import remains valid

#### Scenario: Same vault is kept
- **WHEN** the package and target share the same `vaultId`
- **THEN** the target vault files stay byte-identical, the package's vault files are not copied, and note imports still proceed

#### Scenario: Different vault in merge
- **WHEN** a merge package has a different `vaultId` than the target
- **THEN** the command returns `E_CONFLICT`, no note/secret is written, and the target vault is unchanged

### Requirement: Two-phase curation
`--curate` SHALL perform only validation and site creation in the first phase, writing `curation-pending.json` and returning `restoreId` plus `curationPath`; it MUST NOT modify `notes/`, `secrets/`, authority or index and MUST NOT hold the write lock between phases. `--resume <restoreId>` SHALL load the site, verify the curation binding (`v`, `restoreId`, `packageSha256`, `sourceSetSha256`, ordered items/secrets), and then apply it: unlisted files default to `add` (never overwrite; an occupied different path is skipped and counted), explicit `skip` is not imported, explicit `replace` overwrites with the previous bytes in trash. Missing site → `E_NOT_FOUND`; malformed curation → `E_INVALID`; binding mismatch → `E_CONFLICT`; all three SHALL write nothing. On success the pending scene and `curation-pending.json` SHALL be cleaned up; `--curate` output SHALL remain discoverable through `backup import`/`doctor` until resumed or cleaned.

#### Scenario: First phase changes no data
- **WHEN** `backup import --from <pkg> --curate` runs
- **THEN** a restore site with `curation-pending.json` is created, `restoreId`/`curationPath` are returned, and no note/secret/authority/index change occurs

#### Scenario: Resume applies the curation
- **WHEN** a valid `curation.json` bound to the site is written and `--resume <restoreId>` runs
- **THEN** only the listed `add`/`replace` items are imported, explicit `skip` items are absent, unlisted files are added without overwriting, and the pending scene is cleaned

#### Scenario: Binding mismatch writes nothing
- **WHEN** `curation.json` declares a different `packageSha256`/`sourceSetSha256` or `restoreId`
- **THEN** the command returns `E_CONFLICT`, imports nothing, and keeps the pending scene for correction

#### Scenario: Missing or malformed curation
- **WHEN** `--resume` points at a missing site or a `curation.json` that fails schema/ordering checks
- **THEN** it returns `E_NOT_FOUND` or `E_INVALID` respectively and writes nothing

### Requirement: Offline import and single-writer exclusivity
`--offline` SHALL run the import without a daemon, acquiring the data directory's exclusive single-writer lock (the same lock the daemon uses) for the whole operation. If a daemon is running, the command SHALL return `E_LOCKED` with the running pid and change nothing. Offline mode SHALL support merge, replace, index rebuild and `--curate`/`--resume`; validation, journal and rollback semantics SHALL be identical to the daemon path. On success or a handled failure the lock SHALL be released so the daemon can start normally afterwards.

#### Scenario: Offline merge without a daemon
- **WHEN** no daemon is running and `backup import --offline --from <pkg>` runs
- **THEN** the import completes, releases the lock, and a subsequent daemon start sees the restored state without a second recovery

#### Scenario: Daemon is running
- **WHEN** `--offline` is used while the daemon holds the lock
- **THEN** the command returns `E_LOCKED` with the pid, performs no write, and does not disturb the daemon

#### Scenario: Offline import with a corrupt authority database
- **WHEN** the authority database is unreadable or corrupt and the operator runs `--offline` with a valid package
- **THEN** the import quarantines the corrupt authority as described by the documented recovery procedure, rebuilds the authority from the package, reports that recovery, and leaves the corrupt database preserved as evidence

#### Scenario: Offline replace uses the same rollback rules
- **WHEN** an offline replace is interrupted and the next start runs recovery
- **THEN** the journal is converged with the same rollback/roll-forward rules as the daemon path

### Requirement: Write coordination and post-import consistency
While an import is writing, the daemon SHALL hold the write lock and maintenance gate. Replace SHALL hold them for the whole write/rebuild; merge SHALL hold them per file but not block documented reads (search/list use the current generation). Before the first write it SHALL run the `storage.minFreeBytes` pre-check through the same entry point as other content writes (`disk-quota` capability) and fail with `E_IO` (`context.reason: disk_full`) without modifying data when free space is below the threshold. Business writes (`notes.*`, `index.*`, `doctor.check`, `share.*`, `kb_*` and other documented write commands) SHALL return `E_BUSY` during the blocked window; path reads MAY return `E_BUSY` only during the replace move window. After a successful import, reads, search, list and `secret_get` (after unlock) SHALL reflect the imported bytes, authority and index consistent, and `doctor` SHALL NOT report an incomplete import as healthy.

#### Scenario: Merge does not block reads
- **WHEN** a large merge is writing files
- **THEN** `kb_search`/`kb_list`/`notes get` continue to answer from the current index/authority and do not observe half-written notes

#### Scenario: Writes are rejected during replace
- **WHEN** a business write arrives during the replace move window
- **THEN** it returns `E_BUSY` and is not executed after the import as if it had succeeded

#### Scenario: Post-import consistency
- **WHEN** a merge or replace completes
- **THEN** `notes list`/`notes search`/`notes get` and `vault list` (and `secret_get` after unlock) match the imported set, with no stale index entry for replaced or removed paths

#### Scenario: Import respects the free-space pre-check
- **WHEN** a merge or replace import runs on a volume below `storage.minFreeBytes`
- **THEN** it fails with `E_IO` (`context.reason: disk_full`) before modifying any data, following the import's zero-change rule
