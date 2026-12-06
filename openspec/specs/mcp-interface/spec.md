# mcp-interface Specification

## Purpose

Defines the observable contract for MCP access in P0: 2026-07-28 stateless HTTP and stdio transports, authentication/version gating, the P0 `kb_*` tool surface, and a consistent error/structured-content contract.

## Requirements

### Requirement: HTTP transport contract
`POST /mcp` SHALL implement MCP 2026-07-28 stateless JSON over loopback with bearer auth, mandatory `Accept`/`Content-Type`/`MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name`, no session, and GET/DELETE 405. Unsupported versions SHALL be rejected, not served as legacy sessions.
#### Scenario: Valid HTTP tool call
- **WHEN** a correctly authenticated client sends a valid stateless `tools/call` for `kb_search` with all required headers
- **THEN** the server returns HTTP 200 JSON with `content` and `structuredContent`, and no session id

#### Scenario: Old protocol version
- **WHEN** a client declares a pre-2026-07-28 version in the protocol header or per-request metadata
- **THEN** the request is rejected with the documented unsupported-version error and is not served as a legacy session

#### Scenario: Missing mandatory headers
- **WHEN** a request omits `MCP-Protocol-Version`, or a tool call omits `Mcp-Method`/`Mcp-Name`
- **THEN** the server returns HTTP 400 with the documented JSON-RPC error code and does not execute the tool

### Requirement: stdio transport contract
`grain mcp stdio` SHALL expose the same P0 tool surface over stdio as newline-delimited JSON-RPC objects, with stdout carrying only protocol frames and diagnostics on stderr. The stdio handler MUST declare only 2026-07-28. EOF on stdin SHALL be the graceful shutdown signal and SHALL exit 0 after closing the daemon client; the transport MUST NOT rely on SIGTERM (unavailable on Windows) and MUST NOT pollute stdout.

#### Scenario: stdio tool call
- **WHEN** a client writes a valid stateless JSON-RPC request line to stdin
- **THEN** exactly one JSON-RPC response line is written to stdout and no log text is written there

#### Scenario: stdin EOF
- **WHEN** the client closes stdin
- **THEN** the proxy closes its daemon connection and exits 0 without orphaning children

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

### Requirement: Errors and structured content
All tools SHALL return HTTP 200 with `isError:true` and a stable `E_*` error for tool-level failures; zero-hit search SHALL use the honest reason/completeness contract. Successful tools SHALL return `structuredContent` with the documented shapes, and no response, log or error SHALL contain plaintext secrets, tokens or request bodies. Input validation SHALL reject malformed arguments before data access with `E_INVALID`.

#### Scenario: Zero-hit search
- **WHEN** `kb_search` finds nothing and the index/fallback state is known
- **THEN** the result carries `isError:true`, `E_NOT_FOUND`, the documented reason and `structuredContent.hits=[]`/`totalHits=0`

#### Scenario: Invalid arguments
- **WHEN** a tool receives a missing required field or an over-limit value
- **THEN** it returns `E_INVALID` without touching data and without leaking internal paths or stack traces

### Requirement: MCP access control and limits
Every `/mcp` request MUST verify the bearer token in constant time; invalid/missing tokens SHALL return 401 and execute no tool. The request body limit SHALL be the documented `mcp.bodyMaxBytes` (default 20 MiB) and oversized requests SHALL be rejected without partial execution. `/health` SHALL remain unauthenticated but MUST NOT expose tokens, keys or note content.

#### Scenario: Unauthenticated request
- **WHEN** a request to `/mcp` carries no valid bearer token
- **THEN** it returns 401 and no tool executes

#### Scenario: Oversized body
- **WHEN** a request body exceeds the configured MCP limit
- **THEN** it is rejected with the documented error before any data access

### Requirement: Zero-hit completeness fields reflect actual scan state
Zero-hit `kb_search` responses SHALL carry the actual `indexStale` state and the actual fallback outcome in `structuredContent.substringScan` (`skipped`/`scanned`/`truncated`). These fields MUST NOT be inferred solely from the `reason` value; when the index is stale but the fallback actually scanned, the response SHALL report `substringScan=scanned` with `indexStale=true`.

#### Scenario: Stale index with completed fallback scan
- **WHEN** the index is stale or pending but the substring fallback scans the permitted scope and finds no hit
- **THEN** the result is `E_NOT_FOUND` with `reason=index_stale`, `structuredContent.indexStale=true` and `substringScan=scanned`

#### Scenario: Fallback skipped
- **WHEN** the query triggers no fallback because it is disabled or over the auto scale limit
- **THEN** `structuredContent.substringScan=skipped` and the response does not claim the knowledge is absent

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
