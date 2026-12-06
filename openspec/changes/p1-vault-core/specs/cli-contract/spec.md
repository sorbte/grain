# Spec Delta

## ADDED Requirements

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
