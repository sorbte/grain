# Spec Delta

## ADDED Requirements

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
