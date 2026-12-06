# Spec Delta

## ADDED Requirements

### Requirement: Audit tail read-only command

The CLI SHALL provide `grain audit tail [--limit <n>] [--json]`. It SHALL return the most recent audit records in chronological order (default limit 100, maximum 1000) using the daemon `audit.tail` IPC method, print `{lines:[{ts,channel,entry,op,result}]}` in `--json` mode, and use the documented exit codes: 0 on success, 2 (`E_INVALID`) for an invalid limit, and 3 (`E_IO`) when the audit log is unreadable or damaged.

#### Scenario: Tail returns the documented JSON shape

- **WHEN** a user runs `grain audit tail --limit 10 --json`
- **THEN** stdout contains exactly one JSON object with `lines` entries of `{ts,channel,entry,op,result}` in chronological order and the command exits 0

#### Scenario: Invalid limit

- **WHEN** a user runs `grain audit tail --limit 0` or requests more than the documented maximum
- **THEN** the command fails with `E_INVALID` and exits 2

#### Scenario: Damaged or unreadable audit log

- **WHEN** the audit log cannot be read or contains damage that prevents a truthful chain read
- **THEN** the command fails with `E_IO` and exits 3 instead of printing an incomplete list as success

### Requirement: Audit summary read-only command

The CLI SHALL provide `grain audit summary [--json]`. It SHALL use the daemon `audit.summary` IPC method, print `{total,byChannel,byOp,lastAt}` in `--json` mode with `lastAt` null for an empty log, and state in human-readable output that the audit log is not tamper-proof. It MUST NOT create the `notes/`/`secrets/` skeleton or mutate, rotate or repair audit data.

#### Scenario: Summary returns the documented JSON shape

- **WHEN** a user runs `grain audit summary --json`
- **THEN** stdout contains exactly one JSON object with `total`, `byChannel`, `byOp` and `lastAt`, and the command exits 0

#### Scenario: Empty audit log

- **WHEN** no audit records exist yet
- **THEN** `audit summary --json` reports a zero total with `lastAt=null` and exits 0

#### Scenario: Human output states the limitation

- **WHEN** a user runs `grain audit summary` without `--json`
- **THEN** the human-readable output includes the not-tamper-proof limitation

#### Scenario: Summary is read-only

- **WHEN** `grain audit summary` runs against an existing data directory
- **THEN** no audit file is appended, rotated, truncated or repaired, and no `notes/`/`secrets/` skeleton is created
