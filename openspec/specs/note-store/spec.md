# note-store Specification

## Purpose

Defines the observable contract for storing Markdown notes and their authoritative bytes: content/paths, atomic writes, reads, rename/update/delete, trash, and input limits on Windows and Linux.

## Requirements

### Requirement: Note representation and path rules
Notes SHALL be Markdown under `notes/<project>/<slug>.md` with required `title`/`project`/`keywords` and optional `type`/`tags`/`created`/`updated`/body. Missing required fields SHALL return `E_INVALID`.
#### Scenario: Create a note
- **WHEN** an AI client creates a note with title, project, keywords and body
- **THEN** the system returns the normalized relative path and the note is readable through `kb_get` with the original title/keywords/body

#### Scenario: Case or NFC path collision
- **WHEN** two notes would map to paths that differ only by case or NFC/NFD form in the same project
- **THEN** the second content write receives a deterministic suffix (`-2`…`-999`) on both Windows and Linux, or `E_CONFLICT` when exhausted

#### Scenario: Explicit rename target exists
- **WHEN** `kb_rename` targets an existing path
- **THEN** the system returns `E_CONFLICT` and does not overwrite or auto-suffix

### Requirement: Write atomicity and visibility
A successful content write MUST NOT return before the note bytes and authority record are durably committed, and no crash point may leave a partial file or half-updated authority state. Index failure SHALL NOT roll back the file or fail the write; it SHALL be reported as `indexStale`.
#### Scenario: Successful create or update
- **WHEN** `kb_store` or `kb_update` returns success
- **THEN** a subsequent `kb_get` for that path returns the new authoritative content

#### Scenario: Index update fails after file commit
- **WHEN** the file and authority record commit but the index update fails
- **THEN** the write still returns success and `indexStale` is observable; the file is not rolled back

#### Scenario: Crash before authority commit
- **WHEN** the process crashes after writing the file but before committing the authority record
- **THEN** startup recovery either completes the forward commit or removes the uncommitted residue; no partial content is returned as success

### Requirement: Read source and integrity
Reads of note content MUST use the authoritative stored bytes, not the current filesystem file. If the authoritative object is missing or its hash does not match, the read MUST return `E_IO` with `context.reason: object_integrity` and MUST NOT silently return externally modified file content. A missing note path MUST return `E_NOT_FOUND`.

#### Scenario: External file modification before watch restoration
- **WHEN** a note file is modified outside the daemon and `kb_get` is called before the drift restoration completes
- **THEN** the read returns the authoritative content (and the drift process is responsible for restoring/recording the external copy), not the external bytes

#### Scenario: Corrupt object
- **WHEN** the object hash does not match the authority record
- **THEN** the read returns `E_IO`/`object_integrity` and the index/health is marked degraded

### Requirement: Update, rename, delete and trash
`kb_update` SHALL modify allowed frontmatter fields and/or body, set `updated` to the current UTC date, and MUST leave the path unchanged. `kb_rename` SHALL rewrite `title`/`project`/`updated` and the path, producing new bytes and a new object; the old path MUST stop resolving and the old file MUST be removed. `kb_delete` SHALL move the entry to the trash rather than hard-delete it; a trashed entry MUST be restorable by id unless the target path is occupied (`E_CONFLICT`).

#### Scenario: Title-only update
- **WHEN** `kb_update` changes only the `title` field
- **THEN** the returned path is unchanged, `updated` is refreshed, and search results show the new title

#### Scenario: Rename a note
- **WHEN** `kb_rename` changes title/project
- **THEN** the new path resolves, the old path no longer resolves, the old file is gone, and the index/scan text references only the new path

#### Scenario: Delete and restore
- **WHEN** a note is deleted and later restored from trash before its target path is reused
- **THEN** the note content and authority record are restored; if the target path was reused, the restore returns `E_CONFLICT`

### Requirement: Input limits and normalization
The system MUST enforce: title ≤200 characters without control characters; body ≤8 MiB and must reject control characters other than `\n`, `\t` and `\r` (with `\r` normalized to `\n`); tags/keywords at most 32 items, each non-empty and ≤200 characters; project matching the documented whitelist. Violations MUST return `E_INVALID` with `context.field`. The system MUST NOT accept an 8 MiB body that cannot be transported by the declared MCP/IPC size limits.

