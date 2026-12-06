# Spec Delta

## ADDED Requirements

### Requirement: Vault metadata opened read-only at startup
Daemon startup SHALL open vault metadata read-only after opening the index and MUST NOT interactively unlock, create `secrets/`/`secrets/.vault/`, or restore a keyring session eagerly. A missing vault SHALL be a normal `exists=false` state that does not block readiness; corrupt or unsupported metadata MUST NOT be overwritten and MUST surface `E_IO`/`E_UNSUPPORTED` on vault operations and through doctor.

#### Scenario: Startup without a vault
- **WHEN** the daemon starts against a data directory without `secrets/.vault/meta.json`
- **THEN** startup succeeds without creating `secrets/` or `secrets/.vault/`, `/health.ready` semantics are unchanged, and `vault status` reports `exists=false`

#### Scenario: Corrupt vault metadata is not overwritten
- **WHEN** the daemon starts with a corrupt `meta.json` or a wrap with `v>1`
- **THEN** startup does not overwrite the files, notes/index operations are unaffected, and vault operations plus `doctor` report the actionable `E_IO`/`E_UNSUPPORTED` condition

#### Scenario: Startup does not create a vault skeleton
- **WHEN** the daemon starts with an existing empty data directory
- **THEN** it creates only the documented `.grain/` runtime paths and never `notes/`, `secrets/` or `secrets/.vault/`

### Requirement: Lock pending and lazy session restore
When `vault-state.json` reports `lockPending=true` (or the pending state is missing or unreadable) daemon startup MUST skip any keyring restore. Keyring sessions MAY be restored only lazily on first secrets access and never eagerly at startup. On shutdown the daemon SHALL clear the in-memory DEK without deleting the keyring entry.

#### Scenario: Startup with lockPending
- **WHEN** the daemon starts while `vault-state.json` says `lockPending=true` and the keyring holds a valid cache entry
- **THEN** the daemon reports the vault locked, performs no keyring restore, and an explicit `vault unlock` is required and clears the pending state

#### Scenario: Session is restored lazily, not at startup
- **WHEN** the daemon starts with a valid non-expired keyring cache entry and `lockPending=false`
- **THEN** startup creates no session and the session restore happens only on the first secrets access path

#### Scenario: Shutdown clears memory and preserves the keyring cache
- **WHEN** the daemon shuts down with an active session
- **THEN** the in-memory DEK is cleared, the keyring entry is not deleted by shutdown, and a later explicit unlock or lazy restore follows the documented rules
