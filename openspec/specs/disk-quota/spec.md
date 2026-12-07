# disk-quota Specification

## Purpose

Defines how Grain reports storage quota usage and over-limit conditions, and how it refuses content writes when free disk space falls below the configured minimum, so operators can see and act on storage risk before writes fail.

## Requirements

### Requirement: Disk usage reports quota limits
`disk usage` SHALL keep its existing fields unchanged and add a `quota` object: `trash{usedBytes,maxBytes,keepDays,over}`, `drift{usedBytes,maxBytes,keepDays,over}`, `storage{freeBytes,minFreeBytes,below,objectGcDays}` and `backup{maxBytes,partMaxBytes,maxParts}`. The IPC `disk.usage` result and the CLI `disk usage --json` output SHALL be the same object. All values SHALL come from the effective settings (appendix A), and the command SHALL remain read-only, not create the `notes/`/`secrets/` skeleton, and exit 0 even when an over-limit condition exists.

#### Scenario: Quota fields are reported
- **WHEN** `grain disk usage --json` runs against a data directory with default settings
- **THEN** the JSON contains the existing byte counts plus `quota.trash`/`quota.drift`/`quota.storage`/`quota.backup` with the documented fields and the command exits 0

#### Scenario: IPC and CLI agree
- **WHEN** the same data directory is queried through IPC `disk.usage` and `grain disk usage --json`
- **THEN** the two objects are identical (field names, values and nullability)

#### Scenario: Read-only command creates nothing
- **WHEN** `disk usage` runs against an empty data directory
- **THEN** no `notes/`/`secrets/` skeleton is created, no settings file is created or modified, and the command exits 0

### Requirement: Over-limit classification
The `over` flags SHALL be true only when the category has a positive capacity limit and the measured usage exceeds it: `trash.maxBytes` > 0 and `trash.usedBytes` > `trash.maxBytes`, `drift.maxBytes` > 0 and `drift.usedBytes` > `drift.maxBytes`; `storage.below` SHALL be true only when `minFreeBytes` > 0 and `freeBytes` < `minFreeBytes`. A zero limit SHALL mean "not enforced by capacity" and MUST NOT be reported as over-limit. `backup` SHALL be displayed for information only and SHALL NOT produce an over-limit flag.

#### Scenario: Zero limits are not over-limit
- **WHEN** `trash.maxBytes=0`, `drift.maxBytes=0` and `storage.minFreeBytes=0`
- **THEN** `quota.trash.over`, `quota.drift.over` and `quota.storage.below` are all false regardless of usage

#### Scenario: Trash exceeds its limit
- **WHEN** the trash usage is greater than a positive `trash.maxBytes`
- **THEN** `quota.trash.over` is true and the human output marks the trash line as over limit with an actionable suggestion

#### Scenario: Free space below the threshold
- **WHEN** the volume free space is below a positive `storage.minFreeBytes`
- **THEN** `quota.storage.below` is true and the human output reports the low free space

### Requirement: Human-readable over-limit reporting
Human-readable `disk usage` output SHALL show the effective limits next to the measured values and SHALL explicitly mark over-limit categories (for example `over limit`) with the documented remediation command (`grain trash purge`, `grain drift purge`, or freeing disk space). The command SHALL NOT print numbers that contradict the JSON object.

#### Scenario: Over-limit line is marked
- **WHEN** the trash exceeds `trash.maxBytes` and `grain disk usage` runs without `--json`
- **THEN** the trash line shows used/max bytes and the over-limit marker with `grain trash purge` guidance

#### Scenario: Healthy output stays concise
- **WHEN** no category is over limit
- **THEN** the human output shows usage and limits without over-limit markers or remediation commands

### Requirement: Doctor reports storage risks
`doctor check` SHALL report stable findings without modifying data: `trash_over_limit` (existing), `drift_over_limit` when `drift.maxBytes` > 0 and usage exceeds it, and `free_space_low` when `minFreeBytes` > 0 and free space is below it. Each finding SHALL include the measured value and limit and SHALL make the command exit 3. `doctor --fix-acl` SHALL NOT alter these read-only findings.

#### Scenario: Drift over limit is reported
- **WHEN** drift evidence bytes exceed a positive `drift.maxBytes`
- **THEN** `doctor check` reports `drift_over_limit` with the measured bytes and limit and exits 3

#### Scenario: Low free space is reported
- **WHEN** the volume free space is below a positive `storage.minFreeBytes`
- **THEN** `doctor check` reports `free_space_low` and exits 3 without changing files

#### Scenario: Healthy storage reports nothing
- **WHEN** all limits are satisfied or disabled (zero)
- **THEN** no storage-risk finding is reported and `doctor check` exits 0 when nothing else is wrong

### Requirement: Write pre-check for minimum free space
Before creating an intent or writing bytes for any content write (note store/update/rename, secret set, trash restore, drift restore and other content writes through the writer, excluding deletes, read-only commands, audit appends and maintenance sync/rebuild paths), the system SHALL check `available_space(data_dir) >= storage.minFreeBytes`. When `minFreeBytes` is 0 the check SHALL be skipped. When free space is below the threshold the write SHALL fail with `E_IO` and `context.reason: disk_full`, MUST write no file, object, authority row or intent, and MUST NOT report success; the check SHALL run under the write lock so concurrent writes cannot bypass it. Reads and read-only commands SHALL remain available and unaffected. The same entry point SHALL be reused by the backup import merge/replace writes; that wiring and its verification are specified by the `backup-restore` capability.

#### Scenario: Low space rejects the write with zero residue
- **WHEN** `storage.minFreeBytes` is set high enough that the temporary volume is below it and a note/secret write is attempted
- **THEN** the write returns `E_IO` with `context.reason: disk_full`, no file/object/authority row/intent is created, and a subsequent read still works

#### Scenario: Zero disables the check
- **WHEN** `storage.minFreeBytes=0`
- **THEN** writes proceed without a free-space pre-check and are bounded only by the OS/IO errors

#### Scenario: Concurrent writes cannot bypass the check
- **WHEN** two writes are submitted while free space is below the threshold
- **THEN** both are rejected with `E_IO disk_full` and neither leaves a partial intent or file
