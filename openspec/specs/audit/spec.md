# audit Specification

## Purpose

Records every plaintext secret read as a durable, hash-chained JSONL event on the local machine and exposes read-only queries over the retained audit trail, so that plaintext may leave the system only after a successful audit append (fail-closed), and damaged or unwritable audit state is reported instead of silently accepted.

## Requirements

### Requirement: Audit record format v1

Every audit event MUST be one UTF-8 JSON object per line in `.grain/audit.jsonl` (rotated segments `.1..N`) with `v:1`, an RFC3339 UTC millisecond `ts`, a `channel` of `cli`, `mcp`, `mcp-agent-<label>` or `share`, a relative `entry` path, an `op` of `read`, `resolve`, `merge_read` or `snapshot_read`, a `result` of `ok`, `denied` or `error`, `prev_hash` and `hash`. Records MUST NOT contain plaintext secret values, titles, field values, tokens, keys or note bodies.

#### Scenario: A plaintext read is recorded with the documented fields

- **WHEN** a plaintext secret read is appended through the audit API
- **THEN** the current audit file gains one newline-terminated v1 record whose fields use the documented enums and whose `entry` is the relative path only
- **AND** recomputing `hash` from the record yields the stored value

#### Scenario: No plaintext or credential leaks into the record

- **WHEN** the read targets a secret entry that has a title and fields
- **THEN** the record contains no title, field value, plaintext, token or key
- **AND** only channel, relative path, op, result and hash fields are present

### Requirement: Audit format version is v1-only

Audit records MUST be format v1. The writer MUST only emit v1 and MUST refuse any other version with `E_UNSUPPORTED` without writing a record. A reader MUST treat a line whose `v` is not 1 as damage and MUST NOT count it as a valid audit event.

#### Scenario: Unsupported record version is rejected

- **WHEN** the writer is asked to emit a record whose format version is not 1
- **THEN** it returns `E_UNSUPPORTED` and no line is written

#### Scenario: Unknown version in a file is damage

- **WHEN** a reader encounters a line whose `v` is not 1
- **THEN** the line is reported as damaged data and is not counted as a valid audit event

### Requirement: Audit hash chain

The `hash` MUST equal SHA-256 over `prev_hash + "\n" +` the compact JSON of the record without `hash`, with keys in alphabetical order. `prev_hash` MUST equal the previous record's `hash`; the first record of a fresh chain uses 64 ASCII `0` characters, and the first record written into a rotated segment MUST carry the previous segment's last `hash`.

#### Scenario: Consecutive records form a verified chain

- **WHEN** two records are appended in order
- **THEN** the second record's `prev_hash` equals the first record's `hash` and both hashes verify against their documented inputs

#### Scenario: Rotation carries the chain across segments

- **WHEN** rotation creates a new segment and the next record is appended
- **THEN** that record's `prev_hash` equals the last hash of the rotated segment

#### Scenario: Tampering is detectable, not prevented

- **WHEN** a line is modified, removed or reordered
- **THEN** chain verification reports a gap at that point instead of accepting the later records as a continuous chain

### Requirement: Plaintext-read append is fail-closed

The audit subsystem SHALL expose a synchronous append operation for read events. Any code path that returns secret plaintext MUST call it and MUST return plaintext only after the append reports success. If the append fails, the caller MUST return `E_IO` and MUST NOT return the plaintext; the append MUST NOT report success for a partially written or unsynced line or silently drop an event.

#### Scenario: Plaintext is returned only after a successful append

- **WHEN** a plaintext read appends its audit event successfully
- **THEN** the caller may return the plaintext only after observing the append success result

#### Scenario: Append failure blocks plaintext

- **WHEN** the audit file or volume cannot be written
- **THEN** the append returns `E_IO`, the caller returns `E_IO`, and no plaintext is returned

#### Scenario: Every channel follows the same rule

- **WHEN** a plaintext read arrives through `cli`, `mcp`, `mcp-agent-<label>` or `share`
- **THEN** it uses the same fail-closed append-before-return behavior

### Requirement: Audit append is durable before success

