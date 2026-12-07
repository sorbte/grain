# Spec Delta

## ADDED Requirements

### Requirement: Sync command group
The CLI SHALL provide a `grain sync` command group with `init --remote <url>`, `config` (any subset of `--backend`, `--auto`, `--interval`, `--quiet`, `--pull-on-start`, `--op-timeout`), `pull`, `push`, `status [--json]`, `doctor [--json]` and `trust-host [--yes] [--force]`. Only `status` and `doctor` SHALL accept `--json`; passing `--json` to a state-changing sync command SHALL exit 2 as an unknown option. `sync init` without `--remote` while the backend is `none` SHALL exit 2 with `E_INVALID`. `sync doctor` SHALL print its report to stdout even when it finds issues and SHALL exit 3 for findings, 0 when clean; other sync commands SHALL exit 2 for `E_INVALID` and 3 for `E_CONFLICT`/`E_IO`/`E_BUSY`/`E_UNSUPPORTED`, and 0 on success.

#### Scenario: Status JSON shape
- **WHEN** `grain sync status --json` runs against a configured or unconfigured data directory
- **THEN** stdout contains exactly one JSON object in the documented `sync status` shape, no credential-bearing remote URL is printed, and the exit code is 0

#### Scenario: Write command rejects JSON mode
- **WHEN** `grain sync pull --json` or `grain sync init --remote <url> --json` is invoked
- **THEN** the CLI exits 2 with the unknown-option usage error and performs no git operation or settings change

#### Scenario: Doctor findings exit 3 with a report
- **WHEN** `grain sync doctor` finds a stuck window or a missing git executable
- **THEN** the report is printed, the command exits 3, and no file or repository state is modified

### Requirement: Sync trust-host confirmation
`grain sync trust-host` SHALL display the remote host's observed key fingerprint. It SHALL write `.grain/known_hosts` only when `--yes` is supplied, and SHALL require `--force` to replace an existing entry; without confirmation it SHALL exit 2 with `E_INVALID` and an actionable message and MUST NOT modify the trust file.

#### Scenario: Confirmation is required
- **WHEN** `grain sync trust-host` runs without `--yes`
- **THEN** the fingerprint is displayed, `.grain/known_hosts` is unchanged, and the command exits 2 with `E_INVALID` and guidance to re-run with `--yes`

#### Scenario: Confirmed trust writes once
- **WHEN** `grain sync trust-host --yes` runs
- **THEN** the fingerprint is displayed before writing, the entry is written, the command exits 0, and a second run without `--force` does not duplicate or silently replace the entry
