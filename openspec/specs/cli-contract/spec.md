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

### Requirement: Vault command surface and read/write split
The CLI SHALL provide a `vault` command group: read-only `vault status`, `vault list` and `vault agent list` SHALL support `--json` with the documented §7.7 shapes and MUST NOT require unlock. State-changing `vault init`, `vault unlock`, `vault lock`, `vault passwd`, `vault agent create` and `vault agent revoke` SHALL NOT accept `--json` (exit 2) and MUST take passwords, recovery codes and keyfiles only from the documented stdin/path flags, never from argv.

#### Scenario: Read-only commands have JSON shapes
- **WHEN** `vault status`, `vault list` or `vault agent list` runs with `--json`
- **THEN** stdout contains exactly one JSON object matching the documented `vault.status` / `vault.list` / `vault.agent.list` shapes and the command exits 0

#### Scenario: Write commands reject JSON mode
- **WHEN** a state-changing vault command is passed `--json`
- **THEN** the CLI exits 2 with the unknown-option usage error and performs no vault mutation

#### Scenario: Secrets are not accepted in argv
- **WHEN** a password or recovery code is supplied as a positional/option value instead of the documented stdin flag
- **THEN** the CLI exits 2 without attempting an unlock or init

### Requirement: Vault one-time secrets and safe outputs
`vault init` SHALL print the generated recovery code to stdout exactly once and `vault agent create` the agent authorization code exactly once, warning about terminal recording on stderr; no later command may print either again. Passwords and other secrets MUST NOT be echoed, and `vault unlock` MUST reject missing or conflicting credential flags before contacting the daemon.

#### Scenario: Recovery code printed once
- **WHEN** `vault init --password-stdin` succeeds and a later `vault status` runs
- **THEN** the recovery code appears once in the init output and no later command prints it

#### Scenario: Conflicting unlock credentials
- **WHEN** `vault unlock` is given both `--password-stdin` and `--recovery-code-stdin`
- **THEN** it exits 2 with an actionable usage error before any IPC call or state change

#### Scenario: Errors never echo secrets
- **WHEN** a vault command fails after receiving a password or recovery code on stdin
- **THEN** stdout and stderr contain the error message but never the credential value

### Requirement: Vault CLI exit codes and idempotent lock
Vault commands SHALL exit 0 on success, 2 for `E_INVALID`, and 3 for `E_AUTH`/`E_CONFLICT`/`E_IO`/`E_NOT_FOUND`/`E_UNSUPPORTED`. `vault lock` SHALL be idempotent and succeed when already locked; a successful `vault unlock` SHALL report whether its session expires and when, and messages MUST NOT echo credentials or plaintext.

#### Scenario: Lock is idempotent
- **WHEN** `vault lock` runs twice, with the second call on an already-locked vault
- **THEN** both calls exit 0 and the second call changes no vault state

#### Scenario: Documented exit codes
- **WHEN** a vault command fails with a wrong credential, an existing vault, a corrupt file or a weak password
- **THEN** the CLI exits 3, 3, 3 and 2 respectively with the stable `E_*` code

#### Scenario: Unlock reports session expiry
- **WHEN** `vault unlock` succeeds with a TTL session
- **THEN** the command reports the session expiry (or that the session is non-expiring when `vault.persistSession=true` and the keyring is available) without printing the DEK or password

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

### Requirement: Secret list CLI command
The CLI SHALL provide `secret list` with `--limit`, `--offset` and `--json`, returning the same metadata and pagination as `secret_list` (`{entries:[{path,title,created,updated}],total,limit,offset}`, default 100, maximum 1000). The command MUST NOT require vault unlock, MUST NOT print field values, and SHALL exit 0 for an empty page; invalid options SHALL exit 2.

#### Scenario: List without unlock
- **WHEN** a user runs `grain secret list` while the vault is locked
- **THEN** the metadata page is printed (or the documented JSON object) and the exit code is 0 without any unlock prompt

#### Scenario: Pagination and empty page
- **WHEN** the user requests a page beyond the last entry
- **THEN** the command prints an empty array and exit 0, and `--json` reports `total`, `limit` and `offset`

### Requirement: Secret read CLI command
The CLI SHALL provide `secret get <title>` and `vault get <title>` with `--field <key>` and `--json`, returning the documented `{entry:{path,title,created,updated,fields:[{key,value}]}}` shape. Reads MUST append the audit record before printing plaintext and SHALL fail with `E_IO` and no plaintext when the append fails. Plaintext SHALL be written only to stdout, with a terminal-recording risk notice on stderr.

#### Scenario: Plaintext on stdout only
- **WHEN** a user reads an unlocked entry
- **THEN** field values appear only on stdout, the warning goes to stderr, and no plaintext appears in either the error output or logs

#### Scenario: Locked vault
- **WHEN** `grain secret get <title>` runs while the vault is locked
- **THEN** it exits 3 with `E_AUTH` and prints no partial entry data

### Requirement: Secret mutation CLI commands
The CLI SHALL provide `secret set <title>` and `secret delete <title>`. `secret set` SHALL read the ordered fields payload v1 JSON from stdin only and MUST NOT accept field values on the command line; it replaces the whole entry and requires decryption capability. `secret delete` SHALL require decryption capability and register the entry in the trash instead of hard-deleting it. Neither command SHALL write a read audit.

#### Scenario: Set from stdin
- **WHEN** `grain secret set <title> --fields-stdin` receives a valid payload on stdin
- **THEN** the entry is created or replaced, the exit code is 0, and the process arguments contain no field value

#### Scenario: Delete moves to trash
- **WHEN** `grain secret delete <title>` runs with an unlocked vault
- **THEN** the entry disappears from list/get, a trash id is reported, and the entry can be restored before its path is reused