A successful append MUST write the complete line and sync the audit file before returning: on Linux the file is fsynced and a newly created audit file or rotated segment directory is fsynced; on Windows the file is flushed with `FlushFileBuffers`. A failed write or sync MUST return `E_IO` and MUST NOT report the event as recorded; Linux directory sync failures use `context.reason=dir_fsync_failed`. Appends MUST be serialized through the daemon's single writer, and no other component appends.

#### Scenario: Linux directory sync failure fails the append

- **WHEN** the parent-directory sync fails after creating or rotating a segment on Linux
- **THEN** the append returns `E_IO` with `context.reason=dir_fsync_failed` and no success is reported

#### Scenario: File write or sync failure fails the append

- **WHEN** the file write or file sync fails on Windows or Linux
- **THEN** the append returns `E_IO` and no success is reported

#### Scenario: Success survives process crash

- **WHEN** the process is killed immediately after a successful append
- **THEN** the appended record is present after restart

### Requirement: Audit rotation order and no overwrite

Rotation SHALL trigger before an append would exceed `audit.maxBytes` (1 MiB–1 GiB, default 16 MiB). Segments MUST shift oldest first: evict the oldest segment when the retention count is exceeded, rename `.N-1` to `.N` down to `.1` to `.2`, then rename the current file to `.1`, then create a new empty current file. A rename MUST NOT overwrite a retained segment; an existing destination may be cleared only when it is the segment being evicted.

#### Scenario: Rotation shifts oldest first and keeps the chain

- **WHEN** appending a record would cross `audit.maxBytes`
- **THEN** rotation runs in the documented oldest-first order and the new segment's records continue from the last retained hash

#### Scenario: A retained segment is never overwritten

- **WHEN** a rotation destination name already exists
- **THEN** the retained segment is not silently replaced; the implementation either clears only the segment being evicted or fails with `E_IO` without losing data

### Requirement: Audit rotation retention and platform persistence

`audit.keepFiles` (1–20, default 5) SHALL bound the number of retained rotated segments. On Linux the directory MUST be fsynced after rotation renames and new file creation; a directory sync failure MUST return `E_IO` with `context.reason=dir_fsync_failed`. On Windows the §5.11 best-effort power-loss window applies and MUST NOT be reported as durable.

#### Scenario: Retention keeps only the configured number of segments

- **WHEN** rotation runs with `audit.keepFiles` configured
- **THEN** at most `audit.keepFiles` rotated segments remain, the current file is separate, and older segments are evicted oldest first

#### Scenario: Linux directory sync failure after rotation

- **WHEN** the Linux directory sync after rotation fails
- **THEN** the append fails with `E_IO`/`dir_fsync_failed` and the caller does not return plaintext

#### Scenario: Windows rotation persistence is best effort

- **WHEN** rotation runs on Windows
- **THEN** directory persistence may be best effort, the power-loss window is documented, and directory durability is not claimed

### Requirement: Rotation crash recovery preserves fsynced records

After a crash during rotation, readable segments MUST remain readable in ordinal order, numbering holes MUST be tolerated, and already fsynced records MUST NOT be lost or reordered. The next append MUST resume the interrupted rotation without overwriting retained records and MUST recreate a missing current file from the newest surviving hash. An unclassifiable file set MUST be preserved and reported by `doctor`.

#### Scenario: Kill during rotation keeps retained records readable

- **WHEN** the process is killed between any two rotation renames and the daemon restarts
- **THEN** all retained files remain readable in the documented order and chain verification reports only the documented gaps or holes

#### Scenario: Missing current file is recreated with the chain

- **WHEN** a crash leaves the current audit file missing
- **THEN** the next append creates a new current file whose chain continues from the newest surviving hash, and no previously fsynced record is lost

#### Scenario: Ambiguous rotation state preserves data

- **WHEN** the surviving file set cannot be classified safely
- **THEN** no audit file is deleted, and `doctor` reports the anomaly with an actionable message

### Requirement: Startup repairs a trailing partial line and records audit.repair

Before reporting `ready`, startup MUST open the audit log and repair an incomplete trailing line: truncate to the last newline (or to zero if none), fsync, and record a structured `audit.repair` event in `daemon.log` with the truncated byte count and no plaintext. Complete lines MUST NOT be dropped; a trailing complete JSON object missing only its newline MUST be preserved by adding the newline instead of truncating. The repair MUST be idempotent and MUST NOT run on a cleanly terminated file.