#### Scenario: Oversized body
- **WHEN** a write supplies a body larger than 8 MiB
- **THEN** the write returns `E_INVALID` and no file, authority row, or index change is produced

#### Scenario: Forbidden control character
- **WHEN** a body contains a control character outside `\n`/`\t`/`\r`
- **THEN** the write returns `E_INVALID` and the existing note is unchanged

### Requirement: Linux directory fsync failure is observable
On Linux, after a rename publishes authoritative bytes, the system SHALL fsync the parent directory; if that fsync fails the operation SHALL return `E_IO` with a stable `context.reason` documented in `docs/architecture.md` §5.11 and MUST NOT report success. On Windows, where no documented directory fsync API exists, the best-effort behavior and the power-loss window SHALL be documented and never reported as durable.

#### Scenario: Linux parent-directory fsync fails
- **WHEN** the parent-directory fsync fails after the atomic rename (fault injected in a test)
- **THEN** the write returns `E_IO` with the documented reason, does not report success, and recovery converges the file/authority state without exposing a half-written note

#### Scenario: Windows power-loss window is not overstated
- **WHEN** a content write succeeds on Windows
- **THEN** the system does not claim directory-fsync durability, and health/doctor/documentation reference the documented Windows power-loss window

### Requirement: Large-body write resource budget
The system SHALL bound and measure the peak memory used while accepting a legal maximum-size body (8 MiB) on both platforms. The measured peak RSS and post-write settled RSS SHALL be recorded against the §9.1 large-body budget, and an over-budget result MUST be reported as not passing with the measured value and calibration note rather than silently accepted. The 8 MiB size limit, control-character rules, error codes and transport limits are unchanged.

#### Scenario: Legal 8 MiB body is accepted with bounded peak memory
- **WHEN** `kb_store` accepts a legal 8 MiB body whose token density is representative of the documented worst case
- **THEN** the write succeeds, the measured write-path peak RSS is recorded, and the result is compared with the §9.1 large-body budget

#### Scenario: Large-body budget exceeded
- **WHEN** the measured peak RSS for the legal 8 MiB body exceeds the expected or actual large-body budget
- **THEN** the result is reported as not passing with raw samples, and either a tested optimization or an explicit calibration review is recorded; the 8 MiB contract is not reduced

#### Scenario: Idle steady-state budget is not conflated with write peak
- **WHEN** large-body write memory is reported
- **THEN** the report distinguishes write-path peak/settled values from the §9.1 idle steady-state RSS budget and does not substitute one for the other

### Requirement: Actual large-body budget is REP-bound and review-gated

When the provisional large-body budget is still exceeded after tested optimizations, the system SHALL require an explicit calibration review before recording an actual threshold. The review MUST bind the threshold to a declared Reference Environment Profile (REP) and be reflected in the architecture and acceptance report; the 8 MiB limit, control-character rules, error codes and transport limits MUST remain unchanged.

#### Scenario: Calibration review closes an over-budget result

- **WHEN** two independent, behavior-preserving optimizations have been measured and the legal 8 MiB worst-token write still exceeds the provisional peak/settled budget
- **THEN** an explicit calibration review records the raw samples, the optimization evidence, the root-cause/profile evidence and the REP, demonstrates no regression in the other §9.1 metrics, and either records an actual threshold or leaves the result as not passing

#### Scenario: No threshold change without review

- **WHEN** a large-body measurement exceeds the provisional budget and no calibration review has been completed
- **THEN** the result remains reported as not passing and no expected or actual threshold is silently changed

#### Scenario: Within-budget result keeps the expected threshold

- **WHEN** the final measured worst-token peak and settled values are within the provisional budget on a declared REP
- **THEN** the result is reported as passing against the expected threshold and no calibration is required

#### Scenario: Idle steady-state is not used as a substitute

- **WHEN** the large-body write budget or its calibration is reported
- **THEN** write-path peak and settled values are reported separately from the §9.1 idle steady-state RSS budget
