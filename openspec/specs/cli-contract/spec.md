# cli-contract Specification

## Purpose

Defines the observable contract for the P0 CLI: command tree and options, output modes, exit/error codes, daemon/MCP management, notes/index/doctor/settings commands, and drift/trash/disk/skill/bench behavior on Windows and Linux.

## Requirements

### Requirement: Global options, exit codes and errors
The CLI SHALL support global `--data-dir`, hierarchical `--help` and top-level `--version`; unknown commands/options SHALL exit 2. Read-only commands SHALL support stable `--json` shapes and exit codes/errors SHALL follow the documented 0/1/2/3/4 and `E_*` table. Errors and logs MUST NOT leak secrets, tokens, plaintext or request bodies.
#### Scenario: Unknown command
- **WHEN** a user invokes an unregistered command
- **THEN** the CLI prints available commands and exits 2

#### Scenario: Search with no results
- **WHEN** `notes search` finds no results and reports `E_NOT_FOUND`
- **THEN** the CLI exits 1 and preserves the documented JSON error shape

### Requirement: Notes read commands
The CLI SHALL provide `notes list`, `notes get <path>` and `notes search <query>` with the documented filters (`--project`, `--tags`), pagination (`--limit`, `--offset`), `--json`, and the same search/list semantics as MCP. List filters SHALL be project exact and tags any-match, sorted by path. `notes get` SHALL return the whole Markdown body from the authoritative source. Search zero-hit behavior and honesty reasons SHALL match the search-index capability.

#### Scenario: List with filters
- **WHEN** a user lists notes with project and multiple tags
- **THEN** matching notes are returned in path order with pagination/total metadata

#### Scenario: Get a note
- **WHEN** a user requests an existing path
- **THEN** the CLI writes the whole Markdown to stdout (or the documented JSON) and exits 0

### Requirement: Index and daemon management commands
The CLI SHALL provide `index status/rebuild [--accept-external]` and `daemon start/ensure/status/stop/restart/logs/set-port`. Rebuild SHALL stream without blocking reads and SHALL refuse unexplained drift with `E_CONFLICT`; `daemon status` SHALL exit 0 when stopped; `daemon start` SHALL wait for readiness.
#### Scenario: Rebuild with drift
- **WHEN** `index rebuild` runs while a registered file differs from the authority and `--accept-external` was not supplied
- **THEN** it returns `E_CONFLICT` with the affected paths and performs no rebuild

#### Scenario: Daemon not running
- **WHEN** a user runs `daemon status` with no daemon
- **THEN** the command reports not-running and exits 0

### Requirement: MCP management commands
The CLI SHALL provide `mcp info`, `mcp rotate-token` and `mcp stdio`. `mcp info` SHALL report URL, token path, pid, host, protocol version and tools; `mcp rotate-token` SHALL rotate the token atomically so old tokens stop working; `mcp stdio` SHALL run the stdio proxy against the daemon. None of these commands SHALL print the bearer token or plaintext content.

#### Scenario: Token rotation
- **WHEN** a user rotates the MCP token
- **THEN** subsequent requests with the old token receive 401 and the new token file is readable only by the current user

#### Scenario: Info output
- **WHEN** the daemon is running
- **THEN** `mcp info --json` returns the documented info object without the token value

### Requirement: Doctor, settings and diagnostics
The CLI SHALL provide `doctor check [--deep] [--perf] [--fix-acl]`, `settings get/set`, `drift list/show/restore/purge`, `trash list/restore/purge`, `disk usage`, `skill` and `bench`. Doctor SHALL be read-only unless `--fix-acl`, exit 3 on findings, and MUST NOT claim a degraded system is healthy.
#### Scenario: Doctor finds nothing
- **WHEN** the system is healthy and no fix flag is given
- **THEN** doctor reports no findings and exits 0 without modifying data

#### Scenario: Doctor finds an issue
- **WHEN** doctor detects a degraded index, ACL or recovery condition
- **THEN** it reports the issue with a repair command and exits 3

### Requirement: Cross-platform CLI behavior
CLI path arguments SHALL follow the documented normalization and rejection rules; Windows ACL/long-path and Linux permission behaviors SHALL surface actionable errors rather than panics. Read-only commands MUST avoid creating user data. `bench` SHALL run in temporary directories and MUST NOT touch user data. Output SHALL be UTF-8 with deterministic ordering where documented; non-ASCII paths SHALL work on both platforms.

#### Scenario: Non-ASCII path
- **WHEN** a user reads or lists a note whose path contains non-ASCII characters
- **THEN** the command succeeds on Windows and Linux with UTF-8 output

#### Scenario: Bench isolation
- **WHEN** a user runs `bench`
- **THEN** it uses only temporary directories and leaves no user data or daemon state behind

### Requirement: ACL repair replaces explicit broad ACEs
`doctor check --fix-acl` SHALL repair sensitive data-directory ACLs by replacing explicit broad ACEs (for example Everyone/Users allow) with a DACL restricted to the current user plus permitted system/administrator read ACEs, and report the repaired paths. If the repair cannot be applied it SHALL report a finding and exit 3 rather than claim success. Default `doctor check` SHALL remain read-only.

#### Scenario: Explicit broad ACE is repaired
- **WHEN** a sensitive data-directory path has an explicit broad ACE (for example Everyone/Users allow) and the operator runs `doctor check --fix-acl`
- **THEN** the repaired paths are listed, a subsequent permission verification passes, and findings that remain still produce exit 3

#### Scenario: Inherited broad ACL is repaired
- **WHEN** a sensitive directory inherits a broad ACE from its parent
- **THEN** the repaired DACL no longer grants access to users other than the current user/SYSTEM/Administrators, and the repair is reported

#### Scenario: ACL repair cannot be applied
- **WHEN** the repair cannot replace the DACL (permission denied or unsupported filesystem)
- **THEN** doctor reports the failure with an actionable message and exits 3; it does not claim the ACL was fixed

#### Scenario: Default doctor invocation is read-only
- **WHEN** `doctor check` runs without `--fix-acl`
- **THEN** no DACL or file is modified, regardless of findings

### Requirement: Linux permission errors are actionable
On Linux, CLI commands that cannot read or write the data directory or a sensitive runtime path SHALL exit with the documented `E_IO` exit code, print an actionable message, and MUST NOT panic or create the user skeleton. Read-only commands MUST avoid creating user data.

#### Scenario: Unwritable data directory
- **WHEN** a CLI command targets a data directory the current user cannot write
- **THEN** it exits with the documented `E_IO` exit code, prints an actionable message, does not panic, and creates no notes/secrets skeleton

#### Scenario: Unwritable sensitive runtime path
- **WHEN** a command needs a sensitive runtime path (for example token or lock) that cannot be read or written
- **THEN** it fails with an actionable `E_IO` and does not silently continue with widened permissions
