# Spec Delta

## ADDED Requirements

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
