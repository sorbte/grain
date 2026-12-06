# Spec Delta

## MODIFIED Requirements

### Requirement: P0 tool surface
P1 SHALL expose exactly the eight P0 knowledge tools (`kb_search`, `kb_get`, `kb_list`, `kb_store`, `kb_update`, `kb_delete`, `kb_rename`, `kb_man`) plus `kb_status` and the five `secret_*` tools; `staging_*` MUST NOT be exposed. Inputs/outputs, `structuredContent`, pagination and errors SHALL follow the documented contracts, and secret mutations SHALL use the same single-writer path as CLI/IPC.

#### Scenario: P0 tool list
- **WHEN** a client lists tools
- **THEN** it receives exactly the fourteen P1 tools, including `kb_status` and the five `secret_*` tools, and no `staging_*` or other unknown tools

#### Scenario: Secret tool structured content
- **WHEN** `secret_list` or `secret_get` succeeds
- **THEN** `secret_list` returns `{entries:[{path,title,created,updated}],total,limit,offset}` and `secret_get` returns `{entry:{path,title,created,updated,fields:[{key,value}]}}` in `structuredContent`

#### Scenario: Knowledge write via MCP
- **WHEN** `kb_store` or `kb_update` succeeds
- **THEN** the same note is visible through `kb_get`/`kb_list` and the CLI/IPC read surfaces

## ADDED Requirements

### Requirement: Agent-key gating for secret tools
HTTP `/mcp` calls to `secret_*` tools MUST carry both a valid bearer token and a valid `X-Grain-Agent-Key` (64 hexadecimal characters, with or without hyphens) verified on every request; the agent key MUST NOT establish or reuse a human unlock session. Missing, invalid, revoked or corrupt agent credentials SHALL make only `secret_*` tools fail with `E_AUTH`; `kb_*` tools SHALL remain unaffected, and an invalid key MUST NOT reveal whether it exists.

#### Scenario: Dual credential required
- **WHEN** a request calls `secret_get` with a valid bearer token but a missing or invalid `X-Grain-Agent-Key`
- **THEN** the tool returns `E_AUTH` and no plaintext, while a `kb_search` call from the same client still succeeds

#### Scenario: Revoked key takes effect immediately
- **WHEN** an agent key is revoked and the same key is used on the next secret-tool request
- **THEN** the request returns `E_AUTH` without caching or session re-use

### Requirement: Agent credential failure rate limiting
Failures for a known agent label SHALL be limited per label using `vault.agentMaxFailures` (default 5) and `vault.agentLockSeconds` (default 60): after the configured consecutive failures the label SHALL be locked for the configured duration and further secret-tool calls SHALL return `E_AUTH` without attempting decryption. Failures or locks for one label MUST NOT affect other labels or `kb_*` tools.

#### Scenario: Label lockout
- **WHEN** an agent label accumulates `vault.agentMaxFailures` consecutive failures
- **THEN** subsequent secret-tool calls for that label return `E_AUTH` until `vault.agentLockSeconds` elapses, even if a correct key is later supplied

#### Scenario: Other labels unaffected
- **WHEN** one label is locked out
- **THEN** a different valid label can still read secrets and `kb_*` tools keep working

### Requirement: Secret authorization over stdio
`grain mcp stdio` has no request-header transport for agent keys, so `secret_*` calls over stdio SHALL be authorized only by an unlocked human session and SHALL record audit channel `mcp`; with the vault locked or absent they SHALL return `E_AUTH` and MUST NOT prompt for credentials on protocol streams. `kb_*` tools over stdio SHALL keep working regardless of vault state.

#### Scenario: Locked stdio secret call
- **WHEN** a stdio MCP client calls `secret_get` while the vault is locked
- **THEN** the call returns `E_AUTH`, stdout carries only the JSON-RPC response frame, and `kb_search` over the same transport still succeeds

#### Scenario: Unlocked stdio secret call
- **WHEN** the vault is unlocked and a stdio MCP client calls `secret_get`
- **THEN** the entry fields are returned and the audit channel is `mcp`