### Requirement: Secret command errors and output discipline
Secret commands SHALL map `E_INVALID` to exit 2 and every other `E_*` error to exit 3, write errors and diagnostics to stderr, and keep stdout reserved for results. `--json` SHALL emit exactly one JSON object on success and nothing on failure; error text and logs MUST NOT contain field values or absolute paths.

#### Scenario: Locked or unknown title
- **WHEN** a secret read or delete runs against a locked vault or a missing title
- **THEN** it exits 3, prints `E_AUTH` or `E_NOT_FOUND` on stderr, and stdout stays empty (or carries the documented report object when applicable)

#### Scenario: JSON failure output
- **WHEN** a `--json` secret command fails validation or integrity checks
- **THEN** stdout is empty, stderr carries the stable `E_*` error, and no plaintext or absolute path is printed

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

### Requirement: Disk usage output includes quota
`grain disk usage --json` SHALL print the documented `disk usage` object including the additive `quota` object (`trash`/`drift`/`storage`/`backup`) with the existing fields unchanged. The human-readable output SHALL show effective limits and mark over-limit categories with the remediation command. The command SHALL exit 0 whether or not an over-limit condition exists, and MUST NOT create user data or mutate state.

#### Scenario: JSON includes quota and keeps old fields
- **WHEN** `grain disk usage --json` succeeds
- **THEN** stdout contains exactly one JSON object with the previous byte-count fields plus `quota`, and the exit code is 0

#### Scenario: Over-limit is reported without failure
- **WHEN** the trash exceeds `trash.maxBytes`
- **THEN** the command still exits 0 and both JSON (`quota.trash.over=true`) and human output report the over-limit condition

### Requirement: Doctor storage-risk findings
`doctor check` SHALL report `drift_over_limit` and `free_space_low` in addition to the existing `trash_over_limit`, without modifying data, and SHALL exit 3 when any finding is present. Findings SHALL carry measured values and limits, and `--fix-acl` SHALL NOT change this read-only behavior.

#### Scenario: Doctor exits 3 for storage risk
- **WHEN** drift evidence exceeds `drift.maxBytes` or free space is below `storage.minFreeBytes`
- **THEN** `doctor check` prints the finding and exits 3 without writing files

#### Scenario: Disabled limits produce no finding
- **WHEN** the relevant limit is 0 or the usage is within it
- **THEN** no storage-risk finding is reported and the exit code follows the other findings only

### Requirement: Backup export command
The CLI SHALL provide `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]` as a long-running command with no global request timeout. It SHALL NOT accept `--json` (exit 2 as an unknown option). On success it SHALL report the output path, file counts, total bytes and part count in human-readable form. It SHALL exit 0 on success, 2 for `E_INVALID` (including `context.reason: size_limit`) and 3 for `E_CONFLICT`/`E_IO`/`E_BUSY`. An existing target without `--yes` SHALL exit 3 with `E_CONFLICT` and MUST NOT modify the target.

#### Scenario: Successful export output
- **WHEN** `grain backup export --out /tmp/backup.zip` succeeds
- **THEN** the command exits 0 and prints the output path, note/secret counts and byte size without printing any plaintext or file bodies

#### Scenario: Write command rejects JSON mode
- **WHEN** `grain backup export --out out.zip --json` is invoked
- **THEN** the CLI exits 2 with the unknown-option usage error and writes no package

#### Scenario: Existing target without confirmation
- **WHEN** `--out` already exists and `--yes` is omitted
- **THEN** the command exits 3 with `E_CONFLICT`, the existing file stays byte-identical, and no temporary file remains

#### Scenario: Size limit failure
- **WHEN** the planned package exceeds the configured limits and `--out` is a file
- **THEN** the command exits 2 with `E_INVALID` and `context.reason: size_limit`, and writes nothing

### Requirement: Backup import command
The CLI SHALL provide `grain backup import (--from <zip|dir> | --resume <restoreId>) [--mode merge|replace] [--on-conflict ours|theirs|keep-both] [--curate] [--offline] [--yes]` as a long-running command with no global request timeout. It SHALL NOT accept `--json` (exit 2). It SHALL print the `restoreId`, mode, counts and, for curated imports, the `curationPath` and whether it is `awaiting: "curation"`. Exit codes SHALL be 0 on success, 2 for `E_INVALID` (including `--mode replace` without `--yes`), and 3 for `E_CONFLICT`/`E_IO`/`E_BUSY`/`E_LOCKED`/`E_NOT_FOUND`/`E_UNSUPPORTED`. `--resume` without `--from` SHALL use the restore site, and `--from` SHALL be optional when the site already contains the package.

#### Scenario: Import reports the restore result
- **WHEN** `grain backup import --from backup.zip --mode merge` succeeds
- **THEN** the command exits 0 and prints the `restoreId`, mode, note/secret counts and any skipped count without printing note bodies or secret values

#### Scenario: Curated first phase reports the path
- **WHEN** `grain backup import --from backup.zip --curate` succeeds
- **THEN** the command exits 0 and prints `restoreId`, `curationPath` and `awaiting: curation`, and writes no note/secret

#### Scenario: Replace without confirmation
- **WHEN** `--mode replace` is passed without `--yes`
- **THEN** the command exits 2 with an actionable `E_INVALID` and changes no data

#### Scenario: Resume of a missing site
- **WHEN** `grain backup import --resume <unknown>` runs
- **THEN** the command exits 3 with `E_NOT_FOUND` and lists the known restore sites or guidance

#### Scenario: Write command rejects JSON mode
- **WHEN** `grain backup import --from backup.zip --json` is invoked
- **THEN** the CLI exits 2 with the unknown-option usage error and starts no import