#### Scenario: Partial last line is truncated and recorded

- **WHEN** a crash leaves an incomplete last line in the current audit file
- **THEN** startup truncates only that tail, keeps every complete line, continues the chain, and records exactly one `audit.repair` event

#### Scenario: Complete record without newline is preserved

- **WHEN** the last complete record lacks only its trailing newline
- **THEN** the record is kept (the newline is added) and no truncation is reported

#### Scenario: Repair is idempotent

- **WHEN** startup runs again on an already repaired file
- **THEN** no second `audit.repair` event is recorded

### Requirement: Unsafe repair keeps audit fail-closed

When the audit log cannot be repaired safely (for example a complete line in the middle is unparseable or its chain cannot be established), the system MUST NOT truncate, delete or rewrite the damaged data; append operations MUST fail with `E_IO` so plaintext reads fail closed, and `doctor` MUST report the damage with an actionable manual-archive instruction.

#### Scenario: Mid-file damage is never silently truncated

- **WHEN** startup finds damage that cannot be safely repaired
- **THEN** no automatic truncation or deletion happens, append returns `E_IO`, and `doctor` reports an actionable repair instruction

#### Scenario: Read queries refuse a corrupted log

- **WHEN** `audit tail` or `audit summary` scans damaged data
- **THEN** the query returns `E_IO` instead of presenting the corrupted log as complete

### Requirement: Damage is reported as chain holes without hiding later records

Verification MUST detect unparseable lines and `prev_hash` mismatches and report each as a hole with segment and line information. It MUST continue past a damaged segment so readable records after it remain observable, MUST NOT truncate or delete fsynced records, and MUST NOT report a numbering hole alone (a missing rotated file after an interrupted rotation) as corruption. Read-only queries MUST NOT truncate, delete, rotate or repair audit data.

#### Scenario: Hole reported and later records remain readable

- **WHEN** a line is unparseable or its `prev_hash` does not match
- **THEN** verification reports a hole with its segment and line, and readable records after the damage remain observable

#### Scenario: A numbering hole alone is not corruption

- **WHEN** the only anomaly is a missing rotated segment ordinal left by an interrupted rotation
- **THEN** no corruption finding is raised

#### Scenario: Read-only queries do not mutate audit data

- **WHEN** `audit tail` or `audit summary` runs
- **THEN** no audit file is appended, rotated, truncated or repaired

### Requirement: Read-only audit queries

The daemon SHALL expose read-only `audit.tail` and `audit.summary` queries over local IPC. `audit.tail` SHALL return up to `limit` most recent chained records in chronological order (default 100, maximum 1000); `audit.summary` SHALL return `{total,byChannel,byOp,lastAt}` with `lastAt` null when nothing is readable. Queries MUST NOT mutate audit state and MUST NOT count unparseable records as valid.

#### Scenario: Tail returns recent records in order

- **WHEN** `audit.tail` is called with and without a limit
- **THEN** at most `limit` most recent records are returned in chronological order

#### Scenario: Summary aggregates the retained trail

- **WHEN** `audit.summary` is called
- **THEN** totals by channel and by op plus the last timestamp are returned, and an empty log returns zero totals with `lastAt=null`

#### Scenario: A query does not present a partial total as complete

- **WHEN** a read query would count damaged records to answer
- **THEN** it reports the damage with `E_IO` instead of returning a total that looks complete

### Requirement: Audit is explicitly not tamper-proof

The audit log MUST be described as not tamper-proof: a same-user process can rewrite it, and the hash chain can only detect truncation or deletion. CLI help, `audit summary` human-readable output and user documentation MUST state this limitation, and the system MUST NOT describe the audit records or hash chain as tamper-proof or as integrity proof. JSON output shapes MUST NOT add a tamper-proof claim.

#### Scenario: User-facing output states the limitation

- **WHEN** a user reads `grain audit summary` human output or the audit CLI help
- **THEN** the not-tamper-proof limitation statement is present

#### Scenario: JSON keeps the documented shape

- **WHEN** audit JSON output is produced
- **THEN** it keeps the documented shape and contains no tamper-proof claim
